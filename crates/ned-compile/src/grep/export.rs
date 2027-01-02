// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Export matching lines as `file:line:text` rows. Grep rules ignore directory messages
//! so a hit containing `Entering directory` cannot redirect later hits.
//! Rows become editable only after placement and decoration are complete.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use ned_base::{
    BatchLimits, BatchSink, BufferId, CancelToken, ColumnUnit, ItemKey, Merge, Pos, Prio, batch_reader,
};
use ned_complete::export::{Export, ExportKey, Exporter, define_exporter, export_category, export_list};
use ned_complete::input;
use ned_complete::pickers::external::RgOutput;
use ned_complete::pickers::rg;
use ned_complete::session::{self, SessionRecipe};
use ned_complete::source::{Candidate, CandidateBatch, Category};
use ned_core::buffer::Buffer;
use ned_core::buffer::provider::{BufferProvider, Refresh};
use ned_core::edit::{Caps, Origin};
use ned_core::editor::Editor;
use ned_core::face::ensure_face;
use ned_core::files::visit::resolve_path;
use ned_core::list::header::{Count, GAP, Noun, search_header};
use ned_core::list::line_targets::{self, LineTargets};
use ned_core::list::{FileRef, Item, LocPos, Target, Visit, align, editable, locus, provider, target};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{BatchApply, Progress, Stopwatch, TaskScope};
use ned_core::view::View;
use ned_core::{AsyncCx, CmdError, Cx};
use ned_platform::path::{Style, is_absolute_in, shown_in};
use ned_text::{Decoration, HistoryPolicy, SelectionSet};

use unicode_width::UnicodeWidthChar;

use super::RESULTS_MODE;
use super::edit::{OriginalRows, row_location};
use crate::buffer::{self, OutputSpec};
use crate::worker::{CompileDelta, GrepSources, LazyShaper};

pub const PICKER: &str = "grep";

pub const NAMESPACE: &str = "grep";

pub const MATCH_FACE: &str = "match";

const ORIGIN: &str = "grep.export";

const CHUNK: usize = 32 << 10;

const PLACE_SLICE: Duration = Duration::from_micros(750);

const PLACE_STEP: usize = 256;

/// Estimated cost of placing one row, in equivalent bytes of output for the batch budget.
const PLACE_WEIGHT: usize = 64;

/// Hold the old frame just beyond `input.gate_ms` while waiting for the first new row.
const ROWS_HOLD: Duration = Duration::from_millis(250);

struct GrepExporter;

impl Exporter for GrepExporter {
    fn export(&self, cx: &mut Cx<'_>, mut export: Export) -> Result<BufferId, CmdError> {
        let output = rg::output(&rg::flags_in(cx.editor(), &export.dir), &export.input);
        if output != RgOutput::Json {
            export.category = Category::File;
            return if output == RgOutput::Counts {
                export_list(cx, export)
            } else {
                export_category(cx, export)
            };
        }
        // The inline layout adds its own `-l` to show files. Rerunning without it exports the
        // matching lines shown by the list layout.
        let files_shown = export.candidates.iter().all(|candidate| candidate.path);
        let shown = input::shown(&export.input);
        let name = buffer_name(cx.editor(), &shown)?;
        let prefix = search_header(&export.source, &shown, export.place(), None);
        let rerun = files_shown && export.recipe.is_some();
        if files_shown {
            ned_base::defer_drop(std::mem::take(&mut export.candidates));
        }
        let lines = LineTargets::starting(
            cx.editor(),
            export.recipe.as_mut().and_then(|r| r.searched.take()),
        );
        let b = fill(
            cx,
            &name,
            export.dir,
            prefix,
            (!rerun).then_some(export.candidates),
        )?;
        if let Some(buffer) = cx.editor().buffers.get_mut(b) {
            buffer.ext.insert(lines);
            buffer.provider = export
                .recipe
                .map(|recipe| Rc::new(Rerun { recipe }) as Rc<dyn BufferProvider>);
        }
        if rerun {
            cx.spawn(TaskScope::Detached, "grep.export-lines", move |core| {
                Box::pin(async move {
                    if let Err(err) = provider::refresh(&core, b, Refresh::Rerun).await {
                        let _ = core.update(|cx| cx.editor().report_error("grep", &err));
                    }
                })
            });
        }
        Ok(b)
    }
}

fn buffer_name(ed: &Editor, input: &str) -> Result<String, CmdError> {
    let base = format!("grep: {input}");
    let mode = buffer::output_mode(ed, RESULTS_MODE)?;
    let takes = |name: &str| {
        mode.find(ed, name, None)
            .map_or_else(|| ed.buffers.by_name(name).is_none(), |b| reusable(ed, b))
    };
    if takes(&base) {
        return Ok(base);
    }
    Ok((2_usize..)
        .map(|n| format!("{base}<{n}>"))
        .find(|name| takes(name))
        .unwrap_or(base))
}

/// A command owns its destination even after exit or restore. Its buffer can have undo disabled.
fn reusable(ed: &Editor, b: BufferId) -> bool {
    buffer::is_output(ed, b)
        && ed
            .buffers
            .get(b)
            .is_some_and(|buffer| buffer::derives_from(ed, buffer.major, RESULTS_MODE))
        && crate::run::last_request(ed, b).is_none()
        && !editable::is_editing(ed, b)
}

/// Count the same rows the worker writes, including text-only hits. The count
/// spans all batches of a refresh and excludes context and unparseable rows.
#[derive(Default)]
struct Hits {
    matches: usize,
    files: HashSet<String>,
}

impl Hits {
    fn record(&mut self, row: &Row<'_>) {
        if !row.context {
            self.matches += 1;
            if !self.files.contains(row.file.as_ref()) {
                self.files.insert(row.file.to_string());
            }
        }
    }

    fn count(&self) -> Count {
        Count::new(self.matches, Noun::MATCH).within(self.files.len(), Noun::FILE)
    }
}

