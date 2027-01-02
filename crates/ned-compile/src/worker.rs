// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The output worker takes a bounded stream of decoded text from a job's PTY or pipes.
//! A full delta queue stops the reader and can block the child in its writes.
//! The buffer shows the current line immediately, but the parser waits for a line feed
//! or EOF because a carriage return can still replace the line.

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ned_base::{
    BatchLimits, BatchSink, BatchSource, BufferId, CancelToken, Clock, Closed, ColumnUnit, CpuPool, FaceId,
    Merge, Prio, batch_channel,
};
use ned_core::diagnostics::store::Severity;
use ned_core::files::visit::{resolve_in_text, resolve_path};
use ned_core::list::{FileRef, Item, ItemKind, LocPos, Target};
use ned_core::runtime::{BatchApply, TaskScope};
use ned_core::{CmdError, Cx};
use ned_platform::fs::ssh::RemoteName;
use ned_platform::fs::{Stat, Vfs};
use ned_platform::proc::share_drive;
use ned_platform::remote::{host, names};
use ned_proc::ExitInfo;
use ned_proc::output::batch::{Mark, Progress, TextBatch};
use ned_search::locus::{
    self, EndColumn, Locus, LocusFace, LocusParser, RuleSet, RuleSpec, Settled, columns,
};
use tokio::sync::Notify;
use unicode_width::UnicodeWidthChar;

use crate::buffer::{self, Counts, OutputFaces};
use crate::rich::{Paint, Tracker};

pub const ORIGIN: &str = "compile";

/// Target bytes per delta, to limit the number of messages the core applies at once.
const SHAPE_PIECE: usize = 32 << 10;

/// The most styles and links the core applies between checks of its time slice.
pub(crate) const MAX_PAINTS: usize = 256;

#[derive(Debug)]
pub(crate) enum End {
    Exit(ExitInfo),
    /// Optional footer for a writer or export.
    Finish(Option<Box<str>>),
}

/// All ranges use output offsets. Items, faces and concealments are ordered by start.
/// A redraw replaces everything from `start` onward.
#[derive(Debug, Default)]
pub struct CompileDelta {
    pub(crate) buffer: BufferId,
    pub(crate) generation: u64,
    pub(crate) start: u64,
    pub(crate) text: String,
    pub(crate) items: VecDeque<(Range<u64>, Item)>,
    pub(crate) sources: Vec<(PathBuf, Stat)>,
    faces: VecDeque<(Range<u64>, FaceId)>,
    conceals: VecDeque<Range<u64>>,
    /// Styles and links, split at line and batch boundaries.
    pub(crate) paints: VecDeque<Paint>,
    pub(crate) progress: Option<Progress>,
    pub(crate) counts: Counts,
    pub(crate) end: Option<End>,
    /// How much of `text` the applier inserted.
    pub(crate) applied: usize,
    /// Retract the replaced text only on the first call to the applier.
    pub(crate) retracted: bool,
}

impl CompileDelta {
    fn at(start: u64) -> Self {
        Self {
            start,
            ..Self::default()
        }
    }

    /// Leave room to end both the active style and the active link.
    fn paint_full(&self) -> bool {
        self.paints.len() >= MAX_PAINTS - 2
    }

    pub(crate) fn stamped(mut self, buffer: BufferId, generation: u64) -> Self {
        self.buffer = buffer;
        self.generation = generation;
        self
    }

    /// Extend the cut to a line boundary without splitting a mark.
    pub(crate) fn next_cut(&self, piece: usize) -> usize {
        let len = self.text.len();
        let bytes = self.text.as_bytes();
        let mut cut = self.applied.saturating_add(piece).min(len);
        loop {
            if cut < len {
                cut = find_newline(&bytes[cut..]).map_or(len, |i| cut + i + 1);
            }
            let bound = self.start + cut as u64;
            let reach = self.reach_before(bound);
            if reach <= bound {
                return cut;
            }
            cut = usize::try_from(reach - self.start).map_or(len, |c| c.min(len));
        }
    }

    fn reach_before(&self, bound: u64) -> u64 {
        let items = self.items.iter().map(|(r, _)| r);
        let faces = self.faces.iter().map(|(r, _)| r);
        items
            .chain(faces)
            .chain(self.conceals.iter())
            .filter(|r| r.start < bound)
            .map(|r| r.end)
            .max()
            .unwrap_or(0)
    }

    pub(crate) fn next_item(&mut self, until: u64) -> Option<(Range<u64>, Item)> {
        if self.items_wait(until) {
            self.items.pop_front()
        } else {
            None
        }
    }

    fn items_wait(&self, until: u64) -> bool {
        self.items.front().is_some_and(|(r, _)| r.start < until)
    }

    pub(crate) fn marks_wait(&self, until: u64) -> bool {
        self.items_wait(until) || self.paints.front().is_some_and(|p| p.range().end <= until)
    }

    pub(crate) fn take_faces(&mut self, until: u64) -> Vec<(Range<u64>, FaceId)> {
        drain_before(&mut self.faces, until, |(r, _)| r.start)
    }

    pub(crate) fn take_conceals(&mut self, until: u64) -> Vec<Range<u64>> {
        drain_before(&mut self.conceals, until, |r| r.start)
    }

    /// No paint straddles a cut. The worker splits open runs at newlines and batch boundaries.
    pub(crate) fn next_paint(&mut self, until: u64) -> Option<Paint> {
        if self.paints.front()?.range().end <= until {
            self.paints.pop_front()
        } else {
            None
        }
    }

    pub(crate) fn drop_marks_before(&mut self, until: u64) {
        let items = self.items.iter().take_while(|(r, _)| r.start < until).count();
        self.items.drain(..items);
        drop(self.take_faces(until));
        drop(self.take_conceals(until));
        while self.next_paint(until).is_some() {}
    }

    /// A redraw can reach back into an earlier delta if the line spans batches.
    fn take_back(&mut self, to: u64) {
        if to <= self.start {
            self.start = to;
            self.text.clear();
        } else {
            self.text
                .truncate(usize::try_from(to - self.start).unwrap_or(usize::MAX));
        }
        self.conceals.retain(|c| c.start < to);
        while self.paints.back().is_some_and(|p| p.range().start >= to) {
            self.paints.pop_back();
        }
    }
}

fn drain_before<T>(marks: &mut VecDeque<T>, until: u64, start: impl Fn(&T) -> u64) -> Vec<T> {
    let n = marks.iter().take_while(|m| start(m) < until).count();
    marks.drain(..n).collect()
}

fn find_newline(bytes: &[u8]) -> Option<usize> {
    bytes.iter().position(|&b| b == b'\n')
}

impl Merge for CompileDelta {
    fn merge(&mut self, later: Self) {
        // A redrawn partial line can already have a concealment, styles and links.
        self.take_back(later.start);
        self.text.push_str(&later.text);
        self.items.extend(later.items);
        self.sources.extend(later.sources);
        self.faces.extend(later.faces);
        self.conceals.extend(later.conceals);
        self.paints.extend(later.paints);
        self.progress = later.progress.or(self.progress);
        self.counts.add(later.counts);
        if later.end.is_some() {
            self.end = later.end;
        }
    }

