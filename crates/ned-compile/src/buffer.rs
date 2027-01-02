// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Compilation and grep buffers insert text at the process mark. Output offsets include
//! bytes trimmed from the head, so locate worker results by counting back from the mark.
//! The header and footer stay outside the parsed output.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use ned_base::{
    AnchorId, BufferId, ColumnUnit, DecorId, FaceId, KeymapId, ModeId, NamespaceId, Pos, ViewId, defer_drop,
};
use ned_core::buffer::{Buffer, BufferKind, BufferSpec};
use ned_core::decor::{HighlightSink, ViewCtx, ViewportDecorator};
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::{Caps, Origin};
use ned_core::editor::Editor;
use ned_core::face::{FaceSpec, ensure_face, palette_face};
use ned_core::list::{align, target};
use ned_core::mode::{Detect, ModeDef, ModeKind, activate};
use ned_core::option::opt;
use ned_core::redisplay::modeline::{self, Span};
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::runtime::{Progress, Stopwatch, TaskScope};
use ned_core::view::ScrollPolicy;
use ned_core::view::config::OutputStart;
use ned_core::view::display_rule::StreamsOutput;
use ned_core::view::history::points;
use ned_core::{CmdError, Cx, Value};
use ned_text::{DecorKind, DecorScope, Decoration, Gravity, HistoryPolicy, SelectionSet, StyledText};
use smallvec::{SmallVec, smallvec};

use crate::grep::RESULTS_MODE;
use crate::worker::{self, CompileDelta, End, Export, LazyShaper, Rules, ShaperSetup};

pub const COMPILATION_MODE: &str = "compile-output";

pub const COMPILATION_MAP: &str = "compile-output";

pub const NAMESPACE: &str = "compile";

pub const MESSAGE_FACE: &str = "compile-message";

/// `CompileDelta::next_cut` can exceed this size to avoid splitting lines or marks.
pub(crate) const PIECE: usize = 32 << 10;

/// Item insertion gets slower as the index grows. Budget CPU time to exclude preemption
/// and leave room in the core's 2 ms budget to finish the last piece and trim the head.
const APPLY_SLICE: Duration = Duration::from_micros(750);

const ITEMS_BETWEEN_CLOCKS: usize = 8;
/// Row alignment runs after insertion. Limit its share of a slice even for very short lines.
const ITEMS_PER_ALIGNMENT: usize = 128;

/// Leave a fraction of the cap free to avoid trimming every batch.
const TRUNCATE_SLACK_SHARE: usize = 8;

/// Target limit in bytes for a head trim. Cutting a whole line can exceed it.
const TRIM_SLICE: usize = 256 << 10;

/// Reserve one message per 64 bytes up to the default output size. A large retention
/// limit must not require the entire index to fit in memory at startup.
const BYTES_PER_ITEM: usize = 64;

const MARK_CHUNK: usize = 4096;

/// Link addresses are absent from the text, so `compile.max_buffer_bytes` can't limit them.
const MAX_LINK_BYTES: usize = 16 << 20;

ned_core::declare_options! {
    /// Maximum bytes of compilation output to keep (0 keeps all output).
    /// Older output is cut after the header.
    pub MAX_BUFFER_BYTES: usize = "compile.max_buffer_bytes", default 32 << 20,
        scopes GLOBAL | MODE | PROJECT | BUFFER, unit Bytes, apply update_limits;
    /// Output lines wider than this many columns show the rest as `[…]`; 0 shows every line whole.
    pub MAX_LINE_COLUMNS: u32 = "compile.max_line_columns", default 400,
        scopes GLOBAL | MODE | PROJECT | BUFFER;
}

/// Publish each output's effective limit before its worker takes more input.
fn update_limits(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    for (b, buffer) in ed.buffers.iter() {
        if let Some(out) = buffer.ext.get::<Output>() {
            let max = opt(ed, MAX_BUFFER_BYTES, b, ed.view_showing(b).unwrap_or_default());
            out.max_bytes.store(max, Ordering::Relaxed);
        }
    }
    Ok(Value::Nil)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputSpec {
    pub name: Arc<str>,
    /// The directory file names resolve against.
    pub dir: PathBuf,
    pub mode: Arc<str>,
    /// `None` uses the mode's locus rules.
    pub rules: Option<Arc<str>>,
    pub header: Option<Arc<str>>,
    /// Grep exports need undo for editable rows. Reused buffers keep their own policy.
    pub history: HistoryPolicy,
}

/// Message counts by severity for rules with a file, including messages trimmed from the head.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Counts {
    pub errors: u32,
    pub warnings: u32,
    pub infos: u32,
}