fn fill(
    cx: &mut Cx<'_>,
    name: &str,
    dir: PathBuf,
    prefix: String,
    candidates: Option<Vec<Candidate>>,
) -> Result<BufferId, CmdError> {
    let existing = buffer::output_mode(cx.editor(), RESULTS_MODE)?.find(cx.editor(), name, None);
    let header = format!("{prefix}{GAP}Searching…\n");
    let rerun = candidates.is_none();
    let (rows, sink, stop) = prepare(cx, existing, name, dir, header, candidates.unwrap_or_default())?;
    let b = rows.buffer;
    cancel_refresh(cx.editor(), b);
    if rerun {
        return Ok(b);
    }
    cx.spawn(TaskScope::Detached, "grep.export", move |core| {
        Box::pin(async move {
            if let Ok(rows) = stream_batch(&core, rows, &sink, &stop).await {
                let _ = core.update(|cx| rows.finish_header(cx, &prefix, None));
            }
        })
    });
    Ok(b)
}

fn cancel_refresh(ed: &mut Editor, b: BufferId) {
    if let Some((generation, _)) = provider::begin(ed, b) {
        provider::end(ed, b, generation);
    }
}

pub(super) fn original_rows(b: &Buffer) -> Option<Arc<OriginalRows>> {
    b.ext.get::<Writing>()?.original.clone()
}

/// A saved export belongs to the user. Give the selected row its own output
/// without parsing the printed path or changing the document's undo history.
fn copy_row(
    cx: &mut Cx<'_>,
    buf: BufferId,
    prefix: Range<Pos>,
    item: Item,
    header: &str,
) -> Result<(BufferId, ItemKey), CmdError> {
    let b = cx.editor().buffers.get(buf).ok_or(CmdError::Cancelled)?;
    let name = format!("grep: {}", b.name());
    let writing = b.ext.get::<Writing>().ok_or(CmdError::Cancelled)?;
    let dir = writing.dir.clone();
    let provider = b.provider.clone();
    let mut delta = CompileDelta::default();
    if let Some((path, _)) = row_location(&item) {
        let full = resolve_path(&dir, path);
        if let Some(stat) = b
            .ext
            .get::<buffer::Output>()
            .and_then(|out| out.sources.get(&full))
        {
            delta.sources.push((full, stat.clone()));
        }
    }
    let row = b.text().line_range(b.text().line_of(prefix.start));
    let offset = prefix.start - row.start;
    delta.text.push_str(&b.text().slice(row).to_cow());
    delta.text.push('\n');
    delta
        .items
        .push_back((offset as u64..(offset + prefix.len()) as u64, item));
    delta.counts.errors = 1;
    let (rows, _) = destination(cx, None, &name, dir, format!("{header}\n"), Vec::new())?;
    let copy = rows.buffer;
    buffer::apply(cx, &mut delta.stamped(copy, rows.generation));
    let ed = cx.editor();
    ed.flush(copy);
    let b = ed.buffers.get_mut(copy).ok_or(CmdError::Cancelled)?;
    b.provider = provider;
    let at = header.len() + 1 + offset;
    let copied = b.items.at(at).ok_or(CmdError::Cancelled)?;
    let view = target::show(cx, copy, Visit::Here)?;
    cx.editor().views[view].sels = SelectionSet::new(at);
    Ok((copy, copied))
}

/// Keep the actual row and its key. The printed path and column need not
/// identify the original target, and an open file may have moved the hit.
pub(super) fn refine(cx: &mut Cx<'_>, buf: BufferId, key: ItemKey) -> Result<(), CmdError> {
    let ed = cx.editor();
    if editable::is_editing(ed, buf) || !buffer::sync(ed, buf, None) {
        return Err(CmdError::Cancelled);
    }
    let b = ed.buffers.get(buf).ok_or(CmdError::Cancelled)?;
    let prefix = b.items.range(key).ok_or(CmdError::Cancelled)?;
    let item = b.items.get(key).ok_or(CmdError::Cancelled)?.clone();
    let original = original_rows(b).or_else(|| OriginalRows::other_hits(b, &item));
    let text = b.text();
    let header = text.slice(text.line_range(0)).to_string();
    let title = header.rsplit_once(GAP).map_or(header.as_str(), |p| p.0);
    let count = Count::new(1, Noun::MATCH).within(1, Noun::FILE);
    let header = format!("{title}{GAP}{count}");
    let (dest, kept) = if buffer::visits_file(ed, buf) {
        copy_row(cx, buf, prefix, item, &header)?
    } else {
        let line = text.line_of(prefix.start);
        let row = text.line_range(line).start..text.line_range(line + 1).start;
        let first = text.line_range(1).start;
        let len = text.len();
        cx.edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .and_then(|mut tx| {
                tx.delete(row.end..len)?;
                tx.delete(first..row.start)
            })
            .map_err(|e| CmdError::user(e.to_string()))?;
        let ed = cx.editor();
        cancel_refresh(ed, buf);
        let out = buffer::output_mut(ed, buf).ok_or(CmdError::Cancelled)?;
        out.retain_grep_row(row);
        let b = ed.buffers.get_mut(buf).ok_or(CmdError::Cancelled)?;
        let (_, removed) = b.items.update_all(vec![(prefix, item)], vec![Some(key)]);
        ned_base::defer_drop(removed);
        (buf, key)
    };
    let ed = cx.editor();
    let lines = ed
        .buffers
        .get(buf)
        .and_then(|b| b.ext.get::<LineTargets>())
        .map(|l| l.single(key, kept));
    let generation = buffer::output(ed, dest).ok_or(CmdError::Cancelled)?.generation;
    let b = ed.buffers.get_mut(dest).ok_or(CmdError::Cancelled)?;
    let w = b.ext.get_mut::<Writing>().ok_or(CmdError::Cancelled)?;
    w.stop.cancel();
    w.generation = generation;
    w.original = original;
    w.placed = true;
    w.anchors.clear();
    w.final_header = None;
    if let Some(lines) = lines {
        b.ext.insert(lines);
    }
    buffer::rewrite_header(cx, dest, 0, &header, None);
    ned_core::edit::commit::commit_buffer(cx, dest);
    let ed = cx.editor();
    align_hit(ed, dest, kept);
    line_targets::anchor_open_files(ed, dest);
    buffer::show_status(ed, dest);
    buffer::settle_marks(cx, dest);
    cx.gate().release_frame_for(dest);
    Ok(())
}