    fn weight(&self) -> usize {
        // Dense diagnostics cost more time per byte on the core.
        const MARK_WEIGHT: usize = 64;
        // Merging must keep the same paint bound as shaping.
        const PAINT_WEIGHT: usize = BatchLimits::BYTES.max_weight / MAX_PAINTS;
        self.text.len()
            + MARK_WEIGHT * (self.items.len() + self.faces.len())
            + PAINT_WEIGHT * self.paints.len()
    }
}

/// User rules precede built-ins. Compile the combined set off the core.
#[derive(Debug)]
pub(crate) struct UserRules {
    specs: Vec<RuleSpec>,
    set: OnceLock<Arc<RuleSet>>,
}

impl UserRules {
    pub(crate) fn new(specs: Vec<RuleSpec>) -> Self {
        Self {
            specs,
            set: OnceLock::new(),
        }
    }

    /// Individually valid rules can still exceed the size limit as a set.
    pub(crate) fn get(&self) -> Arc<RuleSet> {
        let set = self.set.get_or_init(|| {
            let builtin =
                RuleSet::builtin_specs().filter(|b| self.specs.iter().all(|s| s.name != b.name));
            match RuleSet::new(self.specs.iter().cloned().chain(builtin)) {
                Ok(set) => Arc::new(set),
                Err(err) => {
                    tracing::warn!(target: "ned_compile", "the compilation rules: {err}; using the built-in ones");
                    RuleSet::builtin()
                }
            }
        });
        Arc::clone(set)
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Rules {
    User(Arc<UserRules>),
    Builtin,
    Grep,
    Emacs,
}

impl Rules {
    fn get(&self) -> Arc<RuleSet> {
        match self {
            Rules::User(user) => user.get(),
            Rules::Builtin => RuleSet::builtin(),
            Rules::Grep => RuleSet::grep(),
            Rules::Emacs => RuleSet::emacs(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ShaperSetup {
    pub(crate) rules: Rules,
    /// The first column number the tools print (1; grep 0).
    pub(crate) first_column: u32,
    pub(crate) command_unit: Option<ColumnUnit>,
    /// Lines wider than this show `[…]`; 0 never.
    pub(crate) max_columns: u32,
    pub(crate) tab: u32,
    /// The most bytes to carry to the next batch for parsing. Zero keeps every line.
    pub(crate) max_bytes: Arc<AtomicUsize>,
    pub(crate) faces: OutputFaces,
}

/// Compile rules lazily on the shaping thread.
#[derive(Debug)]
pub(crate) struct LazyShaper {
    setup: ShaperSetup,
    shaper: Option<Shaper>,
    tracker: Option<Tracker>,
    dir: PathBuf,
    host: Option<Arc<str>>,
}

impl LazyShaper {
    pub(crate) fn new(setup: ShaperSetup) -> Self {
        Self {
            setup,
            shaper: None,
            tracker: None,
            dir: PathBuf::new(),
            host: None,
        }
    }

    pub(crate) fn get(&mut self) -> &mut Shaper {
        let (setup, dir, host) = (&self.setup, &self.dir, &self.host);
        self.shaper.get_or_insert_with(|| Shaper {
            dir: dir.clone(),
            host: host.clone(),
            tracker: self.tracker.take(),
            ..Shaper::new(setup.clone())
        })
    }

    /// Absolute paths in remote output belong to the remote host.
    pub(crate) fn set_dir(&mut self, dir: &Path) {
        self.dir = dir.to_path_buf();
        self.host = RemoteName::parse(dir).map(|name| Arc::from(name.prefix()));
        if let Some(shaper) = &mut self.shaper {
            shaper.dir.clone_from(&self.dir);
            shaper.host.clone_from(&self.host);
        }
    }

    pub(crate) fn set_command_unit(&mut self, unit: Option<ColumnUnit>) {
        self.setup.command_unit = unit;
        if let Some(shaper) = &mut self.shaper {
            shaper.setup.command_unit = unit;
        }
    }
}

#[derive(Debug)]
pub struct Shaper {
    parser: LocusParser,
    setup: ShaperSetup,
    tracker: Option<Tracker>,
    end: u64,
    line_start: u64,
    /// Bytes held for the parser. None means this line lost its prefix.
    partial: Option<String>,
    /// Display column during a redraw. Erasure can leave it past the end of the text.
    cursor: Option<u32>,
    /// Runs already sent in previous deltas for the unfinished line.
    partial_paints: Vec<Paint>,
    cols: u32,
    hide_from: Option<u64>,
    dir: PathBuf,
    host: Option<Arc<str>>,
}

impl Shaper {
    pub(crate) fn new(setup: ShaperSetup) -> Self {
        Self {
            parser: LocusParser::new(setup.rules.get()),
            setup,
            tracker: None,
            end: 0,
            line_start: 0,
            partial: Some(String::new()),
            cursor: None,
            partial_paints: Vec::new(),
            cols: 0,
            hide_from: None,
            dir: PathBuf::new(),
            host: None,
        }
    }

    pub(crate) fn shape(&mut self, text: &str, marks: &[(usize, Mark)]) -> CompileDelta {
        let mut pieces = Vec::new();
        let last = self.shape_into(text, marks, &mut pieces);
        pieces
            .into_iter()
            .chain([last])
            .reduce(|mut earlier, next| {
                earlier.merge(next);
                earlier
            })
            .unwrap_or_default()
    }

    fn shape_into(
        &mut self,
        text: &str,
        marks: &[(usize, Mark)],
        pieces: &mut Vec<CompileDelta>,
    ) -> CompileDelta {
        let mut delta = CompileDelta::at(self.end);
        let mut complete = String::new();
        let mut from = 0;
        for (at, mark) in marks {
            if *at < from || *at > text.len() {
                continue;
            }
            if self.tracker.is_none() && !matches!(mark, Mark::ClearLine | Mark::Directory(_)) {
                continue;
            }
            let tail = self.push(&text[from..*at], &mut delta, &mut complete, pieces);
            if let Some(partial) = &mut self.partial {
                partial.push_str(tail);
            }
            from = *at;
            match mark {
                Mark::ClearLine if self.tracker.is_some() && self.partial.is_some() => self.cursor = Some(0),
                Mark::ClearLine => self.clear_line(&mut delta),
                Mark::Backspace => {
                    if let Some(at) = self.cursor_column() {
                        self.cursor = Some(at.saturating_sub(1));
                    }
                }
                Mark::EraseLine => {
                    self.cursor = self.cursor_column();
                    self.clear_line(&mut delta);
                }
                Mark::EraseEnd => {
                    if let Some(at) = self.cursor.take() {
                        self.overwrite(at, "", &mut delta);
                    }
                }
                Mark::Directory(uri) => {
                    // The lines before the report settle in the directory they were written in.
                    self.feed_complete(&mut complete, &mut delta);
                    if let Some(dir) = self.reported(uri) {
                        let at = usize::try_from(self.end).unwrap_or(usize::MAX);
                        self.parser.report_directory(at, dir);
                    }
                }
                _ => {
                    if let Some(tracker) = &mut self.tracker {
                        tracker.mark(self.end, mark, &mut delta);
                        if delta.paint_full() {
                            self.split(&mut delta, &mut complete, pieces);
                        }
                    }
                }
            }
        }
        let tail = self.push(&text[from..], &mut delta, &mut complete, pieces);
        self.feed_complete(&mut complete, &mut delta);
        // Marks can divide a complete line. Limit only what the next batch needs.
        if let Some(partial) = &mut self.partial {
            let max = self.setup.max_bytes.load(Ordering::Relaxed);
            if max != 0 && partial.len() + tail.len() > max {
                self.partial = None;
                self.partial_paints.clear();
                self.cursor = None;
            } else {
                partial.push_str(tail);
            }
        }
        self.close_runs(&mut delta);
        delta
    }

    /// A paint boundary ends the delta, but the parser can still finish the line.
    fn split(&mut self, delta: &mut CompileDelta, complete: &mut String, pieces: &mut Vec<CompileDelta>) {
        self.feed_complete(complete, delta);
        self.close_runs(delta);
        pieces.push(std::mem::replace(delta, CompileDelta::at(self.end)));
    }

    fn close_runs(&mut self, delta: &mut CompileDelta) {
        self.close_paints(delta);
        if let Some(from) = self.hide_from {
            delta.conceals.push_back(from..self.end);
        }
    }

    fn close_paints(&mut self, delta: &mut CompileDelta) {
        if let Some(tracker) = &mut self.tracker {
            tracker.split_at(self.end, &mut delta.paints);
            if self.partial.is_some() && self.end > self.line_start {
                let start = delta
                    .paints
                    .partition_point(|p| p.range().start < self.line_start);
                self.partial_paints.extend(delta.paints.range(start..).cloned());
            }
        }
    }

    fn feed_complete(&mut self, complete: &mut String, delta: &mut CompileDelta) {
        if !complete.is_empty() {
            let settled = self.parser.feed(complete);
            complete.clear();
            self.settle(settled, delta);
        }
    }

    /// OSC 7 reports are invisible. Allowing a different host could make a message
    /// silently connect to that host when visited.
    fn reported(&self, uri: &str) -> Option<PathBuf> {
        let path = if let Some(prefix) = &self.host {
            names::reported_dir(prefix, uri, host::node_of(prefix).as_deref())?
        } else {
            let (name, path) = names::split_file_uri(uri)?;
            if !name.is_empty() && name != ned_platform::host_name() {
                return None;
            }
            path
        };
        names::stays_on_host(&path, &self.dir).then_some(path)
    }

    pub(crate) fn finish(&mut self) -> CompileDelta {
        let mut delta = CompileDelta::at(self.end);
        if let Some(last) = &self.partial
            && !last.is_empty()
        {
            let settled = self.parser.feed(last);
            self.settle(settled, &mut delta);
        }
        self.partial = Some(String::new());
        let rest = self.parser.finish();
        self.settle(rest, &mut delta);
        delta
    }

    fn settle_quiet(&mut self) -> Vec<CompileDelta> {
        let settled = self.parser.settle_quiet();
        if settled.loci.is_empty() && settled.dirs.is_empty() {
            return Vec::new();
        }
        let mut delta = CompileDelta::at(self.end);
        self.settle(settled, &mut delta);
        vec![delta]
    }

    fn push<'a>(
        &mut self,
        piece: &'a str,
        delta: &mut CompileDelta,
        complete: &mut String,
        pieces: &mut Vec<CompileDelta>,
    ) -> &'a str {
        if piece.is_empty() {
            return piece;
        }
        let mut rest = piece;
        if let Some(at) = self.cursor.take() {
            let n = find_newline(piece.as_bytes()).unwrap_or(piece.len());
            if n != 0 {
                self.overwrite(at, &piece[..n], delta);
            }
            rest = &piece[n..];
        }
        let mut unpainted = rest;
        while let Some(nl) = find_newline(rest.as_bytes()) {
            self.cursor = None;
            self.partial_paints.clear();
            let (line, after) = rest.split_at(nl + 1);
            self.measure(&line[..nl]);
            if let Some(from) = self.hide_from.take() {
                delta.conceals.push_back(from..self.end + nl as u64);
            }
            if let Some(partial) = &mut self.partial {
                complete.push_str(partial);
                complete.push_str(line);
                partial.clear();
            } else {
                self.feed_complete(complete, delta);
                let next = self.end + line.len() as u64;
                let settled = self.parser.skip_to(usize::try_from(next).unwrap_or(usize::MAX));
                self.settle(settled, delta);
                self.partial = Some(String::new());
            }
            self.end += line.len() as u64;
            self.line_start = self.end;
            if let Some(tracker) = &mut self.tracker {
                tracker.split_at(self.end, &mut delta.paints);
                if delta.paint_full() {
                    delta.text.push_str(&unpainted[..unpainted.len() - after.len()]);
                    unpainted = after;
                    self.split(delta, complete, pieces);
                }
            }
            self.cols = 0;
            rest = after;
        }
        delta.text.push_str(unpainted);
        self.measure(rest);
        self.end += rest.len() as u64;
        rest
    }

    fn cursor_column(&self) -> Option<u32> {
        self.cursor.or_else(|| {
            Some(self.partial.as_ref()?.chars().fold(0u32, |col, c| {
                col.saturating_add(char_width(c, col, self.setup.tab))
            }))
        })
    }

    /// Replace whole cells, padding the uncovered part of a tab or wide character.
    /// An empty replacement erases to the end of the line.
    fn overwrite(&mut self, at: u32, text: &str, delta: &mut CompileDelta) {
        if text.is_empty() && self.partial.as_ref().is_some_and(String::is_empty) {
            self.cursor = Some(at);
            return;
        }
        self.close_paints(delta);
        let Some(mut line) = self.partial.take() else {
            return;
        };
        let advance = |col: u32, c| col.saturating_add(char_width(c, col, self.setup.tab));
        let mut col = 0;
        let mut from = 0;
        for c in line.chars() {
            let next = advance(col, c);
            if next > at {
                break;
            }
            col = next;
            from += c.len_utf8();
        }
        let left = (at - col) as usize;
        let end = text.chars().fold(at, advance);
        let mut to = from;
        if text.is_empty() {
            to = line.len();
        } else {
            for c in line[from..].chars() {
                if col >= end && char_width(c, col, self.setup.tab) != 0 {
                    break;
                }
                col = advance(col, c);
                to += c.len_utf8();
            }
        }
        let right = col.saturating_sub(end) as usize;
        let suffix = line.len() - to;
        let saved = std::mem::take(&mut self.partial_paints);
        line.replace_range(from..to, text);
        if left != 0 {
            line.insert_str(from, &" ".repeat(left));
        }
        if right != 0 {
            line.insert_str(line.len() - suffix, &" ".repeat(right));
        }
        self.cursor = (suffix + right > 0).then_some(end);
        self.clear_line(delta);
        self.measure(&line);
        self.end += line.len() as u64;
        if let Some(tracker) = &mut self.tracker {
            let written = self.line_start + (from + left) as u64;
            tracker.redraw(
                &saved,
                self.line_start + from as u64..self.line_start + to as u64,
                written..written + text.len() as u64,
                self.end - suffix as u64,
                self.end,
                &mut delta.paints,
            );
        }
        delta.text.push_str(&line);
        self.partial = Some(line);
    }

    fn clear_line(&mut self, delta: &mut CompileDelta) {
        delta.take_back(self.line_start);
        self.partial.get_or_insert_default().clear();
        self.partial_paints.clear();
        self.end = self.line_start;
        if let Some(tracker) = &mut self.tracker {
            tracker.split_at(self.end, &mut delta.paints);
        }
        self.parser
            .clear_reports_after(usize::try_from(self.line_start).unwrap_or(usize::MAX));
        self.cols = 0;
        self.hide_from = None;
    }

    /// Keep only characters that fit, including combining marks at the limit.
    fn measure(&mut self, s: &str) {
        let max = self.setup.max_columns;
        if max == 0 || self.hide_from.is_some() || s.is_empty() {
            return;
        }
        let plain = s.bytes().all(|b| (0x20..0x7f).contains(&b));
        if plain {
            let width = u32::try_from(s.len()).unwrap_or(u32::MAX);
            if self.cols.saturating_add(width) > max {
                self.hide_from = Some(self.end + u64::from(max - self.cols));
            }
            self.cols = self.cols.saturating_add(width);
            return;
        }
        for (i, c) in s.char_indices() {
            self.cols = self.cols.saturating_add(char_width(c, self.cols, self.setup.tab));
            if self.cols > max {
                self.hide_from = Some(self.end + i as u64);
                return;
            }
        }
    }

    fn settle(&self, settled: Settled, delta: &mut CompileDelta) {
        let faces = &self.setup.faces;
        for locus in settled.loci {
            self.add_locus(&locus, delta);
        }
        for dir in settled.dirs {
            let face = if dir.leave {
                faces.dir_leave
            } else {
                faces.dir_enter
            };
            delta.faces.push_back((offsets(&dir.span), face));
        }
        delta
            .faces
            .make_contiguous()
            .sort_by_key(|(range, _)| range.start);
    }

    fn add_locus(&self, locus: &Locus, delta: &mut CompileDelta) {
        let faces = &self.setup.faces;
        let rule = self.parser.rules().get(locus.rule);
        let (severity, face) = match locus.severity {
            locus::Severity::Error => (Severity::Error, faces.error),
            locus::Severity::Warning => (Severity::Warning, faces.warning),
            locus::Severity::Info => (Severity::Info, faces.info),
        };
        if rule.is_some_and(locus::Rule::has_file) {
            match severity {
                Severity::Error => delta.counts.errors += 1,
                Severity::Warning => delta.counts.warnings += 1,
                _ => delta.counts.infos += 1,
            }
        }
        let unit = rule.map_or(columns::DISPLAY8, |r| columns::unit(r, self.setup.command_unit));
        let mut item = Item::new(ItemKind::Message { severity });
        if let Some(target) = self.target(locus, unit) {
            item = item.with_target(target);
        }
        delta.items.push_back((offsets(&locus.span), item));
        let spans = &locus.spans;
        delta.faces.push_back((offsets(&locus.span), faces.message));
        let groups = [
            (&spans.file, face),
            (&spans.line, faces.line),
            (&spans.end_line, faces.line),
            (&spans.col, faces.column),
            (&spans.end_col, faces.column),
        ];
        for (span, face) in groups {
            if let Some(span) = span {
                delta.faces.push_back((offsets(span), face));
            }
        }
        for (span, extra) in &locus.highlights {
            let face = match extra {
                LocusFace::Error => Some(faces.error),
                LocusFace::Warning => Some(faces.warning),
                LocusFace::Info => Some(faces.info),
                LocusFace::Line => Some(faces.line),
                LocusFace::Severity => Some(face),
                LocusFace::Default | LocusFace::Separator => None,
            };
            if let Some(face) = face {
                delta.faces.push_back((offsets(span), face));
            }
        }
    }

    /// For relative paths the directory stack takes precedence over OSC 7.
    fn target(&self, locus: &Locus, unit: ColumnUnit) -> Option<Target> {
        let file = Path::new(locus.file.as_deref()?);
        let relative = file.is_relative();
        let path = match (locus.dir.as_deref(), locus.reported_dir.as_deref()) {
            // A home belongs to the output's host, even after a directory report.
            _ if file.starts_with("~") => resolve_in_text(&self.dir, file),
            (Some(dir), _) if relative => Path::new(dir).join(file),
            (None, Some(dir)) if relative => dir.join(file),
            _ => PathBuf::from(file),
        };
        // The drive mapped for cmd disappears when the run ends. Keep the share path.
        let path = share_drive::share_path_blocking(&path).unwrap_or(path);
        let path = match &self.host {
            Some(prefix) => names::remote_name(prefix, &path),
            None => path,
        };
        let first = self.setup.first_column;
        let line = locus.line.unwrap_or(1);
        let col = locus.col.map_or(0, |c| c.saturating_sub(first));
        let end = match (locus.end_line, locus.end_col) {
            (None, None) => None,
            (end_line, end_col) => Some(LocPos::LineCol {
                line: end_line.unwrap_or(line),
                col: match end_col {
                    Some(EndColumn::At(c)) => c.saturating_sub(first),
                    // A range given by lines reaches the end of its last line: the column clamps there.
                    Some(EndColumn::LineEnd) | None => u32::MAX,
                },
                unit,
            }),
        };
        Some(Target::Location {
            file: FileRef::Path(path),
            at: LocPos::LineCol { line, col, unit },
            end,
        })
    }
}

fn char_width(c: char, col: u32, tab: u32) -> u32 {
    match c {
        '\t' => tab - col % tab,
        c if c.is_control() => 2,
        c => u32::try_from(c.width().unwrap_or(0)).unwrap_or(1),
    }
}

fn offsets(r: &Range<usize>) -> Range<u64> {
    r.start as u64..r.end as u64
}

/// Bind each file before publishing its first editable row, whether the
/// location was supplied by a picker or parsed from command output.
pub(crate) struct GrepSources {
    dir: PathBuf,
    vfs: Arc<dyn Vfs>,
    seen: HashSet<PathBuf>,
}

impl GrepSources {
    pub(crate) fn new(dir: PathBuf, vfs: Arc<dyn Vfs>) -> Self {
        Self {
            dir,
            vfs,
            seen: HashSet::new(),
        }
    }

    /// Keep the first identity, including when later rows use an absolute name.
    /// The filesystem must resolve any parent components after symlinks.
    fn first(&mut self, path: &Path) -> Option<PathBuf> {
        if self.seen.contains(path) {
            return None;
        }
        let full = resolve_path(&self.dir, path);
        if full != path {
            self.seen.insert(path.to_owned());
        }
        self.seen.insert(full.clone()).then_some(full)
    }

    /// Native grep identifies the open file it read. A later stat during
    /// export could already refer to a replacement with an identical hit.
    pub(crate) fn searched(&mut self, path: &Path, stat: &Stat, sources: &mut Vec<(PathBuf, Stat)>) {
        if let Some(full) = self.first(path) {
            sources.push((full, stat.clone()));
        }
    }

    pub(crate) async fn capture(
        &mut self,
        delta: &mut CompileDelta,
        stop: &CancelToken,
    ) -> Result<(), CmdError> {
        let mut paths = Vec::new();
        for (_, item) in &delta.items {
            let Some((path, _)) = crate::grep::edit::row_location(item) else {
                continue;
            };
            // Printed output alone must not initiate a connection to another host.
            if let Some(full) = self.first(path)
                && ned_platform::fs::ssh::same_host(&self.dir, &full)
            {
                paths.push(full);
            }
        }
        if !paths.is_empty() {
            let stats = ned_core::command::args::cancellable(stop, self.vfs.stat_many(paths.clone())).await?;
            delta.sources.extend(
                paths
                    .into_iter()
                    .zip(stats)
                    .filter_map(|(path, stat)| Some((path, stat?))),
            );
        }
        Ok(())
    }
}

/// Writes wait for the core to catch up. Blocking calls must stay off the core and UI threads.
pub struct OutputWriter {
    /// `None` during a CPU pool parse and permanently after cancellation.
    shaper: Option<LazyShaper>,
    sink: BatchSink<CompileDelta>,
    grep: Option<GrepSources>,
    cpu: CpuPool,
    cancel: CancelToken,
    buffer: BufferId,
    generation: u64,
}

impl std::fmt::Debug for OutputWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputWriter")
            .field("buffer", &self.buffer)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl OutputWriter {
    /// [`Closed`] can also mean the CPU pool dropped the parse.
    pub async fn write(&mut self, text: &str) -> Result<(), Closed> {
        let text = text.to_owned();
        let deltas = self
            .shaped(move |shaper| shape_pieces(shaper, &text, &[]))
            .await?;
        self.push_all(deltas).await
    }

    pub fn write_blocking(&mut self, text: &str) -> Result<(), Closed> {
        let shaper = self.shaper.as_mut().ok_or(Closed)?;
        for delta in shape_pieces(shaper.get(), text, &[]) {
            self.sink
                .push_blocking(delta.stamped(self.buffer, self.generation))?;
        }
        Ok(())
    }

    /// Parse the last line before writing the footer.
    pub async fn finish(mut self, footer: Option<&str>) -> Result<(), Closed> {
        let end = End::Finish(footer.map(Box::from));
        let deltas = self
            .shaped(move |shaper| {
                let mut last = shaper.finish();
                last.end = Some(end);
                vec![last]
            })
            .await?;
        self.push_all(deltas).await
    }

    pub fn finish_blocking(mut self, footer: Option<&str>) -> Result<(), Closed> {
        let shaper = self.shaper.as_mut().ok_or(Closed)?;
        let mut last = shaper.get().finish();
        last.end = Some(End::Finish(footer.map(Box::from)));
        self.sink
            .push_blocking(last.stamped(self.buffer, self.generation))
    }

    async fn job_batch(&mut self, batch: TextBatch) -> Result<(), Closed> {
        let deltas = self.shaped(move |shaper| shape_batch(shaper, &batch)).await?;
        self.push_all(deltas).await
    }

    async fn shaped(
        &mut self,
        shape: impl FnOnce(&mut Shaper) -> Vec<CompileDelta> + Send + 'static,
    ) -> Result<Vec<CompileDelta>, Closed> {
        let mut shaper = self.shaper.take().ok_or(Closed)?;
        let done = self
            .cpu
            .run(Prio::Background, self.cancel.clone(), move |_| {
                let deltas = shape(shaper.get());
                (shaper, deltas)
            })
            .await;
        let (shaper, deltas) = done.map_err(|_| Closed)?;
        self.shaper = Some(shaper);
        Ok(deltas
            .into_iter()
            .map(|d| d.stamped(self.buffer, self.generation))
            .collect())
    }

    async fn push_all(&mut self, deltas: Vec<CompileDelta>) -> Result<(), Closed> {
        for mut delta in deltas {
            if let Some(grep) = &mut self.grep {
                grep.capture(&mut delta, &self.cancel).await.map_err(|_| Closed)?;
            }
            self.sink.push(delta).await?;
        }
        Ok(())
    }
}

/// Taking the writer disables `buffer::append` for this buffer.
pub fn writer(cx: &mut Cx<'_>, b: BufferId) -> Result<OutputWriter, CmdError> {
    let not_free = || CmdError::user("Not an output buffer, or something writes to it already");
    let out = buffer::output_mut(cx.editor(), b).ok_or_else(not_free)?;
    let generation = out.generation;
    let mut shaper = out.take_shaper().ok_or_else(not_free)?;
    let grep = out.grep;
    if out.rich || out.grep {
        shaper.tracker = Some(Tracker::new(!out.rich));
    }
    let dir = cx.editor().buffers.get(b).ok_or_else(not_free)?.dir.clone();
    shaper.set_dir(&dir);
    Ok(OutputWriter {
        grep: grep.then(|| GrepSources::new(dir, Arc::clone(&cx.services().vfs))),
        shaper: Some(shaper),
        sink: attach(cx),
        cpu: cx.services().cpu.clone(),
        cancel: CancelToken::detached(),
        buffer: b,
        generation,
    })
}

fn attach(cx: &mut Cx<'_>) -> BatchSink<CompileDelta> {
    let core = cx.services().core.clone();
    let (sink, apply) = BatchApply::new(&core, ORIGIN, BatchLimits::BYTES, buffer::apply);
    cx.attach_stream(apply);
    sink
}

#[derive(Debug, Default)]
pub(crate) struct Export {
    text: RefCell<String>,
    footer: RefCell<Option<Box<str>>>,
    finished: Cell<bool>,
    /// The buffer was emptied or killed.
    closed: Cell<bool>,
    more: Notify,
}

impl Export {
    pub(crate) fn append(&self, text: &str) -> bool {
        if self.finished.get() {
            return false;
        }
        self.text.borrow_mut().push_str(text);
        self.more.notify_one();
        true
    }

    pub(crate) fn finish(&self, footer: Option<&str>) -> bool {
        if self.finished.replace(true) {
            return false;
        }
        *self.footer.borrow_mut() = footer.map(Box::from);
        self.more.notify_one();
        true
    }

    pub(crate) fn close(&self) {
        self.closed.set(true);
        self.more.notify_one();
    }
}

pub(crate) fn export(cx: &mut Cx<'_>, b: BufferId) -> Result<Rc<Export>, CmdError> {
    let writer = writer(cx, b)?;
    let queue = Rc::new(Export::default());
    let task_queue = Rc::clone(&queue);
    cx.spawn(TaskScope::Detached, "compile-export", move |_| {
        Box::pin(export_task(task_queue, writer))
    });
    Ok(queue)
}

async fn export_task(queue: Rc<Export>, mut writer: OutputWriter) {
    loop {
        if queue.closed.get() {
            return;
        }
        let text = std::mem::take(&mut *queue.text.borrow_mut());
        if !text.is_empty() {
            if writer.write(&text).await.is_err() {
                return;
            }
            continue;
        }
        if queue.finished.get() {
            let footer = queue.footer.borrow_mut().take();
            let _ = writer.finish(footer.as_deref()).await;
            return;
        }
        queue.more.notified().await;
    }
}

struct Input {
    source: BatchSource<TextBatch>,
    ready: Arc<Notify>,
}

impl Input {
    async fn next(&mut self) -> Option<TextBatch> {
        loop {
            if let Some(mut batch) = self.source.take() {
                // The credit returns at once: the I/O thread reads on while this batch is parsed.
                return Some(std::mem::take(&mut *batch));
            }
            if self.source.is_finished() {
                return None;
            }
            self.ready.notified().await;
        }
    }
}

pub(crate) fn start(
    cx: &mut Cx<'_>,
    b: BufferId,
    cancel: CancelToken,
) -> Result<BatchSink<TextBatch>, CmdError> {
    let writer = OutputWriter {
        cancel,
        ..writer(cx, b)?
    };
    let ready = Arc::new(Notify::new());
    let waker = Arc::clone(&ready);
    let (texts, source) = batch_channel(BatchLimits::BYTES, Arc::new(move || waker.notify_one()));
    let input = Input { source, ready };
    cx.services()
        .rt
        .spawn(work(input, writer, cx.services().clock.clone()));
    Ok(texts)
}

async fn work(mut input: Input, mut writer: OutputWriter, clock: Arc<dyn Clock>) {
    let mut pending = false;
    loop {
        let batch = tokio::select! {
            biased;
            batch = input.next() => batch,
            () = async { clock.sleep(Duration::from_millis(300)).await }, if pending => {
                pending = false;
                let Ok(deltas) = writer.shaped(Shaper::settle_quiet).await else { return };
                if writer.push_all(deltas).await.is_err() {
                    return;
                }
                continue;
            }
        };
        let Some(batch) = batch else { return };
        let ended = batch.exit.is_some();
        if writer.job_batch(batch).await.is_err() || ended {
            return;
        }
        pending = writer
            .shaper
            .as_ref()
            .and_then(|lazy| lazy.shaper.as_ref())
            .is_some_and(|s| s.parser.has_unsettled_lines());
    }
}

fn shape_batch(shaper: &mut Shaper, batch: &TextBatch) -> Vec<CompileDelta> {
    let mut deltas = shape_pieces(shaper, &batch.text, &batch.marks);
    if let Some(exit) = batch.exit {
        let mut last = deltas.pop().unwrap_or_default();
        last.merge(shaper.finish());
        last.end = Some(End::Exit(exit));
        deltas.push(last);
    }
    deltas
}

/// Marks at the cut belong to the piece that ends there.
fn shape_pieces(shaper: &mut Shaper, text: &str, marks: &[(usize, Mark)]) -> Vec<CompileDelta> {
    let mut deltas = Vec::with_capacity(text.len() / SHAPE_PIECE + 1);
    let mut from: usize = 0;
    let mut marks = marks;
    loop {
        let mut to = from.saturating_add(SHAPE_PIECE).min(text.len());
        if to < text.len() {
            to = find_newline(&text.as_bytes()[to..]).map_or(text.len(), |i| to + i + 1);
        }
        let inside = marks.iter().take_while(|(at, _)| *at <= to).count();
        let (here, rest) = marks.split_at(inside);
        let rebased: Vec<(usize, Mark)> = here.iter().map(|(at, mark)| (at - from, mark.clone())).collect();
        let last = shaper.shape_into(&text[from..to], &rebased, &mut deltas);
        deltas.push(last);
        marks = rest;
        from = to;
        if from >= text.len() {
            break;
        }
    }
    deltas
}

pub(crate) fn install(
    _reg: &mut ned_core::registry::Registrar<'_>,
) -> Result<(), ned_core::registry::RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_base::FaceId;

    use super::*;

    fn faces() -> OutputFaces {
        let f = FaceId;
        OutputFaces {
            error: f(1),
            warning: f(2),
            info: f(3),
            line: f(4),
            column: f(5),
            message: f(6),
            dir_enter: f(7),
            dir_leave: f(8),
            ellipsis: f(9),
            run: f(10),
            exit: f(11),
            fail: f(12),
            success: f(13),
            failure: f(14),
            dimmed: f(15),
        }
    }

    fn shaper(max_columns: u32) -> Shaper {
        Shaper::new(ShaperSetup {
            rules: Rules::Builtin,
            first_column: 1,
            command_unit: Some(ColumnUnit::Char),
            max_columns,
            tab: 4,
            max_bytes: Arc::default(),
            faces: faces(),
        })
    }

    fn all_items(delta: &mut CompileDelta) -> Vec<(Range<u64>, Item)> {
        std::iter::from_fn(|| delta.next_item(u64::MAX)).collect()
    }

    #[test]
    fn a_quiet_build_counts_errors_once_and_leaves_the_prompt_alone() {
        let mut s = shaper(400);
        let mut delta = s.shape("x.c:2:7: error: missing\nName: ", &[]);
        for settled in s.settle_quiet() {
            delta.merge(settled);
        }
        assert_eq!(delta.text, "x.c:2:7: error: missing\nName: ");
        assert_eq!(delta.counts.errors, 1);
        assert_eq!(all_items(&mut delta).len(), 1);
        assert!(s.settle_quiet().is_empty());
        let mut end = s.finish();
        assert!(all_items(&mut end).is_empty());
        assert_eq!(end.counts.errors, 0);
    }

    #[test]
    fn a_long_cmake_diagnostic_produces_one_location_when_it_closes() {
        let mut s = shaper(400);
        let mut delta = s.shape("CMake Error at build.cmake:7 (run\n", &[]);
        delta.merge(s.shape(&"  argument\n".repeat(40), &[]));
        assert!(all_items(&mut delta).is_empty());
        delta.merge(s.shape("):\n", &[]));
        delta.merge(s.finish());
        let items = all_items(&mut delta);
        assert_eq!(items.len(), 1);
        let Some(Target::Location { file, .. }) = &items[0].1.target else {
            panic!("expected the CMake location: {items:?}");
        };
        assert_eq!(*file, FileRef::Path(PathBuf::from("build.cmake")));
    }

    #[test]
    fn clang_executable_paths_give_gnu_messages_byte_columns() {
        for command in [r"C:\tools\clang.exe -c x.c", "C:/tools/clang.exe -c x.c"] {
            let mut output = LazyShaper::new(shaper(400).setup);
            output.set_command_unit(columns::unit_for_command(command));
            let s = output.get();
            let mut delta = s.shape("x.c:1:3: error: missing expression\n", &[]);
            delta.merge(s.finish());
            let items = all_items(&mut delta);
            let Some(Target::Location { at, .. }) = &items[0].1.target else {
                panic!("expected a location: {items:?}");
            };
            assert_eq!(
                *at,
                LocPos::LineCol {
                    line: 1,
                    col: 2,
                    unit: ColumnUnit::Byte
                }
            );
        }
    }

    fn files_of(host: Option<&str>, text: &str, marks: &[(usize, Mark)]) -> Vec<PathBuf> {
        let mut lazy = LazyShaper::new(shaper(400).setup);
        lazy.set_dir(Path::new(&format!("{}/run", host.unwrap_or_default())));
        let s = lazy.get();
        let mut delta = s.shape(text, marks);
        delta.merge(s.finish());
        all_items(&mut delta)
            .into_iter()
            .filter_map(|(_, item)| match item.target {
                Some(Target::Location {
                    file: FileRef::Path(path),
                    ..
                }) => Some(path),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_hosts_messages_lead_to_its_files_by_their_remote_names() {
        let text = "src/a.c:1:1: error: x\n/srv/p/b.c:2:1: error: y\n";
        assert_eq!(
            files_of(Some("/ssh:h:"), text, &[]),
            [PathBuf::from("src/a.c"), PathBuf::from("/ssh:h:/srv/p/b.c")],
            "relative names stay relative to the remote directory; absolute ones are the host's"
        );
        assert_eq!(
            files_of(None, text, &[]),
            [PathBuf::from("src/a.c"), PathBuf::from("/srv/p/b.c")]
        );
        let home = "~/src/a.c:2:1: error: broken\n";
        let report = [(0, Mark::Directory("file:///other".into()))];
        for marks in [&[][..], &report[..]] {
            assert_eq!(
                files_of(Some("/ssh:h:"), home, marks),
                [PathBuf::from("/ssh:h:~/src/a.c")]
            );
        }
    }

    #[test]
    fn a_directory_report_applies_at_the_filename_and_follows_its_references() {
        let text = "In file included from a.h:1:\nerror: missing\n --> src/main.rs:2:18\n2 | let x = y;\n";
        let marks = [
            (
                text.find("a.h").unwrap(),
                Mark::Directory("file:///include".into()),
            ),
            (
                text.find("src/").unwrap(),
                Mark::Directory("file:///project".into()),
            ),
            (text.find("2 |").unwrap(), Mark::Directory("file:///other".into())),
        ];
        assert_eq!(
            files_of(None, text, &marks),
            [
                PathBuf::from("/include/a.h"),
                PathBuf::from("/project/src/main.rs"),
                PathBuf::from("/project/src/main.rs"),
            ]
        );
    }

    #[test]
    fn directory_changes_wait_for_the_messages_they_follow() {
        let text = "a.c:1:1: error: x\nb.c:1:1: error: y\n";
        let dir = |s: &str| Mark::Directory(Arc::from(format!("file:///{s}")));
        let mut marks = vec![(0, dir("old"))];
        marks.extend((0..32).map(|_| (text.find("b.c").unwrap(), dir("new"))));
        let expected = [PathBuf::from("/old/a.c"), PathBuf::from("/new/b.c")];
        assert_eq!(files_of(None, text, &marks), expected);
        // Distinct later offsets cannot evict a directory needed by the pending first line either.
        let mut changes = vec![(0, dir("old"))];
        changes.extend((1..=17).map(|at| (at, dir("new"))));
        assert_eq!(files_of(None, text, &changes), expected);
        assert_eq!(
            files_of(None, text, &[(0, dir("old")), (5, dir("new"))]),
            expected
        );
        let redraw = [(0, dir("old")), (3, dir("gone")), (4, Mark::ClearLine)];
        assert_eq!(
            files_of(None, &format!("oops{text}"), &redraw),
            [PathBuf::from("/old/a.c"), PathBuf::from("/old/b.c")]
        );
    }

    #[test]
    fn rich_redraws_overwrite_cells_and_only_erase_on_request() {
        use ned_proc::output::batch::Decoder;
        use ned_proc::output::sgr::RichDecoder;

        let mut s = shaper(0);
        s.tracker = Some(Tracker::default());
        let mut decoder = RichDecoder::default();
        let mut delta = CompileDelta::default();
        for bytes in [
            b"abcde\r".as_slice(),
            b"X",
            b"Y\nabcde\rXY\x1b",
            b"[K\nhello\x08",
            b"!\r\nabcdef\r\x1b[2",
            b"KOK\nabcdef\x1b[2K",
            b"\rOK\nabc\x1b[2KOK\n",
        ] {
            let mut batch = TextBatch::default();
            decoder.decode(bytes, &mut batch);
            delta.merge(s.shape(&batch.text, &batch.marks));
        }
        assert_eq!(delta.text, "XYcde\nXY\nhell!\nOK\nOK\n   OK\n");
    }

    #[test]
    fn plain_grep_keeps_only_match_runs_across_batches() {
        use ned_proc::output::batch::Decoder;
        use ned_proc::output::sgr::RichDecoder;

        let mut s = shaper(0);
        s.tracker = Some(Tracker::new(true));
        let mut decoder = RichDecoder::default();
        let mut paints = Vec::new();
        for bytes in [
            b"\x1b[35mf\x1b[m:1:\x1b[01;31m\x1b[Ka".as_slice(),
            b"b\x1b[m\x1b[Kc\n",
            b"f:2:\x1b[0m\x1b[1m\x1b[31md\x1b[0m\n",
        ] {
            let mut batch = TextBatch::default();
            decoder.decode(bytes, &mut batch);
            paints.extend(s.shape(&batch.text, &batch.marks).paints);
        }
        assert_eq!(
            paints,
            [Paint::Match(4..5), Paint::Match(5..6), Paint::Match(12..13)]
        );
    }

    #[test]
    fn a_run_from_an_earlier_line_stops_at_the_redrawn_one() {
        use ned_proc::output::sgr::{Color, Style};

        let mut s = shaper(400);
        s.tracker = Some(Tracker::default());
        let red = Style {
            fg: Color::Indexed(1),
            ..Style::default()
        };
        let delta = s.shape(
            "red\nabplain",
            &[
                (0, Mark::Style(red)),
                (6, Mark::ClearLine),
                (6, Mark::Style(Style::default())),
            ],
        );
        assert_eq!(delta.text, "red\nplain");
        assert_eq!(delta.paints, VecDeque::from([Paint::Styled(0..4, red)]));
    }

    #[test]
    fn a_redraw_replaces_a_link_only_with_its_label() {
        use ned_proc::output::sgr::{Color, Style};

        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let (b, mut writer) = h.update(|cx| {
            let b = buffer::tests::raw_output(cx);
            buffer::output_mut(cx.editor(), b).unwrap().rich = true;
            (b, writer(cx, b).unwrap())
        });
        let s = writer.shaper.as_mut().unwrap().get();
        let link = |uri: &str| Mark::Link(Some(Arc::from(uri)));
        let mut old = s.shape("old", &[(0, link("a"))]).stamped(b, writer.generation);
        h.update(|cx| buffer::apply(cx, &mut old));
        let redraw = |uri: &str| [(0, Mark::ClearLine), (0, link(uri))];
        let mut new = s.shape("mid", &redraw("tmp")).stamped(b, writer.generation);
        new.merge(s.shape("new", &redraw("b")));
        assert_eq!(new.paints.len(), 1);
        assert_eq!(h.buffer("raw"), "old");
        h.update(|cx| {
            assert_eq!(buffer::link_at(cx.editor(), b, 0).as_deref(), Some("a"));
            buffer::apply(cx, &mut new);
            assert_eq!(buffer::link_at(cx.editor(), b, 0).as_deref(), Some("b"));
        });
        assert_eq!(h.buffer("raw"), "new");

        let red = Style {
            fg: Color::Indexed(1),
            ..Style::default()
        };
        let mut file = s
            .shape(" file.c", &[(0, link("file")), (0, Mark::Style(red))])
            .stamped(b, writer.generation);
        h.update(|cx| buffer::apply(cx, &mut file));
        let mut status = s
            .shape(
                "é",
                &[
                    (0, Mark::ClearLine),
                    (0, link("status")),
                    (0, Mark::Style(Style::default())),
                    (2, Mark::Link(None)),
                ],
            )
            .stamped(b, writer.generation);
        assert!(status.paints.contains(&Paint::Styled(4..11, red)));
        h.update(|cx| {
            buffer::apply(cx, &mut status);
            for (at, uri) in [(0, "status"), (2, "b"), (5, "file")] {
                assert_eq!(buffer::link_at(cx.editor(), b, at).as_deref(), Some(uri));
            }
        });
        assert_eq!(h.buffer("raw"), "éew file.c");
    }

    #[test]
    fn dropping_a_partial_line_keeps_the_next_messages_offset() {
        let mut s = shaper(400);
        s.setup.max_bytes.store(32, Ordering::Relaxed);
        s.shape(&"中".repeat(10), &[]);
        s.shape("abcdef", &[]);
        assert!(s.partial.is_none());
        s.setup.max_bytes.store(0, Ordering::Relaxed);
        let suffix = "old.c:2:1: error: old\n";
        let mut delta = s.shape(suffix, &[]);
        delta.merge(s.shape("x.c:3:1: error: x\n", &[]));
        delta.merge(s.finish());
        let items = all_items(&mut delta);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].0.start, 36 + suffix.len() as u64);
    }

    #[test]
    fn dense_colours_split_the_text_and_its_open_link_together() {
        use ned_proc::output::sgr::{Color, Style};

        let mut s = shaper(400);
        s.tracker = Some(Tracker::default());
        let text = "x".repeat(MAX_PAINTS * 4);
        let mut marks = vec![(0, Mark::Link(Some("url".into())))];
        marks.extend((0..text.len()).map(|at| {
            let style = Style {
                fg: Color::Indexed(if at.is_multiple_of(2) { 1 } else { 2 }),
                ..Style::default()
            };
            (at, Mark::Style(style))
        }));
        let pieces = shape_pieces(&mut s, &text, &marks);
        assert!(pieces.len() > 1);
        let mut at = 0;
        for piece in &pieces {
            let end = at + piece.text.len() as u64;
            assert_eq!(piece.start, at);
            assert!(piece.paints.len() <= MAX_PAINTS);
            assert_eq!(piece.paints.len(), piece.text.len() + 1);
            assert!(piece.paints.contains(&Paint::Link(at..end, "url".into())));
            at = end;
        }
        assert_eq!(at, text.len() as u64);
        assert!(pieces[0].weight() + pieces[1].weight() > BatchLimits::BYTES.max_weight);

        // Newlines alone split the open style and link, even without new marks.
        let lines = "\n".repeat(MAX_PAINTS);
        let pieces = shape_pieces(&mut s, &lines, &[]);
        assert!(pieces.iter().all(|p| p.paints.len() <= MAX_PAINTS));
        assert_eq!(pieces.iter().map(|p| p.text.len()).sum::<usize>(), lines.len());
    }

    #[test]
    fn the_column_limit_counts_tabs_and_whole_characters_across_reads() {
        let mut s = shaper(400);
        // `中` ends at column 401, so `max - cols` would underflow on the next read.
        let line = format!("{}中", "x".repeat(399));
        let mut first = s.shape(&line, &[]);
        assert_eq!(first.take_conceals(u64::MAX), vec![399..402]);
        let mut second = s.shape("abc\n", &[]);
        assert_eq!(second.take_conceals(u64::MAX), vec![399..405]);
        assert!(shaper(5).shape("a\tb\n", &[]).conceals.is_empty());
        let mut tabbed = shaper(12);
        let mut delta = tabbed.shape("abcdefghij\t", &[]);
        assert_eq!(delta.take_conceals(u64::MAX), Vec::<Range<u64>>::new());
        let mut delta = tabbed.shape("k\n", &[]);
        assert_eq!(
            delta.take_conceals(u64::MAX),
            vec![11..12],
            "the TAB reached column 12"
        );
    }

    #[test]
    fn a_large_batch_is_shaped_into_bounded_deltas() {
        let mut s = shaper(400);
        let line = "src/a.rs:1:1: warning: unused\n";
        let batch = TextBatch {
            text: line.repeat(5_000),
            marks: Vec::new(),
            exit: None,
        };
        let deltas = shape_batch(&mut s, &batch);
        assert!(deltas.len() > 1);
        assert!(deltas.iter().all(|d| d.text.len() <= SHAPE_PIECE + line.len()));
        assert_eq!(
            deltas.iter().map(|d| d.text.len()).sum::<usize>(),
            batch.text.len()
        );
        let mut whole = deltas.into_iter().reduce(|mut a, b| {
            a.merge(b);
            a
        });
        assert_eq!(whole.as_mut().map(|d| d.text.len()), Some(batch.text.len()));
    }

    #[test]
    fn user_rules_come_first_and_compile_once() {
        let spec = RuleSpec {
            name: "my-tool".to_owned(),
            regex: "^MYTOOL (?P<file_0>x)(?P<file_1>y) (?P<file>[^ ]+) line (?P<line>[0-9]+)".to_owned(),
            severity: None,
            link: None,
            column: locus::ColumnSource::Group,
            unit: None,
            highlights: Vec::new(),
            origin: locus::Origin::User,
        };
        let user = UserRules::new(vec![spec]);
        let set = user.get();
        assert_eq!(set.get(0).map(locus::Rule::name), Some("my-tool"));
        assert!(Arc::ptr_eq(&set, &user.get()), "compiled once");
        let mut s = Shaper::new(ShaperSetup {
            rules: Rules::User(Arc::new(user)),
            ..shaper(400).setup
        });
        let mut delta = s.shape("Binary file x matches\nMYTOOL xy a.c line 7\n", &[]);
        delta.merge(s.finish());
        let items = all_items(&mut delta);
        assert_eq!(items.len(), 1);
        let Some(Target::Location { file, .. }) = &items[0].1.target else {
            panic!("expected the user rule's location: {items:?}");
        };
        assert_eq!(*file, FileRef::Path(PathBuf::from("a.c")));
    }
}