impl Counts {
    pub(crate) fn add(&mut self, other: Counts) {
        self.errors += other.errors;
        self.warnings += other.warnings;
        self.infos += other.infos;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    Idle,
    NotStarted,
    Running,
    Exited(i32),
    Signaled(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OutputFaces {
    pub(crate) error: FaceId,
    pub(crate) warning: FaceId,
    pub(crate) info: FaceId,
    pub(crate) line: FaceId,
    pub(crate) column: FaceId,
    pub(crate) message: FaceId,
    pub(crate) dir_enter: FaceId,
    pub(crate) dir_leave: FaceId,
    pub(crate) ellipsis: FaceId,
    pub(crate) run: FaceId,
    pub(crate) exit: FaceId,
    pub(crate) fail: FaceId,
    pub(crate) success: FaceId,
    pub(crate) failure: FaceId,
    pub(crate) dimmed: FaceId,
}

pub(crate) fn faces(ed: &Editor) -> Option<OutputFaces> {
    ed.ext.get::<OutputFaces>().copied()
}

enum Feed {
    Free(Box<LazyShaper>),
    Export(Rc<Export>),
    Taken,
}

pub(crate) struct Output {
    /// Reject late deltas when a buffer is reused.
    pub(crate) generation: u64,
    head: AnchorId,
    mark: AnchorId,
    /// Cache positions because the decorator can't read anchors.
    start: Pos,
    mark_at: Pos,
    /// The output offset of the process mark.
    end: u64,
    /// The head trim and the worker's unfinished line share this limit.
    max_bytes: Arc<AtomicUsize>,
    /// The first retained line lost its prefix and must count columns from the new start.
    clipped: bool,
    max_columns: u32,
    tab: u32,
    /// The worker's original offset identifies the same `[…]` as the line grows.
    tail: Option<(u64, DecorId)>,
    /// Store offsets and paint only visible marks to keep up with dense output.
    marks: Marks,
    /// The longest mark, for the decorator's search.
    mark_reach: u64,
    styles: Marks,
    /// Style runs end at newlines, so the longest line bounds the search.
    style_reach: u64,
    links: VecDeque<(Range<u64>, Arc<str>)>,
    link_bytes: usize,
    pub(crate) progress: Option<u8>,
    mark_epoch: u64,
    feed: Feed,
    pub(crate) counts: Counts,
    pub(crate) trimmed_messages: bool,
    pub(crate) status: Status,
    pub(crate) grep: bool,
    pub(crate) sources: HashMap<PathBuf, ned_platform::fs::Stat>,
    /// In the rich profile the program's colours replace locus faces.
    pub(crate) rich: bool,
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Feed::Export(export) = &self.feed {
            export.close();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mark {
    start: u64,
    len: u32,
    face: FaceId,
}

/// Chunking bounds how many marks an insertion can move. A single deque could copy millions.
#[derive(Debug, Default)]
struct Marks {
    chunks: VecDeque<Vec<Mark>>,
}

impl Marks {
    /// Directory faces can arrive after later messages. Keep start order for binary search.
    fn add(&mut self, mark: Mark) {
        let last = self.chunks.back().and_then(|chunk| chunk.last());
        if last.is_none_or(|last| last.start <= mark.start) {
            match self.chunks.back_mut() {
                Some(chunk) if chunk.len() < MARK_CHUNK => chunk.push(mark),
                _ => {
                    let mut chunk = Vec::with_capacity(MARK_CHUNK);
                    chunk.push(mark);
                    self.chunks.push_back(chunk);
                }
            }
            return;
        }
        let i = self
            .chunks
            .partition_point(|chunk| chunk.last().is_some_and(|m| m.start <= mark.start));
        let Some(chunk) = self.chunks.get_mut(i) else {
            return;
        };
        let at = chunk.partition_point(|m| m.start <= mark.start);
        chunk.insert(at, mark);
        if chunk.len() > MARK_CHUNK {
            let rest = chunk.split_off(chunk.len() / 2);
            self.chunks.insert(i + 1, rest);
        }
    }

    fn reaching(&self, from: u64, reach: u64) -> impl Iterator<Item = &Mark> {
        let before = |m: &Mark| m.start.saturating_add(reach) < from;
        let i = self
            .chunks
            .partition_point(|chunk| chunk.last().is_some_and(before));
        let first = self
            .chunks
            .get(i)
            .map_or(&[][..], |chunk| &chunk[chunk.partition_point(|m| before(m))..]);
        let rest = (i + 1).min(self.chunks.len());
        first.iter().chain(self.chunks.range(rest..).flatten())
    }

    fn drain_from(&mut self, from: u64) {
        while let Some(chunk) = self.chunks.back_mut() {
            let keep = chunk.partition_point(|m| m.start < from);
            chunk.truncate(keep);
            if !chunk.is_empty() {
                break;
            }
            self.chunks.pop_back();
        }
    }

    fn drain_while(&mut self, discard: impl Fn(&Mark) -> bool) {
        while self
            .chunks
            .front()
            .is_some_and(|chunk| chunk.last().is_some_and(&discard))
        {
            self.chunks.pop_front();
        }
        if let Some(first) = self.chunks.front_mut() {
            let gone = first.partition_point(discard);
            first.drain(..gone);
        }
    }
}

fn position(start: Pos, mark_at: Pos, end: u64, o: u64) -> Pos {
    let back = usize::try_from(end.saturating_sub(o)).unwrap_or(usize::MAX);
    mark_at.saturating_sub(back).max(start)
}

fn link_cost(uri: &str) -> usize {
    size_of::<(Range<u64>, Arc<str>)>() + uri.len()
}

impl Output {
    /// Invalidate queued export batches and trim any marks still in worker coordinates.
    pub(crate) fn retain_grep_row(&mut self, row: Range<Pos>) {
        self.generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        let first = self.offset(row.start);
        self.end = self.offset(row.end);
        self.marks.drain_while(|m| m.start < first);
        self.marks.drain_from(self.end);
        self.mark_epoch += 1;
        self.counts.errors = 1;
        self.trimmed_messages = false;
    }

    pub(crate) fn add_style(&mut self, range: Range<u64>, face: FaceId) {
        let len = range.end.saturating_sub(range.start);
        self.style_reach = self.style_reach.max(len);
        self.styles.add(Mark {
            start: range.start,
            len: u32::try_from(len).unwrap_or(u32::MAX),
            face,
        });
        self.mark_epoch += 1;
    }

    pub(crate) fn add_link(&mut self, range: Range<u64>, uri: Arc<str>) {
        self.link_bytes += link_cost(&uri);
        self.links.push_back((range, uri));
        while self.link_bytes > MAX_LINK_BYTES {
            self.pop_link();
        }
    }

    fn pop_link(&mut self) {
        self.link_bytes -= self.links.pop_front().map_or(0, |(_, uri)| link_cost(&uri));
    }

    /// A carriage return redraws the text from this offset.
    fn cut_styles(&mut self, from: u64) {
        self.styles.drain_from(from);
        // Links never overlap. Only the last survivor can cross the cut.
        while let Some((range, uri)) = self.links.back_mut() {
            if range.start < from {
                range.end = range.end.min(from);
                break;
            }
            self.link_bytes -= link_cost(uri);
            self.links.pop_back();
        }
        self.mark_epoch += 1;
    }

    fn link_at(&self, o: u64) -> Option<Arc<str>> {
        let after = self.links.partition_point(|(range, _)| range.start <= o);
        let (range, uri) = self.links.get(after.checked_sub(1)?)?;
        range.contains(&o).then(|| Arc::clone(uri))
    }

    fn styles_over(&self, r: &Range<Pos>, mut f: impl FnMut(Range<Pos>, FaceId)) {
        let (from, to) = (self.offset(r.start), self.offset(r.end));
        for style in self.styles.reaching(from, self.style_reach) {
            if style.start >= to.min(self.end) {
                break;
            }
            let end = (style.start + u64::from(style.len)).min(self.end);
            if end <= from {
                continue;
            }
            f(self.pos(style.start)..self.pos(end), style.face);
        }
    }

    fn marks_over(&self, r: &Range<Pos>, mut f: impl FnMut(Range<Pos>, FaceId)) {
        let (from, to) = (self.offset(r.start), self.offset(r.end));
        for mark in self.marks.reaching(from, self.mark_reach) {
            if mark.start >= to {
                break;
            }
            let start = self.pos(mark.start);
            f(start..start + mark.len as usize, mark.face);
        }
    }

    pub(crate) fn pos(&self, o: u64) -> Pos {
        position(self.start, self.mark_at, self.end, o)
    }

    pub(crate) fn offset(&self, p: Pos) -> u64 {
        self.end.saturating_sub(self.mark_at.saturating_sub(p) as u64)
    }

    fn origin(&self) -> u64 {
        self.offset(self.start)
    }

    pub(crate) fn end_pos(&self) -> Pos {
        self.mark_at
    }

    pub(crate) fn take_shaper(&mut self) -> Option<LazyShaper> {
        match std::mem::replace(&mut self.feed, Feed::Taken) {
            Feed::Free(shaper) => Some(*shaper),
            other => {
                self.feed = other;
                None
            }
        }
    }

    pub(crate) fn set_command_unit(&mut self, unit: Option<ColumnUnit>) {
        if let Feed::Free(shaper) = &mut self.feed {
            shaper.set_command_unit(unit);
        }
    }
}

pub(crate) fn output(ed: &Editor, b: BufferId) -> Option<&Output> {
    ed.buffers.get(b)?.ext.get::<Output>()
}

pub(crate) fn output_mut(ed: &mut Editor, b: BufferId) -> Option<&mut Output> {
    ed.buffers.get_mut(b)?.ext.get_mut::<Output>()
}

/// Call [`sync`] before looking up a link.
pub(crate) fn link_at(ed: &Editor, b: BufferId, pos: Pos) -> Option<Arc<str>> {
    let out = output(ed, b)?;
    (pos >= out.start && pos < out.mark_at).then(|| out.link_at(out.offset(pos)))?
}

/// Flush and refresh cached anchor positions. Returns false for missing or stale output.
pub(crate) fn sync(ed: &mut Editor, b: BufferId, generation: Option<u64>) -> bool {
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return false;
    };
    let Some((head, mark)) = buffer
        .ext
        .get::<Output>()
        .filter(|out| generation.is_none_or(|g| out.generation == g))
        .map(|out| (out.head, out.mark))
    else {
        return false;
    };
    let (start, mark_at) = (buffer.anchors().pos(head), buffer.anchors().pos(mark));
    let Some(out) = buffer.ext.get_mut::<Output>() else {
        return false;
    };
    out.start = start.unwrap_or(out.start);
    out.mark_at = mark_at.unwrap_or(out.mark_at).max(out.start);
    true
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy)]
pub(crate) struct OutputMode {
    id: ModeId,
    kind: &'static str,
}

impl OutputMode {
    /// A renamed output keeps its destination until it visits a file.
    pub(crate) fn find(self, ed: &Editor, name: &str, project: Option<&Path>) -> Option<BufferId> {
        ed.buffers.iter().find_map(|(id, b)| {
            let key = b.ext.get::<OutputKey>()?;
            (b.file.is_none()
                && b.major == self.id
                && *b.props.kind == *self.kind
                && key.name.as_deref() == Some(name)
                && key.project.as_deref() == project)
                .then_some(id)
        })
    }
}

/// Save As can turn a previous run's buffer into a file while another run waits.
pub(crate) fn visits_file(ed: &Editor, id: BufferId) -> bool {
    ed.buffers.get(id).is_some_and(|b| b.file.is_some())
}

struct OutputKey {
    // A restored run whose destination is already in use is addressed only by its ID.
    name: Option<Arc<str>>,
    project: Option<PathBuf>,
}

/// Empties an existing output buffer of the same name. The mode must derive from [`COMPILATION_MODE`].
pub fn create(cx: &mut Cx<'_>, spec: OutputSpec) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let existing = output_mode(ed, &spec.mode)?.find(ed, &spec.name, None);
    create_in(cx, spec, existing, None)
}

/// A restore has already matched recipes. A mismatch must always get fresh output.
pub(crate) fn create_in(
    cx: &mut Cx<'_>,
    spec: OutputSpec,
    existing: Option<BufferId>,
    project: Option<PathBuf>,
) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let mode = output_mode(ed, &spec.mode)?;
    let rules = rules_for(ed, spec.rules.as_deref(), mode)?;
    let faces = faces(ed).ok_or_else(|| CmdError::user("Compilation buffers are not set up"))?;
    let b = match existing.filter(|&b| !visits_file(ed, b)) {
        Some(b)
            if ed
                .buffers
                .get(b)
                .and_then(|buf| buf.ext.get::<OutputKey>())
                .is_some() =>
        {
            b
        }
        Some(_) => return Err(CmdError::user("The compilation buffer was closed")),
        None => {
            let name = mode
                .find(ed, &spec.name, project.as_deref())
                .is_none()
                .then(|| spec.name.clone());
            let b = ed.create_buffer(BufferSpec {
                history: spec.history,
                ..BufferSpec::new(&spec.name, BufferKind::Special).tool(mode.kind)
            });
            if let Some(buffer) = ed.buffers.get_mut(b) {
                buffer.ext.insert(OutputKey { name, project });
            }
            b
        }
    };
    erase(cx, b)?;
    let ed = cx.editor();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.dir.clone_from(&spec.dir);
        // An export is fitted to its rows; a run marks its buffer again (`run::start_in`).
        buffer.ext.remove::<StreamsOutput>();
        align::reset(buffer);
    }
    if ed.buffers.get(b).is_some_and(|buffer| buffer.major != mode.id) {
        activate::set_major(cx, b, mode.id)?;
    }
    let grep = mode.kind == ned_core::list::RESULTS_KIND;
    if grep {
        crate::grep::claim_output(cx.editor(), b);
    }
    let header = spec.header.as_deref().unwrap_or("");
    if !header.is_empty() {
        cx.edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .and_then(|mut tx| tx.insert(0, header))
            .map_err(|e| CmdError::user(e.to_string()))?;
    }
    commit_buffer(cx, b);
    let ed = cx.editor();
    ed.flush(b);
    // The first column number the tools print: 0 in grep buffers, 1 elsewhere.
    let first_column = u32::from(!grep);
    let view = ed.view_showing(b).unwrap_or_default();
    let max_bytes = opt(ed, MAX_BUFFER_BYTES, b, view);
    let setup = ShaperSetup {
        rules,
        first_column,
        command_unit: None,
        max_columns: opt(ed, MAX_LINE_COLUMNS, b, view),
        tab: opt(ed, ned_core::option::TAB_WIDTH, b, view).max(1),
        max_bytes: Arc::new(AtomicUsize::new(max_bytes)),
        // Grep hits count as errors for the locus walk's severity threshold but show as `compile-info`.
        faces: if grep {
            OutputFaces {
                error: faces.info,
                ..faces
            }
        } else {
            faces
        },
    };
    install_decorator(ed, faces.message);
    let buffer = ed
        .buffers
        .get_mut(b)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let start = header.len();
    let anchors = buffer.derived().anchors;
    let (head, mark) = (
        anchors.create(start, Gravity::Left),
        anchors.create(start, Gravity::Left),
    );
    buffer.items.set_locus(true);
    buffer
        .items
        .reserve(max_bytes.min((MAX_BUFFER_BYTES.default)()) / BYTES_PER_ITEM);
    buffer.ext.insert(OutputStart(head));
    buffer.ext.insert(Output {
        generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
        head,
        mark,
        start,
        mark_at: start,
        end: 0,
        max_bytes: Arc::clone(&setup.max_bytes),
        clipped: false,
        max_columns: setup.max_columns,
        tab: setup.tab,
        tail: None,
        marks: Marks::default(),
        mark_reach: 0,
        styles: Marks::default(),
        style_reach: 0,
        links: VecDeque::new(),
        link_bytes: 0,
        progress: None,
        mark_epoch: 0,
        feed: Feed::Free(Box::new(LazyShaper::new(setup))),
        counts: Counts::default(),
        trimmed_messages: false,
        status: Status::Idle,
        grep,
        sources: HashMap::new(),
        rich: false,
    });
    follow_end(ed, b, None);
    show_status(ed, b);
    Ok(b)
}

/// Queue whole lines for parsing off the core. Runs and writers own their output exclusively.
pub fn append(cx: &mut Cx<'_>, buffer: BufferId, text: &str) -> Result<(), CmdError> {
    if export_of(cx, buffer)?.append(text) {
        Ok(())
    } else {
        Err(finished_already())
    }
}

/// Queue the footer after pending lines and reject further appends.
pub fn finish(cx: &mut Cx<'_>, buffer: BufferId, footer: Option<&str>) -> Result<(), CmdError> {
    if export_of(cx, buffer)?.finish(footer) {
        Ok(())
    } else {
        Err(finished_already())
    }
}

fn export_of(cx: &mut Cx<'_>, b: BufferId) -> Result<Rc<Export>, CmdError> {
    let out = output_mut(cx.editor(), b).ok_or_else(not_output)?;
    match &out.feed {
        Feed::Export(export) => return Ok(Rc::clone(export)),
        Feed::Taken => return Err(not_output()),
        Feed::Free(_) => {}
    }
    let export = worker::export(cx, b)?;
    if let Some(out) = output_mut(cx.editor(), b) {
        out.feed = Feed::Export(Rc::clone(&export));
    }
    Ok(export)
}

fn not_output() -> CmdError {
    CmdError::user("Not an output buffer of an export")
}

fn finished_already() -> CmdError {
    CmdError::user("The output is finished")
}

pub(crate) fn output_mode(ed: &Editor, name: &str) -> Result<OutputMode, CmdError> {
    let mode =
        ned_core::mode::named(ed, name).ok_or_else(|| CmdError::user(format!("Unknown mode `{name}`")))?;
    if !derives_from(ed, mode, COMPILATION_MODE) {
        return Err(CmdError::user(format!(
            "Mode `{name}` does not derive from `{COMPILATION_MODE}`"
        )));
    }
    let kind = if derives_from(ed, mode, RESULTS_MODE) {
        ned_core::list::RESULTS_KIND
    } else {
        "compile"
    };
    Ok(OutputMode { id: mode, kind })
}

pub(crate) fn derives_from(ed: &Editor, mode: ModeId, ancestor: &str) -> bool {
    let mut at = Some(mode);
    while let Some(m) = at {
        let Some(def) = ed.reg.modes.get(m) else {
            return false;
        };
        if &*def.name == ancestor {
            return true;
        }
        at = def.parent;
    }
    false
}

pub fn is_output(ed: &Editor, b: BufferId) -> bool {
    output(ed, b).is_some()
}

/// Includes bytes already trimmed from the head.
pub fn output_len(ed: &Editor, b: BufferId) -> Option<u64> {
    output(ed, b).map(|out| out.end)
}

fn rules_for(ed: &Editor, name: Option<&str>, mode: OutputMode) -> Result<Rules, CmdError> {
    let name = match name {
        Some(name) => name,
        None if mode.kind == ned_core::list::RESULTS_KIND => "grep",
        None => crate::request::COMPILE_RULES,
    };
    crate::request::rule_set(ed, name).ok_or_else(|| CmdError::user(format!("No locus rule set `{name}`")))
}

fn erase(cx: &mut Cx<'_>, b: BufferId) -> Result<(), CmdError> {
    let ed = cx.editor();
    ed.flush(b);
    target::release_anchors(ed, b, |_| true);
    let ns = namespace(ed);
    let buffer = ed
        .buffers
        .get_mut(b)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    defer_drop(buffer.items.take_all());
    if let Some(ns) = ns {
        buffer.derived().decor.replace(ns, None, Vec::new());
    }
    if let Some(out) = buffer.ext.remove::<Output>() {
        buffer.ext.remove::<OutputStart>();
        let anchors = buffer.derived().anchors;
        anchors.release(out.head);
        anchors.release(out.mark);
    }
    let len = buffer.text().len();
    if len > 0 {
        cx.edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .and_then(|mut tx| tx.delete(0..len))
            .map_err(|e| CmdError::user(e.to_string()))?;
    }
    Ok(())
}

fn namespace(ed: &Editor) -> Option<NamespaceId> {
    ed.reg.namespaces.id(NAMESPACE)
}

pub(crate) fn set_status(ed: &mut Editor, b: BufferId, status: Status) {
    if let Some(out) = output_mut(ed, b) {
        out.status = status;
    }
    show_status(ed, b);
}

pub(crate) fn show_status(ed: &mut Editor, b: BufferId) {
    let (Some(out), Some(faces)) = (output(ed, b), faces(ed)) else {
        return;
    };
    let mut spans = match out.status {
        Status::Idle | Status::NotStarted => Vec::new(),
        Status::Running => match out.progress {
            Some(percent) => vec![
                Span::new(format!(":run {percent}%"), &[faces.run]),
                Span::new(" ", &[]),
            ],
            None => vec![Span::new(":run", &[faces.run]), Span::new(" ", &[])],
        },
        Status::Exited(code) => {
            let face = if code == 0 { faces.exit } else { faces.fail };
            vec![Span::new(format!(":exit [{code}]"), &[face]), Span::new(" ", &[])]
        }
        Status::Signaled(signal) => vec![
            Span::new(format!(":signal [{signal}]"), &[faces.fail]),
            Span::new(" ", &[]),
        ],
    };
    let Counts {
        errors,
        warnings,
        infos,
    } = out.counts;
    if out.grep {
        // The error count holds the number of grep hits.
        spans.extend([
            Span::new("[", &[]),
            Span::new(errors.to_string(), &[faces.info]),
            Span::new("]", &[]),
        ]);
    } else {
        spans.extend([
            Span::new("[", &[]),
            Span::new(errors.to_string(), &[faces.error]),
            Span::new(" ", &[]),
            Span::new(warnings.to_string(), &[faces.warning]),
            Span::new(" ", &[]),
            Span::new(infos.to_string(), &[faces.info]),
            Span::new("]", &[]),
        ]);
    }
    if out.status == Status::Running {
        modeline::set_running_process(ed, b, spans);
    } else {
        modeline::set_process(ed, b, spans);
    }
}

pub(crate) fn apply(cx: &mut Cx<'_>, delta: &mut CompileDelta) -> Progress {
    let slice = Slice::start();
    let b = delta.buffer;
    if !sync(cx.editor(), b, Some(delta.generation)) {
        return Progress::Done;
    }
    if !delta.retracted {
        delta.retracted = true;
        if !delta.sources.is_empty()
            && let Some(out) = output_mut(cx.editor(), b)
        {
            out.sources.extend(delta.sources.drain(..));
        }
        retract(cx, b, delta.start);
    }
    loop {
        // Dense output can take several slices to index. Catch up before inserting more text.
        let applied = delta.start + delta.applied as u64;
        if delta.applied < delta.text.len() && !delta.marks_wait(applied) {
            let cut = delta.next_cut(PIECE);
            insert_piece(cx, b, delta, cut);
        }
        // The parser's tail window can produce marks for text already inserted.
        let applied = delta.start + delta.applied as u64;
        add_marks(cx.editor(), b, delta, applied, &slice);
        if delta.applied >= delta.text.len() && !delta.marks_wait(applied) {
            break;
        }
        if slice.over() {
            trim_head(cx, b);
            return Progress::More;
        }
    }
    trim_head(cx, b);
    end_delta(cx, b, delta);
    Progress::Done
}

struct Slice(Stopwatch);

impl Slice {
    fn start() -> Self {
        Self(Stopwatch::start())
    }