/// The selected row may have been indexed before its match face was placed.
fn align_hit(ed: &mut Editor, buf: BufferId, key: ItemKey) {
    let Some(b) = ed.buffers.get_mut(buf) else { return };
    let Some(range) = b.items.range(key) else { return };
    align::reset(b);
    align::widen_rows(b, range.clone());
    let Some(item) = b
        .items
        .get(key)
        .filter(|i| i.flags.contains(ned_core::list::ItemFlags::SHOW_COLUMN))
    else {
        return;
    };
    let Some(Target::Location { at, end, .. }) = &item.target else {
        return;
    };
    let LocPos::LineCol { line, col, unit } = *at else {
        return;
    };
    let column = Column::new(line, col, unit, *end);
    let stop = b.text().line_range(b.text().line_of(range.start)).end;
    let matched = b
        .text()
        .get_slice(range.end..stop)
        .and_then(|text| column.matched(&text.to_cow(), range.len()));
    let Some(out) = buffer::output(ed, buf) else {
        return;
    };
    let mark = RowMark {
        offset: out.offset(range.start),
        matched,
        width: location_width(line, col),
    };
    place(ed, buf, &[mark]);
}

/// A command taking over this destination owns both the rows and the refresh key.
pub(crate) fn detach(ed: &mut Editor, b: BufferId) {
    if let Some(buf) = ed.buffers.get_mut(b)
        && buf.ext.remove::<Writing>().is_some()
    {
        buf.provider = None;
        cancel_refresh(ed, b);
    }
}

fn prepare(
    cx: &mut Cx<'_>,
    existing: Option<BufferId>,
    name: &str,
    dir: PathBuf,
    header: String,
    candidates: Vec<Candidate>,
) -> Result<(Rows, BatchSink<Batch>, CancelToken), CmdError> {
    let (rows, stop) = destination(cx, existing, name, dir, header, candidates)?;
    let (sink, applier) = BatchApply::new(&cx.services().core, ORIGIN, BatchLimits::BYTES, apply_batch);
    cx.attach_stream(ExportStream {
        inner: applier,
        buffer: rows.buffer,
        generation: rows.generation,
        anchored: 0,
        ended: false,
    });
    Ok((rows, sink, stop))
}

fn destination(
    cx: &mut Cx<'_>,
    existing: Option<BufferId>,
    name: &str,
    dir: PathBuf,
    header: String,
    candidates: Vec<Candidate>,
) -> Result<(Rows, CancelToken), CmdError> {
    let dir = ned_platform::path::into_shown(dir);
    let spec = OutputSpec {
        name: Arc::from(name),
        dir: dir.clone(),
        mode: Arc::from(RESULTS_MODE),
        rules: None,
        header: Some(Arc::from(header)),
        // Edit sessions need undo. Output writes are undo barriers.
        history: HistoryPolicy::Record,
    };
    let b = buffer::create_in(cx, spec, existing, None)?;
    cx.gate().hold_frame_for(b, ROWS_HOLD);
    let ed = cx.editor();
    let taken = || CmdError::user("The grep buffer is written already");
    let out = buffer::output_mut(ed, b).ok_or_else(taken)?;
    let generation = out.generation;
    let shaper = out.take_shaper().ok_or_else(taken)?;
    locus::set_last(ed, b);
    let stop = CancelToken::detached();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(Writing {
            dir: dir.clone(),
            original: None,
            stop: stop.clone(),
            generation,
            placed: false,
            anchors: Vec::new(),
            context: Vec::new(),
            final_header: None,
        });
    }
    let rows = Rows {
        candidates,
        hits: Hits::default(),
        sources: GrepSources::new(dir.clone(), Arc::clone(&cx.services().vfs)),
        dir,
        next: 0,
        offset: 0,
        shaper,
        buffer: b,
        generation,
    };
    Ok((rows, stop))
}

/// Replacing or dropping this extension cancels the previous export.
struct Writing {
    dir: PathBuf,
    original: Option<Arc<OriginalRows>>,
    final_header: Option<String>,
    anchors: Vec<Anchor>,
    context: Vec<ContextRow>,
    stop: CancelToken,
    generation: u64,
    placed: bool,
}

/// Context has no editable field or jump target, but can disambiguate identical hits.
#[derive(Debug)]
pub(super) struct ContextRow {
    pub path: PathBuf,
    pub line: u32,
    pub text: Arc<str>,
}

pub(super) fn context(buffer: &ned_core::buffer::Buffer) -> &[ContextRow] {
    buffer.ext.get::<Writing>().map_or(&[], |w| &w.context)
}

struct Anchor {
    view: ned_base::ViewId,
    file: FileRef,
    at: LocPos,
    /// The row in the export, in case the match disappears.
    row: u32,
    /// Output edits leave the write count at zero. Moving back to the same byte counts as a write.
    selection: u64,
}

impl Anchor {
    fn waiting(&self, view: &View, b: BufferId) -> bool {
        let sels = &view.sels;
        view.buffer == b
            && sels.generation() == self.selection
            && sels.writes() == 0
            && !sels.region.is_active()
    }

    fn matches(&self, item: &Item) -> bool {
        matches!(&item.target, Some(Target::Location { file, at, .. }) if *file == self.file && *at == self.at)
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub(crate) fn is_export(ed: &Editor, b: BufferId) -> bool {
    ed.buffers
        .get(b)
        .is_some_and(|buffer| buffer.ext.get::<Writing>().is_some())
}

pub(crate) fn writes(ed: &Editor, b: BufferId, generation: u64) -> bool {
    buffer::output(ed, b).is_some_and(|out| out.generation == generation)
        && ed
            .buffers
            .get(b)
            .and_then(|buffer| buffer.ext.get::<Writing>())
            .is_some_and(|w| w.generation == generation)
}

/// Even buffers without an export must wait for their marks to settle.
pub(crate) fn is_complete(ed: &Editor, b: BufferId) -> bool {
    ed.buffers
        .get(b)
        .is_some_and(|buffer| buffer.ext.get::<Writing>().is_none_or(|w| w.placed))
        && buffer::marks_settled(ed, b)
}

struct Rows {
    candidates: Vec<Candidate>,
    hits: Hits,
    sources: GrepSources,
    dir: PathBuf,
    next: usize,
    offset: u64,
    shaper: LazyShaper,
    buffer: BufferId,
    generation: u64,
}

impl Rows {
    fn chunk(&mut self) -> Batch {
        let mut text = String::with_capacity(CHUNK + CHUNK / 8);
        let mut marks = Vec::new();
        let mut targets = Vec::new();
        let mut context = Vec::new();
        while let Some(candidate) = self.candidates.get_mut(self.next).filter(|_| text.len() < CHUNK) {
            self.next += 1;
            let Some(row) = Row::of(candidate, &self.dir) else {
                continue;
            };
            self.hits.record(&row);
            let offset = self.offset + text.len() as u64;
            let matched = row.write(&mut text);
            let line = row.line;
            let column = row.column;
            let original = row.context.then(|| Arc::from(row.text));
            let Some(target) = candidate.target.take() else {
                continue;
            };
            if let Some(text) = original {
                if let Target::Location {
                    file: FileRef::Path(path),
                    ..
                } = target
                {
                    context.push(ContextRow { path, line, text });
                }
            } else if let Some(column) = column {
                targets.push((offset, target, candidate.grep_stat.take()));
                marks.push(RowMark {
                    offset,
                    matched,
                    width: location_width(line, column.col),
                });
            }
        }
        self.offset += text.len() as u64;
        // The index can yield before decoration. Publish the original path and
        // match range with the item, even for the last row in the chunk.
        let shaper = self.shaper.get();
        let mut delta = shaper.shape(&text, &[]);
        delta.merge(shaper.finish());
        let mut items = delta.items.iter_mut().peekable();
        for (offset, target, stat) in targets {
            while items.next_if(|(range, _)| range.start < offset).is_some() {}
            if let Some((_, item)) = items.next_if(|(range, _)| range.start == offset) {
                item.target = Some(target);
                item.flags.insert(ned_core::list::ItemFlags::SHOW_COLUMN);
                if let Some(stat) = stat
                    && let Some((path, _)) = row_location(item)
                {
                    self.sources.searched(path, &stat, &mut delta.sources);
                }
            }
        }
        Batch {
            buffer: self.buffer,
            generation: self.generation,
            rows: Some(delta.stamped(self.buffer, self.generation)),
            places: marks,
            context,
            placed: 0,
        }
    }

    fn is_done(&self) -> bool {
        self.next >= self.candidates.len()
    }

    /// Set the summary before closing the stream. It is applied once all marks are in place.
    fn finish_header(&self, cx: &mut Cx<'_>, prefix: &str, failure: Option<&str>) {
        if let Some(w) = cx
            .editor()
            .buffers
            .get_mut(self.buffer)
            .and_then(|b| b.ext.get_mut::<Writing>())
            .filter(|w| w.generation == self.generation && !w.stop.is_cancelled())
        {
            let warning = if failure.is_some() { " (incomplete)" } else { "" };
            w.final_header = Some(format!("{prefix}{GAP}{}{warning}", self.hits.count()));
            if let Some(message) = failure {
                cx.editor().message(message);
            }
        }
    }
}

async fn stream_batch(
    core: &AsyncCx,
    mut rows: Rows,
    sink: &BatchSink<Batch>,
    stop: &CancelToken,
) -> Result<Rows, CmdError> {
    loop {
        let (back, mut chunk) = core
            .services()
            .cpu
            .run(Prio::Interactive, stop.clone(), move |_| {
                let chunk = rows.chunk();
                if rows.is_done() {
                    rows.candidates.clear();
                }
                (rows, chunk)
            })
            .await?;
        rows = back;
        if let Some(delta) = &mut chunk.rows {
            rows.sources.capture(delta, stop).await?;
        }
        // Release the CPU worker before waiting for the core to catch up.
        sink.push(chunk).await.map_err(|_| CmdError::Cancelled)?;
        if rows.is_done() {
            return Ok(rows);
        }
    }
}

#[derive(Debug)]
struct Batch {
    rows: Option<CompileDelta>,
    places: Vec<RowMark>,
    context: Vec<ContextRow>,
    placed: usize,
    buffer: BufferId,
    generation: u64,
}

impl Merge for Batch {
    fn merge(&mut self, later: Self) {
        // Insert all merged rows before placing matches on them.
        match (&mut self.rows, later.rows) {
            (Some(rows), Some(more)) => rows.merge(more),
            (rows, more @ Some(_)) => *rows = more,
            (_, None) => {}
        }
        self.places.extend(later.places);
        self.context.extend(later.context);
    }

    fn weight(&self) -> usize {
        let rows = self.rows.as_ref().map_or(0, Merge::weight);
        rows + PLACE_WEIGHT * (self.places.len() - self.placed + self.context.len())
    }
}

/// After interruption, retained rows become editable once the last complete chunk is applied.
struct ExportStream {
    inner: BatchApply<Batch>,
    buffer: BufferId,
    generation: u64,
    anchored: usize,
    ended: bool,
}

impl ned_core::runtime::StreamStep for ExportStream {
    fn id(&self) -> u64 {
        self.inner.id()
    }
    fn origin(&self) -> &'static str {
        ORIGIN
    }
    fn is_idle(&self) -> bool {
        self.inner.is_idle() && !self.inner.is_finished()
    }
    fn is_finished(&self) -> bool {
        self.ended
    }
    fn step(&mut self, cx: &mut Cx<'_>) -> Progress {
        let progress = self.inner.step(cx);
        if self.inner.is_finished() {
            if !writes(cx.editor(), self.buffer, self.generation) {
                self.ended = true;
                return progress;
            }
            // Even an export with no matching open file can have thousands
            // of paths to check. Keep it read-only until tracking is complete.
            let end = self.anchored + PLACE_STEP;
            if !line_targets::anchor_rows(cx.editor(), self.buffer, self.anchored..end) {
                self.anchored = end;
                return Progress::More;
            }
            self.ended = true;
            // A refresh with no batches still needs to release the frame.
            cx.gate().release_frame_for(self.buffer);
            buffer::settle_marks(cx, self.buffer);
            let final_header = cx
                .editor()
                .buffers
                .get_mut(self.buffer)
                .and_then(|b| b.ext.get_mut::<Writing>())
                .filter(|w| w.generation == self.generation)
                .and_then(|w| {
                    w.placed = true;
                    w.final_header.take()
                });
            if let Some(header) = final_header {
                buffer::rewrite_header(cx, self.buffer, 0, &header, None);
            }
            settle_anchors(cx.editor(), self.buffer, self.generation);
        }
        progress
    }
}

fn apply_batch(cx: &mut Cx<'_>, batch: &mut Batch) -> Progress {
    if let Some(rows) = &mut batch.rows {
        let progress = buffer::apply(cx, rows);
        // Late rows from an older refresh must not release the current hold.
        if writes(cx.editor(), batch.buffer, batch.generation) {
            cx.gate().release_frame_for(batch.buffer);
        }
        if progress == Progress::More {
            return Progress::More;
        }
        batch.rows = None;
    }
    let ed = cx.editor();
    if !writes(ed, batch.buffer, batch.generation) {
        return Progress::Done;
    }
    if let Some(w) = ed
        .buffers
        .get_mut(batch.buffer)
        .and_then(|b| b.ext.get_mut::<Writing>())
    {
        w.context.append(&mut batch.context);
    }
    let slice = Stopwatch::start();
    while batch.placed < batch.places.len() {
        if slice.busy() >= PLACE_SLICE {
            return Progress::More;
        }
        let to = (batch.placed + PLACE_STEP).min(batch.places.len());
        place(ed, batch.buffer, &batch.places[batch.placed..to]);
        batch.placed = to;
    }
    Progress::Done
}

/// Rows without an item (e.g. a shell path) still get the match face.
fn place(ed: &mut Editor, b: BufferId, rows: &[RowMark]) {
    let Some(out) = buffer::output(ed, b) else {
        return;
    };
    let starts: Vec<Pos> = rows.iter().map(|row| out.pos(row.offset)).collect();
    let (ns, face) = (ed.reg.namespaces.id(NAMESPACE), ed.reg.faces.id(MATCH_FACE));
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let mut decos = Vec::new();
    let mut width = 0;
    for (row, &start) in rows.iter().zip(&starts) {
        if let (Some(face), Some(matched)) = (face, &row.matched) {
            let range = start + matched.start as usize..start + matched.end as usize;
            decos.push(Decoration::highlight(range, face));
        }
        width = width.max(row.width);
    }
    if width > 0 {
        align::widen_locations(buffer, width);
    }
    if let (Some(ns), Some(first), Some(last)) = (ns, decos.first(), decos.last()) {
        let within = first.range.start..last.range.end;
        buffer.derived().decor.replace(ns, Some(within), decos);
    }
    let anchors = buffer
        .ext
        .get_mut::<Writing>()
        .map(|w| std::mem::take(&mut w.anchors))
        .unwrap_or_default();
    if anchors.is_empty() {
        return;
    }
    let mut waiting = Vec::new();
    for anchor in anchors {
        let Some(v) = ed.views.get_mut(anchor.view).filter(|v| anchor.waiting(v, b)) else {
            continue;
        };
        let target_at = starts.iter().copied().find(|&start| {
            buffer
                .items
                .at(start)
                .and_then(|k| buffer.items.get(k))
                .is_some_and(|item| anchor.matches(item))
        });
        if let Some(start) = target_at {
            v.sels = SelectionSet::new(start);
        } else {
            waiting.push(anchor);
        }
    }
    if let Some(w) = buffer.ext.get_mut::<Writing>() {
        w.anchors = waiting;
    }
}

/// Text-only results have no column to [`place`], so look up their parsed locations here.
fn settle_anchors(ed: &mut Editor, b: BufferId, generation: u64) {
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let Some(anchors) = buffer
        .ext
        .get_mut::<Writing>()
        .filter(|w| w.generation == generation)
        .map(|w| std::mem::take(&mut w.anchors))
        .filter(|anchors| !anchors.is_empty())
    else {
        return;
    };
    let last = buffer.text().line_count().saturating_sub(1);
    if last == 0 {
        return;
    }
    for anchor in anchors {
        let Some(v) = ed.views.get_mut(anchor.view).filter(|v| anchor.waiting(v, b)) else {
            continue;
        };
        let start = buffer
            .items
            .first(|_, item| anchor.matches(item))
            .and_then(|key| buffer.items.range(key))
            .unwrap_or_else(|| buffer.text().line_range(anchor.row.min(last)))
            .start;
        v.sels = SelectionSet::new(start);
    }
}

struct StopOnDrop(CancelToken);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn location_width(line: u32, col: u32) -> usize {
    (line.ilog10() + col.saturating_add(1).ilog10() + 3) as usize
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Column {
    col: u32,
    end: Option<u32>,
    unit: ColumnUnit,
}

impl Column {
    fn new(line: u32, col: u32, unit: ColumnUnit, end: Option<LocPos>) -> Self {
        let end = match end {
            Some(LocPos::LineCol {
                line: l,
                col,
                unit: u,
            }) if l == line && u == unit => Some(col),
            _ => None,
        };
        Self { col, end, unit }
    }