    fn over(&self) -> bool {
        self.0.busy() >= APPLY_SLICE
    }
}

fn end_delta(cx: &mut Cx<'_>, b: BufferId, delta: &mut CompileDelta) {
    if let Some(out) = output_mut(cx.editor(), b) {
        out.counts.add(std::mem::take(&mut delta.counts));
        if let Some(progress) = delta.progress {
            out.progress = crate::rich::percent(progress);
        }
    }
    show_status(cx.editor(), b);
    let end = delta.end.take();
    let finished = end.is_some();
    match end {
        Some(End::Exit(exit)) => crate::run::exited(cx, b, delta.generation, exit),
        Some(End::Finish(Some(footer))) => write_footer(cx, b, &footer),
        Some(End::Finish(None)) | None => {}
    }
    let ed = cx.editor();
    let grep = ed
        .buffers
        .get(b)
        .is_some_and(|buffer| derives_from(ed, buffer.major, crate::grep::RESULTS_MODE));
    if finished && grep {
        settle_marks(cx, b);
    }
}

/// Convert grep marks to decorations before editing. Output offsets would drift after an edited row.
pub(crate) fn settle_marks(cx: &mut Cx<'_>, b: BufferId) {
    let Some(generation) = output(cx.editor(), b).map(|o| o.generation) else {
        return;
    };
    cx.spawn(TaskScope::Detached, "grep.settle_marks", move |core| {
        Box::pin(async move {
            while core
                .update(|cx| settle_chunk(cx.editor(), b, generation))
                .unwrap_or(false)
            {
                tokio::task::yield_now().await;
            }
        })
    });
}

fn settle_chunk(ed: &mut Editor, b: BufferId, generation: u64) -> bool {
    if !sync(ed, b, Some(generation)) {
        return false;
    }
    let (Some(ns), Some(faces)) = (namespace(ed), faces(ed)) else {
        return false;
    };
    let Some(out) = output_mut(ed, b) else {
        return false;
    };
    let Some(chunk) = out.marks.chunks.pop_front() else {
        return false;
    };
    let decos: Vec<Decoration> = chunk
        .iter()
        .map(|mark| {
            let start = out.pos(mark.start);
            Decoration {
                // As the decorator draws them: the message face under the others.
                priority: i32::from(mark.face != faces.message),
                ..Decoration::highlight(start..start + mark.len as usize, mark.face)
            }
        })
        .collect();
    out.mark_epoch += 1;
    let more = !out.marks.chunks.is_empty();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.derived().decor.extend(ns, decos);
    }
    more
}