    fn matched(self, text: &str, offset: usize) -> Option<Range<u32>> {
        let from = byte_of(text, self.col, self.unit);
        let to = byte_of(text, self.end?, self.unit);
        let within = |at: usize| u32::try_from(offset + at).ok();
        (from < to).then_some(within(from)?..within(to)?)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RowMark {
    offset: u64,
    /// The match, in bytes from the row's start.
    matched: Option<Range<u32>>,
    width: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct Row<'a> {
    file: Cow<'a, str>,
    line: u32,
    text: &'a str,
    context: bool,
    column: Option<Column>,
}

impl<'a> Row<'a> {
    fn of(candidate: &'a Candidate, dir: &Path) -> Option<Row<'a>> {
        let row = match &candidate.target {
            Some(Target::Location {
                file: FileRef::Path(path),
                at: LocPos::LineCol { line, col, unit },
                end,
            }) if *line > 0 => {
                let file = path.strip_prefix(dir).unwrap_or(path).to_string_lossy();
                // The picker names hits from its search root, which can differ from the export directory.
                let (text, context) = candidate
                    .group
                    .as_deref()
                    .and_then(|group| after_file(&candidate.text, group, *line))
                    .or_else(|| {
                        parse_matching(&candidate.text, Style::HOST, |name, number| {
                            number == *line && (name == file || Path::new(name) == path)
                        })
                        .map(|row| (row.text, row.context))
                    })
                    .or_else(|| {
                        candidate
                            .group
                            .as_ref()
                            .and_then(|_| strip_line(&candidate.text, *line))
                    })
                    .unwrap_or((&candidate.text, false));
                Row {
                    file,
                    line: *line,
                    text,
                    context,
                    column: (!context).then(|| Column::new(*line, *col, *unit, *end)),
                }
            }
            _ => parse(&candidate.text, Style::HOST)?,
        };
        let usable = !row.file.is_empty() && !row.file.contains(['\n', '\0']);
        usable.then_some(row)
    }

    /// Use NUL for names the grep rules would misread. Replacing embedded line breaks
    /// and NULs keeps one row per hit but prevents edits from matching the source.
    fn write(&self, out: &mut String) -> Option<Range<u32>> {
        let start = out.len();
        out.push_str(&self.file);
        out.push(if plain(&self.file) { ':' } else { '\0' });
        let _ = write!(out, "{}{}", self.line, if self.context { '-' } else { ':' });
        let text_at = out.len() - start;
        let text = self.text.strip_suffix('\r').unwrap_or(self.text);
        if text.contains(['\n', '\0']) {
            out.push_str(&text.replace(['\n', '\0'], " "));
        } else {
            out.push_str(text);
        }
        out.push('\n');
        self.column?.matched(text, text_at)
    }
}

pub(super) fn byte_of(text: &str, col: u32, unit: ColumnUnit) -> usize {
    let col = col as usize;
    match unit {
        ColumnUnit::Byte => (0..=col.min(text.len()))
            .rev()
            .find(|&at| text.is_char_boundary(at))
            .unwrap_or(0),
        ColumnUnit::Char => text.char_indices().nth(col).map_or(text.len(), |(at, _)| at),
        ColumnUnit::Utf16 => counted(text, col, |_, c| c.len_utf16()),
        ColumnUnit::Display { tab } => {
            let tab = (tab as usize).max(1);
            counted(text, col, |cells, c| match c {
                '\t' => tab - cells % tab,
                c => c.width().unwrap_or(0),
            })
        }
    }
}

fn counted(text: &str, col: usize, units: impl Fn(usize, char) -> usize) -> usize {
    let mut seen = 0;
    for (at, c) in text.char_indices() {
        if seen >= col {
            return at;
        }
        seen += units(seen, c);
    }
    text.len()
}

fn after_file<'t>(text: &'t str, file: &str, line: u32) -> Option<(&'t str, bool)> {
    let rest = text.strip_prefix(file)?.strip_prefix([':', '\0'])?;
    strip_line(rest, line)
}

/// Without a target or NUL separator, the first `:number:` after a name ends the path.
fn parse(text: &str, style: Style) -> Option<Row<'_>> {
    parse_matching(text, style, |_, _| true)
}

/// A known target disambiguates colons inside a printed file name.
fn parse_matching(text: &str, style: Style, accepts: impl Fn(&str, u32) -> bool) -> Option<Row<'_>> {
    let row = |file, rest| {
        let (line, text) = line_prefix(rest)?;
        let file = shown_in(file, style);
        accepts(&file, line).then_some(Row {
            file,
            line,
            text,
            context: false,
            column: None,
        })
    };
    if let Some(found) = text.split_once('\0').and_then(|(file, rest)| row(file, rest)) {
        return Some(found);
    }
    text.match_indices(':')
        .filter(|(at, _)| *at > 0)
        .find_map(|(at, _)| row(&text[..at], &text[at + 1..]))
}

fn line_prefix(s: &str) -> Option<(u32, &str)> {
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    let line = s.get(..digits)?.parse::<u32>().ok().filter(|n| *n > 0)?;
    Some((line, s.get(digits..)?.strip_prefix(':')?))
}

fn strip_line(s: &str, line: u32) -> Option<(&str, bool)> {
    let (digits, text) = s.split_once([':', '-'])?;
    (digits.parse::<u32>().ok()? == line).then_some((text, s.as_bytes()[digits.len()] == b'-'))
}

/// The grep rules accept a drive prefix before the two or more characters of a colon-free path.
fn plain(file: &str) -> bool {
    match file.split_once(':') {
        None => file.chars().nth(1).is_some(),
        Some((drive, rest)) => {
            drive.len() == 1 && is_absolute_in(file, Style::Windows) && rest.len() >= 2 && !rest.contains(':')
        }
    }
}

struct Rerun {
    recipe: SessionRecipe,
}

impl BufferProvider for Rerun {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        _why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        let recipe = self.recipe.clone();
        Box::pin(async move { rerun(&cx, buf, &recipe).await })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Owned(format!(
            "the {} picker, input {}",
            self.recipe.picker,
            input::shown(&self.recipe.input)
        ))
    }
}

fn prepare_rerun(
    cx: &mut Cx<'_>,
    buf: BufferId,
    dir: PathBuf,
    header: String,
) -> Result<(Rows, BatchSink<Batch>, CancelToken), CmdError> {
    let ed = cx.editor();
    if editable::is_editing(ed, buf) {
        return Err(CmdError::user("Finish editing the results before refreshing"));
    }
    ed.flush(buf);
    let b = ed.buffers.get(buf).ok_or(CmdError::Cancelled)?;
    let mut anchors: Vec<_> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buf)
        .filter_map(|(view, v)| {
            // A match owns its whole row, but its item covers the prefix only.
            let row = b.text().line_of(v.sels.primary().head);
            let start = b.text().line_range(row).start;
            let target = b.items.get(b.items.at(start)?)?.target.as_ref()?;
            let Target::Location { file, at, .. } = target else {
                return None;
            };
            Some(Anchor {
                view,
                file: file.clone(),
                at: *at,
                row,
                selection: 0,
            })
        })
        .collect();
    let name = b.name().to_string();
    let (rows, sink, stop) = prepare(cx, Some(buf), &name, dir, header, Vec::new())?;
    // Keep the selection buffer::create left at the first output byte. On the
    // folded header the command's own settling would count as a cursor move.
    let ed = cx.editor();
    for anchor in &mut anchors {
        if let Some(v) = ed.views.get(anchor.view) {
            anchor.selection = v.sels.generation();
        }
    }
    if let Some(w) = ed.buffers.get_mut(buf).and_then(|b| b.ext.get_mut::<Writing>()) {
        w.anchors = anchors;
    }
    Ok((rows, sink, stop))
}