pub(crate) fn marks_settled(ed: &Editor, b: BufferId) -> bool {
    output(ed, b).is_none_or(|out| out.marks.chunks.is_empty())
}

/// A redraw goes back to the line's original offset. Only its retained suffix needs deleting.
fn retract(cx: &mut Cx<'_>, b: BufferId, to: u64) {
    let ed = cx.editor();
    let ns = namespace(ed);
    let Some(out) = output_mut(ed, b).filter(|out| to < out.end) else {
        return;
    };
    let range = out.pos(to)..out.mark_at;
    if to <= out.origin() {
        out.clipped = false;
    }
    let tail = out.tail.take_if(|(from, _)| *from >= to);
    if let (Some((_, id)), Some(ns), Some(buffer)) = (tail, ns, ed.buffers.get_mut(b)) {
        buffer.derived().decor.remove(ns, id);
    }
    if !range.is_empty() {
        let deleted = cx
            .edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .and_then(|mut tx| tx.delete(range));
        if let Err(err) = deleted {
            tracing::warn!(target: "ned_compile", "a redrawn line of compilation output stays: {err}");
            return;
        }
        sync(cx.editor(), b, None);
    }
    if let Some(out) = output_mut(cx.editor(), b) {
        out.cut_styles(to);
        out.end = to;
    }
}

/// Drop marks with rejected text so later output can continue.
fn insert_piece(cx: &mut Cx<'_>, b: BufferId, delta: &mut CompileDelta, cut: usize) {
    let ed = cx.editor();
    let len = ed.buffers.get(b).map_or(0, |buffer| buffer.text().len());
    let Some(out) = output(ed, b) else { return };
    let (at, mark) = (out.mark_at.min(len), out.mark);
    // Until the first row arrives, the start of a grep export coincides with the
    // process mark. Leave its readers at the start as that row is inserted.
    let followers = if at == out.start && crate::grep::export::writes(ed, b, delta.generation) {
        SmallVec::new()
    } else {
        followers(ed, b, at)
    };
    let from = delta.applied;
    let inserted = cx
        .edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.insert(at, &delta.text[from..cut]));
    delta.applied = cut;
    let applied = delta.start + cut as u64;
    if let Err(err) = inserted {
        tracing::warn!(target: "ned_compile", "compilation output dropped: {err}");
        delta.drop_marks_before(applied);
        return;
    }
    let ed = cx.editor();
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let to = at + (cut - from);
    buffer.derived().anchors.set(mark, to);
    if let Some(out) = buffer.ext.get_mut::<Output>() {
        out.mark_at = to;
        out.end = applied;
    }
    move_followers(ed, b, &followers, at, to);
}

/// Leave active selections alone so new output stays outside the selected text.
fn follows(sels: &SelectionSet, end: Pos) -> bool {
    sels.len() == 1 && !sels.region.is_active() && sels.primary().head == end
}

fn followers(ed: &Editor, b: BufferId, end: Pos) -> SmallVec<[ViewId; 2]> {
    ed.views
        .iter()
        .filter(|(_, v)| v.buffer == b && follows(&v.sels, end))
        .map(|(id, _)| id)
        .collect()
}