async fn rerun(core: &AsyncCx, buf: BufferId, recipe: &SessionRecipe) -> Result<(), CmdError> {
    let (sink, mut batches) = batch_reader::<CandidateBatch>(BatchLimits::ITEMS);
    let search = StopOnDrop(CancelToken::detached());
    let shown = input::shown(&recipe.input);
    let prefix = search_header(&recipe.picker, &shown, recipe.place(), None);
    let reading = format!("{prefix}   Searching…");
    let interrupted = format!("{prefix}   Stopped");
    let (progress, failure, lines) = core.update(|cx| {
        let generation = provider::current(cx.editor(), buf).ok_or(CmdError::Cancelled)?;
        let run = session::rerun(cx, recipe, sink, search.0.clone())?;
        if let Some(faces) = buffer::faces(cx.editor()) {
            buffer::rewrite_header(cx, buf, 0, &reading, Some(faces.dimmed));
        }
        let progress = provider::Reading::start(cx, buf, generation, "grep", move |cx| {
            if let Some(faces) = buffer::faces(cx.editor()) {
                buffer::rewrite_header(cx, buf, 0, &interrupted, Some(faces.dimmed));
            }
        })
        .stopped_by_interrupt(cx);
        Ok::<_, CmdError>((
            progress,
            run.failure,
            LineTargets::starting(cx.editor(), run.searched),
        ))
    })??;
    // Wait before clearing the buffer so a failed search leaves the old rows usable.
    let first = batches.recv().await;
    if first.is_none()
        && let Some(message) = failure.get()
    {
        core.update(|cx| {
            if let Some(faces) = buffer::faces(cx.editor()) {
                let header = format!("{prefix}   Search failed, previous results retained");
                buffer::rewrite_header(cx, buf, 0, &header, Some(faces.dimmed));
            }
            cx.editor().message(message.as_str());
        })?;
        progress.finish();
        return Ok(());
    }
    let (mut rows, output, stop) = core.update(|cx| {
        let ready = prepare_rerun(cx, buf, recipe.dir.clone(), format!("{reading}\n"))?;
        if let Some(buffer) = cx.editor().buffers.get_mut(buf) {
            buffer.ext.insert(lines);
        }
        Ok::<_, CmdError>(ready)
    })??;
    let mut next = first;
    while let Some(batch) = next {
        rows.candidates = batch.0;
        rows.next = 0;
        rows = stream_batch(core, rows, &output, &stop).await?;
        next = batches.recv().await;
    }
    core.update(|cx| rows.finish_header(cx, &prefix, failure.get().map(String::as_str)))?;
    progress.finish();
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    ensure_face(reg.editor(), MATCH_FACE);
    define_exporter(reg, ExportKey::Picker(Arc::from(PICKER)), Rc::new(GrepExporter))
}