/// Move saved points too so hidden windows resume following when they reopen.
fn move_followers(ed: &mut Editor, b: BufferId, views: &[ViewId], from: Pos, to: Pos) {
    let points: Vec<_> = points(ed, b).filter(|&(_, at)| at == from).collect();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        for (point, _) in points {
            buffer.derived().anchors.set(point, to);
        }
        if let Some(saved) = &mut buffer.last_sels
            && follows(saved, from)
        {
            *saved = SelectionSet::new(to);
        }
    }
    move_views(ed, b, Some(views), to);
}

/// `None` follows the output in every view of `b`.
pub(crate) fn follow_end(ed: &mut Editor, b: BufferId, views: Option<&[ViewId]>) {
    let Some(end) = output(ed, b).map(Output::end_pos) else {
        return;
    };
    move_views(ed, b, views, end);
}

fn move_views(ed: &mut Editor, b: BufferId, views: Option<&[ViewId]>, to: Pos) {
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.output_point = Some(to);
    }
    for (id, view) in &mut ed.views {
        if view.buffer == b && views.is_none_or(|views| views.contains(&id)) {
            view.sels = SelectionSet::new(to);
            view.scroll = ScrollPolicy::Conservative;
        }
    }
}

fn add_marks(ed: &mut Editor, b: BufferId, delta: &mut CompileDelta, until: u64, slice: &Slice) {
    // A redraw can restore spans from several earlier batches in a single line.
    for _ in 0..worker::MAX_PAINTS {
        let Some(paint) = delta.next_paint(until) else {
            break;
        };
        paint.apply(ed, b);
    }
    let ns = namespace(ed);
    let ellipsis = faces(ed).map(|f| f.ellipsis);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let Some(out) = buffer.ext.get_mut::<Output>() else {
        return;
    };
    let origin = out.origin();
    let (start, mark_at, end) = (out.start, out.mark_at, out.end);
    let to_pos = |o: u64| position(start, mark_at, end, o);
    let faces = delta.take_faces(until);
    if !faces.is_empty() {
        out.mark_epoch += 1;
    }
    for (range, face) in faces.into_iter().filter(|(range, _)| range.start >= origin) {
        let len = range.end.saturating_sub(range.start);
        out.mark_reach = out.mark_reach.max(len);
        out.marks.add(Mark {
            start: range.start,
            len: u32::try_from(len).unwrap_or(u32::MAX),
            face,
        });
    }
    let mut added = 0;
    let mut placed: Option<Range<Pos>> = None;
    while let Some((range, item)) = delta.next_item(until) {
        if range.start >= origin {
            let range = to_pos(range.start)..to_pos(range.end);
            placed = Some(placed.map_or(range.clone(), |p| p.start.min(range.start)..p.end.max(range.end)));
            buffer.items.push(range, item);
        } else if item.target.is_some() {
            // The parser can finish a message after its line has left the buffer.
            out.trimmed_messages = true;
        }
        added += 1;
        if added == ITEMS_PER_ALIGNMENT || (added % ITEMS_BETWEEN_CLOCKS == 0 && slice.over()) {
            break;
        }
    }
    if let Some(placed) = placed {
        align::widen_rows(buffer, placed);
    }
    let Some(ns) = ns else {
        return;
    };
    for range in delta.take_conceals(until) {
        set_tail(buffer, ns, ellipsis, range);
    }
}

/// Replace the same line's ellipsis. A clipped line starts at display column zero again.
fn set_tail(buffer: &mut Buffer, ns: NamespaceId, face: Option<FaceId>, range: Range<u64>) {
    let (text, ext) = buffer.text_and_ext();
    let Some(out) = ext.get_mut::<Output>() else {
        return;
    };
    let mut shown = out.pos(range.start)..out.pos(range.end);
    if out.clipped && text.line_of(shown.start) == text.line_of(out.start) {
        let unit = ColumnUnit::Display { tab: out.tab };
        shown.start = text.from_line_col(text.line_of(out.start), out.max_columns, unit);
        if text.to_line_col(shown.start, unit).1 > out.max_columns {
            shown.start = text.grapheme_prev(shown.start);
        }
    }
    if let Some((_, id)) = out.tail.take_if(|(from, _)| *from == range.start) {
        buffer.derived().decor.remove(ns, id);
    }
    if !shown.is_empty() {
        let id = buffer.derived().decor.add(ns, conceal(shown, face));
        if let Some(out) = buffer.ext.get_mut::<Output>() {
            out.tail = Some((range.start, id));
        }
    }
}

struct Decorating;

/// Install lazily so sessions without compilations pay no per-view cost.
fn install_decorator(ed: &mut Editor, message: FaceId) {
    if ed.ext.get::<Decorating>().is_some() {
        return;
    }
    let unit = ed.units.open("compilation faces");
    Registrar::new(ed, unit, OwnerClass::Base).decorator(NAMESPACE, Box::new(MarkDecorator { message }));
    ed.ext.insert(Decorating);
}

/// `nav` underlines compilation links on hover. Grep links stay underlined.
struct MarkDecorator {
    message: FaceId,
}

impl ViewportDecorator for MarkDecorator {
    fn decorate(&mut self, v: &ViewCtx<'_>, r: Range<Pos>, out: &mut HighlightSink) {
        let Some(output) = v.buffer_ext.get::<Output>() else {
            return;
        };
        let priority = if output.grep && !output.rich { 2 } else { -1 };
        output.styles_over(&r, |range, face| out.push(range, face, priority));
        if output.rich {
            return;
        }
        output.marks_over(&r, |range, face| {
            if face != self.message {
                out.push(range, face, 1);
            } else if output.grep {
                out.push(range, face, 0);
            }
        });
    }

    fn epoch(&self, v: &ViewCtx<'_>) -> u64 {
        v.buffer_ext.get::<Output>().map_or(0, |o| o.mark_epoch)
    }
}

fn conceal(range: Range<Pos>, face: Option<FaceId>) -> Decoration {
    Decoration {
        range,
        kind: DecorKind::Conceal {
            replacement: Some(StyledText::plain("[…]", face)),
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: true,
        data: None,
    }
}

/// Only split the last line if it exceeds the cap.
fn trim_head(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let (Some(out), Some(buffer)) = (output(ed, b), ed.buffers.get(b)) else {
        return;
    };
    let max = out.max_bytes.load(Ordering::Relaxed);
    let (start, mark_at) = (out.start, out.mark_at);
    let kept = mark_at.saturating_sub(start);
    if max == 0 || kept <= max {
        return;
    }
    let text = buffer.text();
    let last_line = text.line_range(text.line_of(mark_at)).start.max(start);
    let slack = max / TRUNCATE_SLACK_SHARE;
    let want = (start + (kept - max + slack).min(TRIM_SLICE)).min(last_line);
    let line = text.line_range(text.line_of(want));
    let cut = if mark_at - last_line > max {
        let mut cut = mark_at - max + slack;
        while text.floor_char_boundary(cut) < cut {
            cut += 1;
        }
        cut
    } else if line.start > start {
        line.start
    } else if line.end < last_line {
        // Exceed the slice limit to make progress when the first line alone fills it.
        text.line_range(text.line_of(want) + 1).start
    } else {
        return;
    };
    let clipped = cut > last_line;
    let redraw = out
        .tail
        .filter(|(from, _)| clipped && out.pos(*from) >= last_line)
        .map(|(from, _)| from..out.end);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    // The items go first, while their ranges still tell them apart.
    let removed = buffer.items.remove_before(cut);
    let lost_messages = removed.iter().any(|(_, item)| item.target.is_some());
    defer_drop(removed);
    let deleted = cx
        .edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.delete(start..cut));
    if deleted.is_err() || !sync(cx.editor(), b, None) {
        return;
    }
    let ed = cx.editor();
    if let Some(out) = output_mut(ed, b) {
        let origin = out.origin();
        out.clipped = clipped;
        out.trimmed_messages |= lost_messages;
        if redraw.is_none() && out.tail.is_some_and(|(from, _)| from < origin) {
            out.tail = None;
        }
        out.marks.drain_while(|m| m.start < origin);
        // Styles do not overlap. Keep a run that crosses a cut inside a line.
        out.styles.drain_while(|m| m.start + u64::from(m.len) <= origin);
        while out.links.front().is_some_and(|(range, _)| range.end <= origin) {
            out.pop_link();
        }
        out.mark_epoch += 1;
    }
    if let Some(range) = redraw
        && let Some(ns) = namespace(ed)
    {
        let face = faces(ed).map(|f| f.ellipsis);
        if let Some(buffer) = ed.buffers.get_mut(b) {
            set_tail(buffer, ns, face, range);
        }
    }
}

/// Keep the process mark before the footer so the parser never sees it.
pub(crate) fn write_footer(cx: &mut Cx<'_>, b: BufferId, footer: &str) {
    if !sync(cx.editor(), b, None) {
        return;
    }
    let ed = cx.editor();
    let Some(at) = output(ed, b).map(Output::end_pos) else {
        return;
    };
    let followers = followers(ed, b, at);
    let line = footer.strip_suffix('\n').unwrap_or(footer);
    let text = format!("\n{line}\n");
    let inserted = cx
        .edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.insert(at, &text));
    if inserted.is_err() {
        return;
    }
    let ed = cx.editor();
    ed.flush(b);
    let (ns, faces) = (namespace(ed), faces(ed));
    if let (Some(ns), Some(faces), Some(buffer)) = (ns, faces, ed.buffers.get_mut(b)) {
        let line_start = at + 1;
        let decos = footer_faces(line)
            .into_iter()
            .map(|(range, ok)| {
                let face = if ok { faces.info } else { faces.error };
                Decoration::highlight(line_start + range.start..line_start + range.end, face)
            })
            .collect();
        buffer
            .derived()
            .decor
            .replace(ns, Some(at..at + text.len()), decos);
    }
    move_followers(ed, b, &followers, at, at + text.len());
}

pub(crate) fn rewrite_header(cx: &mut Cx<'_>, b: BufferId, from: Pos, text: &str, face: Option<FaceId>) {
    if !sync(cx.editor(), b, None) {
        return;
    }
    let ed = cx.editor();
    // The blank line before the output must survive the rewrite.
    let Some(end) = ed
        .buffers
        .get(b)
        .map(|buffer| buffer.text().line_range(buffer.text().line_of(from)).end)
        .filter(|end| from <= *end && output(ed, b).is_some_and(|out| *end < out.start))
    else {
        return;
    };
    let shown = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.text().get_slice(from..end))
        .map(|slice| slice.to_string());
    if shown.as_deref() != Some(text) {
        let replaced = cx
            .edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .and_then(|mut tx| tx.replace(from..end, text));
        if replaced.is_err() || !sync(cx.editor(), b, None) {
            return;
        }
    }
    let ed = cx.editor();
    if let (Some(ns), Some(buffer)) = (namespace(ed), ed.buffers.get_mut(b)) {
        let end = from + text.len();
        let status = face.map(|id| Decoration::highlight(from..end, id));
        buffer
            .derived()
            .decor
            .replace(ns, Some(0..end + 1), status.into_iter().collect());
    }
}

/// Status byte ranges paired with whether they indicate success.
pub(crate) fn footer_faces(line: &str) -> Vec<(Range<usize>, bool)> {
    let Some((mode, rest)) = line.split_once(' ') else {
        return Vec::new();
    };
    if mode.is_empty() || !mode.chars().all(|c| c.is_alphabetic() || c == '/') {
        return Vec::new();
    }
    let at = mode.len() + 1;
    if rest.starts_with("finished") {
        return vec![(at..at + "finished".len(), true)];
    }
    let bad = [
        "exited abnormally",
        "interrupt",
        "killed",
        "terminated",
        "segmentation fault",
    ];
    let Some(word) = bad.iter().find(|w| rest.starts_with(**w)) else {
        return Vec::new();
    };
    let mut marks = vec![(at..at + word.len(), false)];
    if let Some(code_at) = rest.find("with code ").map(|i| i + "with code ".len()) {
        let digits = rest[code_at..].bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            marks.push((at + code_at..at + code_at + digits, false));
        }
    }
    marks
}

/// Match Emacs' closing line byte for byte, including the mode name and duration.
pub fn footer(mode: &str, message: &str, ended: &str, duration: Duration) -> String {
    format!(
        "{} {message} at {ended}, duration {}",
        mode_name(mode),
        duration_text(duration)
    )
}

pub fn mode_name(mode: &str) -> String {
    match mode {
        COMPILATION_MODE => "Compilation".to_owned(),
        crate::grep::RESULTS_MODE => "Grep".to_owned(),
        _ => {
            let mut chars = mode.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        }
    }
}

pub fn duration_text(d: Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 10.0 {
        format!("{secs:.2} s")
    } else if secs < 60.0 {
        format!("{secs:.1} s")
    } else {
        let whole = d.as_secs();
        format!("{}:{:02}:{:02}", whole / 3600, whole / 60 % 60, whole % 60)
    }
}

fn inherited(reg: &mut Registrar<'_>, parent: &str) -> FaceSpec {
    let parent = ensure_face(reg.editor(), parent);
    FaceSpec {
        inherit: smallvec![parent],
        ..FaceSpec::default()
    }
}