#[cfg(test)]
mod tests {
    use ned_app::headless::{Harness, HarnessOpts};

    use super::*;

    fn located(text: &str, path: &str, line: u32) -> Candidate {
        let mut c = Candidate::new(text);
        c.target = Some(Target::Location {
            file: FileRef::Path(PathBuf::from(path)),
            at: LocPos::LineCol {
                line,
                col: 4,
                unit: ColumnUnit::Byte,
            },
            end: None,
        });
        c
    }

    fn row_text(c: &Candidate) -> Option<String> {
        Row::of(c, Path::new("/work/proj")).map(|row| {
            let mut out = String::new();
            let _ = row.write(&mut out);
            out
        })
    }

    fn matched(text: &str, col: u32, end: u32, unit: ColumnUnit) -> (String, Option<Range<u32>>) {
        let mut c = located(text, "src/a.rs", 3);
        c.target = Some(Target::Location {
            file: FileRef::Path(PathBuf::from("src/a.rs")),
            at: LocPos::LineCol { line: 3, col, unit },
            end: Some(LocPos::LineCol {
                line: 3,
                col: end,
                unit,
            }),
        });
        let row = Row::of(&c, Path::new("/work/proj")).expect("a row");
        let mut out = String::new();
        let span = row.write(&mut out);
        (out, span)
    }

    fn with_faces() -> Harness {
        let mut h = Harness::new(HarnessOpts::default()).unwrap();
        h.update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("test");
            buffer::install_faces(&mut Registrar::new(
                ed,
                unit,
                ned_core::registry::OwnerClass::User,
            ));
        });
        h
    }

    #[test]
    fn narrowing_before_decoration_keeps_the_original_match() {
        let mut h = with_faces();
        let dir = h.fixture().dir().to_owned();
        let mut hit = located("  éneedle", "file.rs", 1);
        let Some(Target::Location { end, .. }) = &mut hit.target else {
            panic!("location")
        };
        let byte = |col| LocPos::LineCol {
            line: 1,
            col,
            unit: ColumnUnit::Byte,
        };
        *end = Some(byte(10));
        h.update(|cx| {
            let (mut rows, _) =
                destination(cx, None, "hits", dir, "Matches\n".into(), vec![hit; 512]).unwrap();
            let b = rows.buffer;
            let mut batch = rows.chunk();
            buffer::apply(cx, batch.rows.as_mut().unwrap());
            let ed = cx.editor();
            ed.flush(b);
            let key = ed.buffers.get(b).unwrap().items.at("Matches\n".len()).unwrap();
            refine(cx, b, key).unwrap();
            apply_batch(cx, &mut batch);
            let ed = cx.editor();
            ed.flush(b);
            let buf = ed.buffers.get(b).unwrap();
            assert_eq!(buf.items.len(), 1);
            let Some(Target::Location { file, at, end }) = &buf.items.get(key).unwrap().target else {
                panic!("missing match");
            };
            assert_eq!(file, &FileRef::Path("file.rs".into()));
            assert_eq!((*at, *end), (byte(4), Some(byte(10))));
            let ns = ed.reg.namespaces.id(NAMESPACE).unwrap();
            assert!(
                buf.decor()
                    .query(0..buf.text().len(), &Default::default())
                    .any(|(range, id, _)| { id == ns && buf.text().slice(range).to_cow() == "needle" })
            );
        });
    }

    #[test]
    fn a_refresh_shows_the_old_rows_until_the_first_new_row() {
        let mut h = with_faces();
        let dir = h.fixture().dir().to_owned();
        let b = h.update(|cx| {
            let items = vec![Candidate::new("file.rs:1:alpha")];
            let b = fill(cx, "grep: alpha", dir.clone(), "Matches".into(), Some(items)).unwrap();
            ned_core::list::target::show(cx, b, ned_core::list::Visit::Other).unwrap();
            b
        });
        h.settle();
        let old_row = |h: &Harness| h.screen().contains("1  alpha");
        assert!(old_row(&h), "{}", h.screen());
        h.update(|cx| {
            let ed = cx.editor();
            let buf = ed.buffers.get(b).unwrap();
            let header = buf.text().line_range(0);
            assert_eq!(
                buf.text().slice(header.clone()).to_cow(),
                "Matches   1 match in 1 file"
            );
            let ns = ed.reg.namespaces.id(buffer::NAMESPACE).unwrap();
            assert!(
                !buf.decor()
                    .query(header, &Default::default())
                    .any(|(_, id, _)| id == ns),
                "the finished summary must use the normal header face"
            );
        });
        let (mut rows, sink, stop) =
            h.update(|cx| prepare_rerun(cx, b, dir.clone(), "Searching…\n".into()).unwrap());
        // Wait past the input's quiet time.
        h.advance(Duration::from_millis(100));
        assert!(old_row(&h), "{}", h.screen());
        rows.candidates = vec![Candidate::new("file.rs:2:beta")];
        h.run("test.rows", move |core| async move {
            stream_batch(&core, rows, &sink, &stop).await.unwrap();
        })
        .unwrap();
        h.settle();
        assert!(
            !h.update(|cx| cx.gate().holds_frame_for(b)),
            "the first row ends the hold"
        );
        let screen = h.screen();
        assert!(screen.contains("2  beta") && !old_row(&h), "{screen}");

        // Late rows from the first refresh must not release the second hold.
        let (mut stale, _stale_sink, _stale_stop) =
            h.update(|cx| prepare_rerun(cx, b, dir.clone(), "Searching…\n".into()).unwrap());
        stale.candidates = vec![Candidate::new("file.rs:3:gamma")];
        let mut late = stale.chunk();
        let (_rows, _sink, _stop) =
            h.update(|cx| prepare_rerun(cx, b, dir.clone(), "Searching…\n".into()).unwrap());
        h.update(|cx| apply_batch(cx, &mut late));
        assert!(
            h.update(|cx| cx.gate().holds_frame_for(b)),
            "the later refresh still holds the frame"
        );
    }

    #[test]
    fn windows_export_strips_the_picker_prefix_before_placing_the_match() {
        let path = r"\\?\C:\work tree\graphics\api\main.c";
        let group = shown_in(path, Style::Windows);
        let mut c = located(&format!("{group}:12:é  needle"), &group, 12).with_group(group.as_ref());
        let Some(Target::Location { end, .. }) = &mut c.target else {
            panic!("location")
        };
        *end = Some(LocPos::LineCol {
            line: 12,
            col: 10,
            unit: ColumnUnit::Byte,
        });
        let row = Row::of(&c, Path::new("C:/work tree")).expect("row");
        assert_eq!(row.file, "graphics/api/main.c");
        assert_eq!(row.text, "é  needle");
        let mut out = String::new();
        let span = row.write(&mut out).expect("highlight");
        assert_eq!(&out[span.start as usize..span.end as usize], "needle");
    }

    #[test]
    fn text_only_windows_rows_keep_the_drive_and_only_normalize_the_file() {
        for (input, name) in [
            (r"C:src\a b.c", "C:src/a b.c"),
            (r"\\server\share\a b.c", "//server/share/a b.c"),
            (r"\\?\UNC\server\share\a b.c", "//server/share/a b.c"),
        ] {
            for separator in [':', '\0'] {
                let record = format!(r"{input}{separator}12:keep \path");
                let row = parse(&record, Style::Windows).expect("row");
                assert_eq!(row.file, name);
                assert_eq!(row.text, r"keep \path");
            }
        }
        let mut hits = Hits::default();
        for text in ["C:/one.c:1:x", "C:/two.c:1:x", "C:/two.c:2:y", "bad"] {
            if let Some(row) = Row::of(&Candidate::new(text), Path::new("")) {
                hits.record(&row);
            }
        }
        assert_eq!(hits.count(), Count::new(3, Noun::MATCH).within(2, Noun::FILE));
    }

    #[test]
    fn a_drive_outside_the_search_directory_round_trips_without_a_null_separator() {
        let text = row_text(&located("x:y", "D:/src/main.c", 12)).expect("export");
        assert_eq!(text, "D:/src/main.c:12:x:y\n");
        let row = parse(text.trim_end(), Style::Windows).expect("read back");
        assert_eq!(
            (row.file.as_ref(), row.line, row.text),
            ("D:/src/main.c", 12, "x:y")
        );
    }

    #[test]
    fn names_the_rules_would_misread_take_the_null_separator() {
        assert_eq!(row_text(&located("x", "a", 1)).as_deref(), Some("a\x001:x\n"));
        assert_eq!(
            row_text(&located("x", "a:b.rs", 2)).as_deref(),
            Some("a:b.rs\x002:x\n")
        );
        assert_eq!(
            row_text(&located("a:2:b.rs:2:x", "a:2:b.rs", 2)).as_deref(),
            Some("a:2:b.rs\x002:x\n")
        );
        assert_eq!(
            row_text(&located("one\ntwo\0three\r", "ab.rs", 3)).as_deref(),
            Some("ab.rs:3:one two three\n")
        );
        assert_eq!(
            row_text(&Candidate::new("plain text")),
            None,
            "no file and line: no row"
        );
    }

    #[test]
    fn a_targets_columns_mark_the_match_in_the_row() {
        let (row, at) = matched("let alpha = 1;", 4, 9, ColumnUnit::Byte);
        assert_eq!(row, "src/a.rs:3:let alpha = 1;\n");
        let at = at.expect("a match");
        assert_eq!(&row[at.start as usize..at.end as usize], "alpha");
        let (row, at) = matched("é = alpha", 4, 9, ColumnUnit::Char);
        let at = at.expect("a match in characters");
        assert_eq!(&row[at.start as usize..at.end as usize], "alpha");
        let (row, at) = matched("\tx = alpha", 12, 17, ColumnUnit::Display { tab: 8 });
        let at = at.expect("a match in display cells");
        assert_eq!(&row[at.start as usize..at.end as usize], "alpha");
        assert_eq!(
            matched("short", 3, 99, ColumnUnit::Byte).1,
            Some(14..16),
            "clamped to the text"
        );
        assert_eq!(
            matched("same", 2, 2, ColumnUnit::Byte).1,
            None,
            "an empty match paints nothing"
        );
        let no_end = located("let alpha", "a.rs", 1);
        let row = Row::of(&no_end, Path::new("/")).expect("a row");
        assert_eq!(
            row.write(&mut String::new()),
            None,
            "a column without an end paints nothing"
        );
        assert_eq!(
            row.column,
            Some(Column {
                col: 4,
                end: None,
                unit: ColumnUnit::Byte
            })
        );
    }
}