pub(crate) fn install_faces(reg: &mut Registrar<'_>) {
    let message = inherited(reg, "underline");
    let dir_enter = inherited(reg, "syntax-function-name");
    let dir_leave = inherited(reg, "syntax-builtin");
    let ellipsis = inherited(reg, "shadow");
    let faces = OutputFaces {
        error: reg.face("compile-error", palette_face(Some("red"), None)),
        warning: reg.face("compile-warning", palette_face(Some("yellow"), None)),
        info: reg.face("compile-info", palette_face(Some("cyan"), None)),
        line: reg.face("compile-line-number", palette_face(Some("cyan"), None)),
        column: reg.face("compile-column-number", palette_face(Some("cyan"), None)),
        message: reg.face(MESSAGE_FACE, message),
        dir_enter: reg.face("compile-directory-enter", dir_enter),
        dir_leave: reg.face("compile-directory-leave", dir_leave),
        ellipsis: reg.face("compile-ellipsis", ellipsis),
        run: reg.face("compile-mode-line-run", palette_face(Some("magenta"), None)),
        exit: reg.face("compile-mode-line-exit", palette_face(Some("cyan"), None)),
        fail: reg.face("compile-mode-line-fail", palette_face(Some("red"), None)),
        success: ensure_face(reg.editor(), "success"),
        failure: ensure_face(reg.editor(), "error"),
        dimmed: ensure_face(reg.editor(), "shadow"),
    };
    reg.extension(faces);
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    install_faces(reg);
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    let list = ned_core::mode::named(reg.editor(), "list")
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the list mode is not defined")))?;
    let owner = reg.unit();
    reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(COMPILATION_MODE),
        kind: ModeKind::Major,
        parent: Some(list),
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Compile")),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner,
        doc: Arc::from(
            "Output of compilations and exports: its messages are items that `\\<compile-output>\\[locus.next_no_select]` and `\\[locus.next]` walk.",
        ),
    })?;
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn raw_output(cx: &mut Cx<'_>) -> BufferId {
        let unit = cx.editor().units.open("test");
        install_faces(&mut Registrar::new(
            cx.editor(),
            unit,
            ned_core::registry::OwnerClass::User,
        ));
        create(cx, raw_spec()).unwrap()
    }

    fn raw_spec() -> OutputSpec {
        OutputSpec {
            name: Arc::from("raw"),
            dir: PathBuf::from("/src"),
            mode: Arc::from(COMPILATION_MODE),
            rules: None,
            header: None,
            history: HistoryPolicy::None,
        }
    }

    #[test]
    fn an_explicit_output_id_cannot_erase_a_visited_file() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.update(|cx| {
            let saved = raw_output(cx);
            cx.editor().buffers.get_mut(saved).unwrap().file = Some(ned_core::files::FileBinding {
                path: PathBuf::from("/src/build.txt"),
                ..Default::default()
            });
            let fresh = create_in(cx, raw_spec(), Some(saved), None).unwrap();
            assert_ne!(fresh, saved);
            assert_eq!(create(cx, raw_spec()).unwrap(), fresh);
        });
    }

    fn capped_harness() -> ned_app::headless::Harness {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let id = h.update(|cx| cx.editor().reg.options.id(MAX_BUFFER_BYTES.name).unwrap());
        h.run("cap", move |core| async move {
            core.set_option(id, ned_core::option::OptScope::Global, ned_core::Value::Int(4096))
                .await
                .unwrap();
        });
        h
    }

    #[test]
    fn a_clipped_line_counts_visible_columns_from_the_kept_text() {
        let mut h = capped_harness();
        let b = h.update(raw_output);
        let mut writer = h.update(|cx| worker::writer(cx, b)).unwrap();
        // The cut leaves 3584 bytes. Each tab reaches the next multiple of four.
        let kept = "\t中".repeat(896);
        let line = format!("{}{kept}", "a".repeat(2416));
        for part in [line.as_str(), "x"] {
            writer.write_blocking(part).unwrap();
            h.settle();
            h.update(|cx| {
                let ed = cx.editor();
                ed.flush(b);
                let buffer = ed.buffers.get(b).unwrap();
                let (_, id) = output(ed, b).unwrap().tail.unwrap();
                let (range, _, _) = buffer.decor().get(id).unwrap();
                assert_eq!(range, 99 * "\t中".len() + 1..buffer.text().len());
            });
        }
        assert_eq!(h.buffer("raw"), format!("{kept}x"));
    }

    #[test]
    fn trimming_a_raw_crlf_line_releases_its_links_and_keeps_crossing_links() {
        let mut h = capped_harness();
        let b = h.update(|cx| {
            let b = raw_output(cx);
            let out = output_mut(cx.editor(), b).unwrap();
            out.add_link(0..3000, "old".into());
            out.add_link(3000..5003, "crossing".into());
            out.add_link(5003..5005, "kept".into());
            b
        });
        let mut writer = h.update(|cx| worker::writer(cx, b)).unwrap();
        writer
            .write_blocking(&format!("{}\r\nnext\n", "a".repeat(5000)))
            .unwrap();
        writer.finish_blocking(None).unwrap();
        h.settle();
        assert_eq!(h.buffer("raw"), "next\n");
        h.update(|cx| {
            let out = output(cx.editor(), b).unwrap();
            assert_eq!(out.links.len(), 2);
            assert_eq!(out.link_at(5002).as_deref(), Some("crossing"));
            assert_eq!(out.link_at(5003).as_deref(), Some("kept"));
        });
    }

    #[test]
    fn redraws_after_many_links_fit_one_core_batch() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.update(|cx| {
            let b = raw_output(cx);
            let out = output_mut(cx.editor(), b).unwrap();
            let uri: Arc<str> = "link".into();
            for at in (0..200_000).step_by(2) {
                out.add_link(at..at + 1, Arc::clone(&uri));
            }
            out.add_link(200_000..200_002, uri);
            let clock = Stopwatch::start();
            for _ in 0..8_000 {
                out.cut_styles(200_001);
            }
            let busy = clock.busy();
            assert!(busy < ned_core::runtime::StallOracle::batch_limit(), "{busy:?}");
            assert_eq!(out.links.len(), 100_001);
            assert_eq!(out.link_at(200_000).as_deref(), Some("link"));
            assert!(out.link_at(200_001).is_none());
        });
    }

    #[test]
    fn link_addresses_that_show_nowhere_have_a_limit() {
        use ned_app::headless::{Harness, HarnessOpts};
        let mut h = Harness::new(HarnessOpts::default()).unwrap();
        h.update(|cx| {
            let b = raw_output(cx);
            let out = output_mut(cx.editor(), b).unwrap();
            let uri = "x".repeat(8 << 10);
            let most = (MAX_LINK_BYTES / link_cost(&uri)) as u64;
            for at in 0..most + 10 {
                out.add_link(at..at + 1, uri.as_str().into());
            }
            assert_eq!(out.links.len() as u64, most);
            assert!(out.link_at(9).is_none() && out.link_at(most + 9).is_some());
            out.cut_styles(20);
            assert_eq!((out.links.len(), out.link_bytes), (10, 10 * link_cost(&uri)));
        });
    }
}
