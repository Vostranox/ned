// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Stream large renders viewport first. Each chunk applies to the text left by earlier chunks.
//! Remove the section state before the first change so commands cannot use a partial listing.
//! A stale step invalidates all later steps and forces a full render if the state was removed.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ned_base::{
    BatchLimits, BufferId, CancelToken, Generation, Merge, Payload, Pos, Prio, Version, defer_drop,
};
use ned_text::{ChangeSet, Edit, PreparedChange, SpanProps, Text};
use parking_lot::Mutex;
use tokio::sync::oneshot;

use super::apply::{
    BeforeApply, Plan, RenderReport, SectionState, plan_selections, restore_selections, write,
};
use super::doc::{IdentityTable, SectionDoc};
use super::installer::{Budget, Install, STEP_WORK};
use super::keyed::SectionPatch;
use super::visibility::{self, VisibilitySnapshot};
use crate::command::def::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::edit::commit;
use crate::edit::open_tx::EditError;
use crate::editor::Editor;
use crate::list::index::Item;
use crate::list::{editable, provider};
use crate::runtime::batch_apply::{BatchApply, Progress};

/// Target number of bytes a chunk inserts. A piece can extend to the end of the line.
pub const CHUNK_BYTES: usize = 64 * 1024;

/// Target number of runs a chunk paints, allowing for line ends. A run costs a span-tree update.
pub const CHUNK_RUNS: usize = 128;

/// Target number of bytes a chunk removes, allowing for line ends. Removing a line costs about what
/// painting a run does, for the runs and marks over it.
pub const CHUNK_REMOVED: usize = 16 * 1024;

/// The edits a chunk applies at most: each one walks the buffer's trees of spans, decorations and items.
pub const CHUNK_EDITS: usize = 64;

pub const BATCH_WORK: usize = 8;

impl SectionPatch {
    pub fn streams(&self) -> bool {
        let edits = self.change.changes.edits();
        let removed: usize = edits.iter().map(|e| e.at.len()).sum();
        self.inserted_bytes() > CHUNK_BYTES
            || removed > CHUNK_REMOVED
            || edits.len() > CHUNK_EDITS
            || self.runs.len() > CHUNK_RUNS
            || self.plan.work() > STEP_WORK
    }
}

/// Limit pending work so new pushes keep waking the core even after it exhausts its self-wakes.
const LIMITS: BatchLimits = BatchLimits {
    in_flight: 2,
    max_weight: BATCH_WORK,
};

#[derive(Clone)]
pub struct Chunk {
    change: PreparedChange,
    /// The stretch of the finished document this chunk puts in place, including kept text between edits.
    source: Range<Pos>,
    heading: Option<Range<Pos>>,
    /// The runs of the text it inserts, in the coordinates of the text it leaves.
    runs: Vec<(Range<Pos>, SpanProps)>,
    /// Plan index, selection index and split edit start in post-chunk coordinates.
    held: Vec<(usize, usize, Pos)>,
}

/// An optional buffer extension for providers whose decorations depend on section identity. Commands
/// cannot use the section table during a stream, but the provider can paint each piece as it arrives.
#[derive(Clone, Copy)]
pub struct SectionPainter(pub fn(&mut Cx<'_>, BufferId, Paint<'_>));

pub enum Paint<'a> {
    /// Before removing the old table, pass the new one in final document coordinates.
    Begin {
        table: &'a IdentityTable,
        items: &'a [(Range<Pos>, Item)],
        data: Option<&'a Payload>,
    },
    Chunk {
        /// The range in the buffer before this step.
        old: Range<Pos>,
        /// The range of the final document that now starts at `old.start`.
        source: Range<Pos>,
        /// A heading retained immediately before `old.start`, in final coordinates. Its decorations
        /// can depend on the new body even when the heading text has not changed.
        heading: Option<Range<Pos>>,
    },
    /// The section table and selections are in place, even for a single-step render.
    Installed,
}

pub(super) fn paint(cx: &mut Cx<'_>, buf: BufferId, stage: Paint<'_>) {
    if let Some(&SectionPainter(paint)) = cx.editor().buffers.get(buf).and_then(|b| b.ext.get()) {
        paint(cx, buf, stage);
    }
}

impl Chunk {
    pub fn change(&self) -> &PreparedChange {
        &self.change
    }
}

struct Finish {
    version: Version,
    install: Install,
    inserted: usize,
    kept: usize,
}

#[derive(Default)]
struct StreamState {
    dead: AtomicBool,
    cancel: Option<CancelToken>,
    begun: AtomicBool,
    plans: Mutex<Vec<Plan>>,
    prev: Mutex<Option<Arc<IdentityTable>>>,
    /// Receives the report or a refusal. A stale stream drops the sender so the render can retry.
    done: Mutex<Option<oneshot::Sender<Result<RenderReport, EditError>>>>,
    finish: Mutex<Option<Finish>>,
    cleared: AtomicBool,
    before: Mutex<Option<BeforeApply>>,
    over: AtomicBool,
}

impl StreamState {
    fn kill(&self) {
        self.dead.store(true, Ordering::Release);
        self.over.store(true, Ordering::Release);
        drop(self.done.lock().take());
    }

    fn drop_finish(&self) {
        defer_drop(self.finish.lock().take());
    }

    /// Whether a cancelled stream stops. Once the install holds the buffer's section state, only its
    /// finish can put the selections and window starts back, so a begun stream runs to its end.
    fn stopped(&self) -> bool {
        self.cancel.as_ref().is_some_and(CancelToken::is_cancelled) && !self.begun.load(Ordering::Acquire)
    }

    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    fn begin(&self, cx: &mut Cx<'_>, buf: BufferId, install: &Install) {
        self.begun.store(true, Ordering::Release);
        if let Some(before) = self.before.lock().take() {
            before(cx.editor());
        }
        if let Some(source) = install.paint_source() {
            paint(cx, buf, source);
        }
    }
}

/// [`split`] gives the last batch all remaining install steps. Live streams request them in batches.
#[derive(Clone)]
pub struct SectionBatch {
    buf: BufferId,
    generation: Option<Generation>,
    stream: Arc<StreamState>,
    chunks: VecDeque<Chunk>,
    last: bool,
    steps: usize,
}

impl SectionBatch {
    pub fn chunks(&self) -> impl Iterator<Item = &Chunk> {
        self.chunks.iter()
    }

    pub fn finishes(&self) -> bool {
        self.last
    }

    fn has_work(&self) -> bool {
        !self.chunks.is_empty() || self.last || self.steps > 0
    }

    fn clear(&mut self) {
        self.chunks.clear();
        self.last = false;
        self.steps = 0;
    }
}

impl Merge for SectionBatch {
    fn merge(&mut self, later: Self) {
        self.chunks.extend(later.chunks);
        self.last |= later.last;
        self.steps += later.steps;
    }

    fn weight(&self) -> usize {
        self.chunks.len() + usize::from(self.last) + self.steps
    }
}

#[derive(Clone, Debug)]
enum Unit {
    Edits(Range<usize>),
    Piece { edit: usize, bytes: Range<Pos> },
    Cut { edit: usize, bytes: Range<Pos> },
}

#[derive(Clone, Copy, Debug, Default)]
struct Load {
    inserted: usize,
    painted: usize,
    removed: usize,
    edits: usize,
}

impl Load {
    fn plus(self, other: Load) -> Load {
        Load {
            inserted: self.inserted + other.inserted,
            painted: self.painted + other.painted,
            removed: self.removed + other.removed,
            edits: self.edits + other.edits,
        }
    }

    fn over(self) -> bool {
        self.inserted > CHUNK_BYTES
            || self.painted > CHUNK_RUNS
            || self.removed > CHUNK_REMOVED
            || self.edits > CHUNK_EDITS
    }
}

struct Applied {
    contrib: Vec<isize>,
    /// Which pieces of each long insertion are in, by their place in the inserted text.
    pieces: Vec<Vec<Range<Pos>>>,
    /// Which pieces of each long removal are out, by their place in the replaced text.
    cuts: Vec<Vec<Range<Pos>>>,
}

impl Applied {
    fn before(&self, edit: usize) -> isize {
        self.contrib[..edit].iter().sum()
    }

    fn inserted(&self, edit: usize, at: Option<Pos>) -> usize {
        self.pieces[edit]
            .iter()
            .filter(|p| at.is_none_or(|at| p.start < at))
            .map(Range::len)
            .sum()
    }

    fn removed(&self, edit: usize, at: Option<Pos>) -> usize {
        self.cuts[edit]
            .iter()
            .filter(|c| at.is_none_or(|at| c.start < at))
            .map(Range::len)
            .sum()
    }
}

/// `viewport` uses final document coordinates. Even a patch without edits needs an install batch.
pub fn split(buf: BufferId, patch: SectionPatch, viewport: Range<Pos>) -> Vec<SectionBatch> {
    split_sharing(buf, patch, viewport, Arc::default(), false)
}

/// Hold heads in replaced text at their edit's start until the install restores them by section.
pub fn split_restoring(
    ed: &Editor,
    buf: BufferId,
    patch: SectionPatch,
    viewport: Range<Pos>,
) -> Vec<SectionBatch> {
    let prev = ed.buffers.get(buf).map(SectionState::last_table);
    let plans = prev
        .as_ref()
        .map(|prev| plan_selections(ed, buf, prev, &patch.kept))
        .unwrap_or_default();
    let state = StreamState {
        plans: Mutex::new(plans),
        prev: Mutex::new(prev),
        ..StreamState::default()
    };
    split_sharing(buf, patch, viewport, Arc::new(state), false)
}

fn split_sharing(
    buf: BufferId,
    patch: SectionPatch,
    viewport: Range<Pos>,
    stream: Arc<StreamState>,
    live: bool,
) -> Vec<SectionBatch> {
    let inserted = patch.inserted_bytes();
    let kept = patch.kept_bytes();
    let generation = patch.generation;
    let (at, change, runs, doc) = patch.into_parts();
    let changes = &change.changes;
    let edits = changes.edits();
    let mut text = base_text(&change);
    let units = units(edits, &runs, |i| changes.post_range(i), &text);
    let post = |u: &Unit| match u {
        Unit::Edits(r) => changes.post_range(r.start).start..changes.post_range(r.end - 1).end,
        Unit::Piece { edit, bytes } => {
            let start = changes.post_range(*edit).start;
            start + bytes.start..start + bytes.end
        }
        Unit::Cut { edit, .. } => {
            let start = changes.post_range(*edit).start;
            start..start
        }
    };
    let first = units
        .iter()
        .position(|u| post(u).end > viewport.start)
        .unwrap_or_else(|| units.len().saturating_sub(1));
    let mut applied = Applied {
        contrib: vec![0; edits.len()],
        pieces: vec![Vec::new(); edits.len()],
        cuts: vec![Vec::new(); edits.len()],
    };
    let heads: Vec<(usize, usize, usize)> = stream
        .plans
        .lock()
        .iter()
        .enumerate()
        .flat_map(|(plan, p)| p.replaced_heads().map(move |(index, from)| (plan, index, from)))
        .filter_map(|(plan, index, from)| Some((edit_at(edits, from)?, plan, index)))
        .collect();
    let mut begun = vec![false; edits.len()];
    let mut version = at;
    let mut batches = Vec::with_capacity(units.len() + 1);
    let batch = |chunks: VecDeque<Chunk>| SectionBatch {
        buf,
        generation,
        stream: Arc::clone(&stream),
        chunks,
        last: false,
        steps: 0,
    };
    for unit in units[first..].iter().chain(&units[..first]) {
        if stream.stopped() {
            stream.kill();
            return Vec::new();
        }
        // A keyed edit follows kept text. The first piece at the viewport can be in the middle
        // of the insertion, so look up the heading at the start of the whole edit.
        let heading = match unit {
            Unit::Edits(range) => Some(range.start),
            Unit::Piece { edit, .. } if applied.pieces[*edit].is_empty() => Some(*edit),
            _ => None,
        }
        .and_then(|i| {
            let at = changes.post_range(i).start;
            let node = doc.table.get(doc.table.innermost(at.checked_sub(1)?)?)?;
            (node.heading.end == at).then(|| node.heading.clone())
        });
        let held = match *unit {
            Unit::Piece { edit, .. } | Unit::Cut { edit, .. } if !begun[edit] => {
                begun[edit] = true;
                let start = edits[edit].at.start.saturating_add_signed(applied.before(edit));
                heads
                    .iter()
                    .filter(|h| h.0 == edit)
                    .map(|&(_, plan, index)| (plan, index, start))
                    .collect()
            }
            _ => Vec::new(),
        };
        let (cs, shifts) = unit_change(edits, unit, &mut applied, text.len());
        let prepared = PreparedChange::from_edits(&text, version, cs);
        text = prepared.result.clone();
        version = version.next();
        let runs = moved_runs(&runs, &shifts);
        batches.push(batch(VecDeque::from([Chunk {
            change: prepared,
            source: post(unit),
            heading,
            runs,
            held,
        }])));
    }
    *stream.finish.lock() = Some(Finish {
        version,
        install: Install::new(buf, at, doc),
        inserted,
        kept,
    });
    if live {
        return batches;
    }
    match batches.last_mut() {
        Some(last) => last.last = true,
        None => {
            let mut only = batch(VecDeque::new());
            only.last = true;
            batches.push(only);
        }
    }
    batches
}

fn base_text(change: &PreparedChange) -> Text {
    let mut text = change.result.clone();
    change.inverse.apply(&mut text);
    text
}

/// Insert the first piece before the cuts so heads held at the edit start see new text
/// instead of old lines exposed by each removal.
fn units(
    edits: &[Edit],
    runs: &[(Range<Pos>, SpanProps)],
    post: impl Fn(usize) -> Range<Pos>,
    old: &Text,
) -> Vec<Unit> {
    let mut units = Vec::new();
    let (mut start, mut load) = (0, Load::default());
    for (i, e) in edits.iter().enumerate() {
        let span = post(i);
        let painted = runs_in(runs, &span);
        let long = e.text.len() > CHUNK_BYTES || painted > CHUNK_RUNS;
        if long || cuts_removal(e) {
            if start < i {
                units.push(Unit::Edits(start..i));
            }
            let mut pieces = Vec::new();
            let mut from = 0;
            while from < e.text.len() {
                let to = if long {
                    cut(&e.text, from, piece_limit(runs, &span, from))
                } else {
                    e.text.len()
                };
                pieces.push(Unit::Piece {
                    edit: i,
                    bytes: from..to,
                });
                from = to;
            }
            let mut pieces = pieces.into_iter();
            units.extend(pieces.next());
            let mut from = 0;
            while cuts_removal(e) && from < e.at.len() {
                let to = cut_removed(old, &e.at, from);
                units.push(Unit::Cut {
                    edit: i,
                    bytes: from..to,
                });
                from = to;
            }
            units.extend(pieces);
            (start, load) = (i + 1, Load::default());
            continue;
        }
        let own = Load {
            inserted: e.text.len(),
            painted,
            removed: e.at.len(),
            edits: 1,
        };
        if i > start && load.plus(own).over() {
            units.push(Unit::Edits(start..i));
            (start, load) = (i, Load::default());
        }
        load = load.plus(own);
    }
    if start < edits.len() {
        units.push(Unit::Edits(start..edits.len()));
    }
    units
}

/// The edit of `edits` whose replaced range holds `p`, its ends included. A change maps such a position
/// to the edit's start with `Assoc::Before`.
fn edit_at(edits: &[Edit], p: Pos) -> Option<usize> {
    let i = edits.partition_point(|e| e.at.end < p);
    edits.get(i).filter(|e| e.at.start <= p).map(|_| i)
}

fn cuts_removal(e: &Edit) -> bool {
    e.at.len() > CHUNK_REMOVED
}

fn cut_removed(old: &Text, at: &Range<Pos>, from: Pos) -> Pos {
    let limit = from + CHUNK_REMOVED;
    if limit >= at.len() {
        return at.len();
    }
    let next_line = old.line_range(old.line_of(at.start + limit - 1) + 1).start;
    next_line.saturating_sub(at.start).clamp(limit, at.len())
}

fn runs_in(runs: &[(Range<Pos>, SpanProps)], span: &Range<Pos>) -> usize {
    let first = runs.partition_point(|(r, _)| r.end <= span.start);
    let end = runs.partition_point(|(r, _)| r.start < span.end);
    end.saturating_sub(first)
}

fn piece_limit(runs: &[(Range<Pos>, SpanProps)], span: &Range<Pos>, from: Pos) -> Pos {
    let at = span.start + from;
    let first = runs.partition_point(|(r, _)| r.end <= at);
    let painted = runs
        .get(first + CHUNK_RUNS)
        .map(|(r, _)| r.start)
        .filter(|&start| start > at && start < span.end)
        .map_or(Pos::MAX, |start| start - span.start);
    (from + CHUNK_BYTES).min(painted)
}

/// Shifts map final document ranges to their positions immediately after this unit.
fn unit_change(
    edits: &[Edit],
    unit: &Unit,
    applied: &mut Applied,
    len: usize,
) -> (ChangeSet, Vec<(Range<Pos>, isize)>) {
    let mut cs = ChangeSet::builder(len);
    let mut shifts = Vec::new();
    match unit {
        Unit::Edits(range) => {
            let mut own = 0;
            let mut post = 0;
            let mut before_all = 0;
            for (n, i) in range.clone().enumerate() {
                let e = &edits[i];
                if n == 0 {
                    before_all = applied.before(i);
                    post = edits[..i].iter().map(delta).sum::<isize>();
                }
                let start = e.at.start.saturating_add_signed(before_all);
                cs.replace(start..e.at.end.saturating_add_signed(before_all), &e.text);
                let new_start = e.at.start.saturating_add_signed(post);
                let landed = e.at.start.saturating_add_signed(before_all + own);
                shifts.push((
                    new_start..new_start + e.text.len(),
                    landed.cast_signed() - new_start.cast_signed(),
                ));
                own += delta(e);
                post += delta(e);
            }
            for i in range.clone() {
                applied.contrib[i] = delta(&edits[i]);
            }
        }
        Unit::Piece { edit, bytes } => {
            // Inserted pieces stay in document order ahead of any old text still awaiting cuts.
            let e = &edits[*edit];
            let start = e.at.start.saturating_add_signed(applied.before(*edit));
            let at = start + applied.inserted(*edit, Some(bytes.start));
            let piece = &e.text[bytes.clone()];
            if cuts_removal(e) || !applied.pieces[*edit].is_empty() {
                cs.insert(at, piece);
            } else {
                cs.replace(at..at + e.at.len(), piece);
            }
            let new_start =
                e.at.start
                    .saturating_add_signed(edits[..*edit].iter().map(delta).sum::<isize>())
                    + bytes.start;
            shifts.push((
                new_start..new_start + piece.len(),
                at.cast_signed() - new_start.cast_signed(),
            ));
            applied.pieces[*edit].push(bytes.clone());
            applied.contrib[*edit] = contribution(e, applied, *edit);
        }
        Unit::Cut { edit, bytes } => {
            let e = &edits[*edit];
            let start = e.at.start.saturating_add_signed(applied.before(*edit));
            let at = start + applied.inserted(*edit, None) + bytes.start
                - applied.removed(*edit, Some(bytes.start));
            cs.delete(at..at + bytes.len());
            applied.cuts[*edit].push(bytes.clone());
            applied.contrib[*edit] = contribution(e, applied, *edit);
        }
    }
    (cs.build(), shifts)
}

/// Without separate cuts, the first piece applied removes all the old text.
fn contribution(e: &Edit, applied: &Applied, edit: usize) -> isize {
    let removed = if cuts_removal(e) {
        applied.removed(edit, None)
    } else if applied.pieces[edit].is_empty() {
        0
    } else {
        e.at.len()
    };
    applied.inserted(edit, None).cast_signed() - removed.cast_signed()
}

fn delta(e: &Edit) -> isize {
    e.text.len().cast_signed() - e.at.len().cast_signed()
}

/// Search for a newline by byte because the limit may fall inside a character.
fn cut(text: &str, from: Pos, limit: Pos) -> Pos {
    let limit = limit.max(from + 1).min(text.len());
    if limit == text.len() {
        return limit;
    }
    text.as_bytes()[limit - 1..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(text.len(), |i| limit + i)
}

fn moved_runs(
    runs: &[(Range<Pos>, SpanProps)],
    shifts: &[(Range<Pos>, isize)],
) -> Vec<(Range<Pos>, SpanProps)> {
    let mut out = Vec::new();
    for (range, shift) in shifts {
        let from = runs.partition_point(|(r, _)| r.end <= range.start);
        for (r, props) in runs[from..].iter().take_while(|(r, _)| r.start < range.end) {
            let (s, e) = (r.start.max(range.start), r.end.min(range.end));
            if s < e {
                out.push((
                    s.saturating_add_signed(*shift)..e.saturating_add_signed(*shift),
                    props.clone(),
                ));
            }
        }
    }
    out
}

fn current(cx: &mut Cx<'_>, buf: BufferId, generation: Option<Generation>, version: Version) -> bool {
    let ed = cx.editor();
    ed.flush(buf);
    ed.buffers
        .get(buf)
        .is_some_and(|b| b.open_tx().is_none() && b.version() == version)
        && generation.is_none_or(|g| provider::is_current(ed, buf, g))
        && !editable::is_editing(ed, buf)
}

fn clear_step(
    cx: &mut Cx<'_>,
    buf: BufferId,
    generation: Option<Generation>,
    stream: &StreamState,
    base: Version,
) -> Result<(), EditError> {
    if !current(cx, buf, generation, base) {
        return Err(EditError::Stale);
    }
    let mut shared = stream.finish.lock();
    let cleared = shared.as_mut().is_none_or(|f| {
        stream.begin(cx, buf, &f.install);
        f.install.step(cx.editor(), Budget::Step);
        f.install.cleared()
    });
    if cleared {
        stream.cleared.store(true, Ordering::Release);
    }
    Ok(())
}

fn apply_chunk(
    cx: &mut Cx<'_>,
    buf: BufferId,
    generation: Option<Generation>,
    chunk: Chunk,
    stream: &StreamState,
) -> Result<(), EditError> {
    if !current(cx, buf, generation, chunk.change.base) {
        return Err(EditError::Stale);
    }
    let edits = chunk.change.changes.edits();
    let old = edits.first().zip(edits.last()).map(|(a, b)| a.at.start..b.at.end);
    {
        let mut plans = stream.plans.lock();
        for plan in &mut *plans {
            plan.map(cx.editor(), buf, &chunk.change.changes);
        }
        write(cx, buf, chunk.change, chunk.runs)?;
        commit::commit_buffer(cx, buf);
        for (i, plan) in plans.iter_mut().enumerate() {
            let held = chunk.held.iter().filter(|h| h.0 == i);
            plan.hold(cx.editor(), buf, held.map(|&(_, index, at)| (index, at)));
        }
    }
    if let Some(old) = old {
        paint(
            cx,
            buf,
            Paint::Chunk {
                old,
                source: chunk.source,
                heading: chunk.heading,
            },
        );
    }
    Ok(())
}

fn finish_step(cx: &mut Cx<'_>, buf: BufferId, generation: Option<Generation>, stream: &StreamState) -> bool {
    let mut shared = stream.finish.lock();
    let Some(f) = shared.as_mut() else {
        return true;
    };
    if !current(cx, buf, generation, f.version) {
        stream.kill();
        return true;
    }
    f.install.written(f.version);
    stream.begin(cx, buf, &f.install);
    let ed = cx.editor();
    if !f.install.step(ed, Budget::Step) {
        return false;
    }
    let report = RenderReport {
        version: f.version,
        inserted: f.inserted,
        kept: f.kept,
        items: f.install.items(),
    };
    let mut plans = std::mem::take(&mut *stream.plans.lock());
    for plan in &mut plans {
        plan.check(ed, buf);
    }
    if let Some(prev) = stream.prev.lock().take() {
        restore_selections(ed, buf, plans, &prev, f.install.table());
        defer_drop(prev);
    }
    paint(cx, buf, Paint::Installed);
    if let Some(done) = stream.done.lock().take() {
        let _ = done.send(Ok(report));
    }
    defer_drop(shared.take());
    stream.over.store(true, Ordering::Release);
    true
}

pub fn apply_batch(cx: &mut Cx<'_>, batch: &mut SectionBatch) -> Progress {
    let stream = Arc::clone(&batch.stream);
    if stream.stopped() {
        stream.kill();
    }
    if !stream.is_dead() {
        if let Some(base) = batch.chunks.front().map(|c| c.change.base) {
            let applied = if stream.cleared.load(Ordering::Acquire) {
                let chunk = batch.chunks.pop_front();
                chunk.map_or(Ok(()), |chunk| {
                    apply_chunk(cx, batch.buf, batch.generation, chunk, &stream)
                })
            } else {
                clear_step(cx, batch.buf, batch.generation, &stream, base)
            };
            if let Err(err) = applied {
                if err != EditError::Stale
                    && let Some(done) = stream.done.lock().take()
                {
                    let _ = done.send(Err(err));
                }
                stream.kill();
                tracing::debug!(target: "ned_core", "a streamed render stopped");
            }
        } else if batch.last || batch.steps > 0 {
            batch.steps = batch.steps.saturating_sub(1);
            if finish_step(cx, batch.buf, batch.generation, &stream) {
                batch.last = false;
            }
        }
    }
    if stream.is_dead() {
        batch.clear();
        stream.drop_finish();
        return Progress::Done;
    }
    if batch.has_work() {
        Progress::More
    } else {
        Progress::Done
    }
}

async fn send(
    core: &AsyncCx,
    buf: BufferId,
    mut state: StreamState,
    cancel: CancelToken,
    make: impl FnOnce() -> Option<SectionPatch> + Send + 'static,
    viewport: Range<Pos>,
) -> Result<(), CmdError> {
    state.cancel = Some(cancel.clone());
    let state = Arc::new(state);
    let (sink, consumer) = BatchApply::new(&core.services().core, "section.stream", LIMITS, apply_batch);
    core.update(|cx| cx.attach_stream(consumer))?;
    core.services()
        .cpu
        .run(Prio::Interactive, cancel, move |token| {
            if !token.is_cancelled()
                && let Some(patch) = make()
                && !token.is_cancelled()
            {
                let generation = patch.generation;
                for batch in split_sharing(buf, patch, viewport, Arc::clone(&state), true) {
                    if state.stopped() || state.is_dead() || sink.push_blocking(batch).is_err() {
                        break;
                    }
                }
                // Each push requests one step. Creating a new pending batch wakes the core.
                while !state.stopped() && !state.over.load(Ordering::Acquire) {
                    let step = SectionBatch {
                        buf,
                        generation,
                        stream: Arc::clone(&state),
                        chunks: VecDeque::new(),
                        last: false,
                        steps: 1,
                    };
                    if sink.push_blocking(step).is_err() {
                        break;
                    }
                }
            }
            sink.close();
        })
        .await
        .map_err(|_| CmdError::Cancelled)
}

/// A stale stream drops its report and returns `None` so the caller can retry.
pub(crate) async fn apply_streamed(
    core: &AsyncCx,
    buf: BufferId,
    patch: SectionPatch,
    viewport: Range<Pos>,
    before: Option<BeforeApply>,
    cancel: CancelToken,
) -> Result<Option<RenderReport>, CmdError> {
    let (done, report) = oneshot::channel();
    let state = core.read(|r| {
        let ed = r.editor();
        let buffer = ed.buffers.get(buf)?;
        let prev = SectionState::last_table(buffer);
        Some(StreamState {
            plans: Mutex::new(plan_selections(ed, buf, &prev, &patch.kept)),
            prev: Mutex::new(Some(prev)),
            done: Mutex::new(Some(done)),
            before: Mutex::new(before),
            ..StreamState::default()
        })
    })?;
    let state = state.ok_or_else(|| CmdError::user("The buffer was killed"))?;
    send(core, buf, state, cancel.clone(), move || Some(patch), viewport).await?;
    let report = report.await.ok();
    if cancel.is_cancelled() {
        return Err(CmdError::Cancelled);
    }
    report.transpose().map_err(crate::edit::prepared::refused)
}

/// `viewport` uses final document coordinates. The core may still be draining batches on return.
pub async fn stream<F>(core: &AsyncCx, buf: BufferId, viewport: Range<Pos>, build: F) -> Result<(), CmdError>
where
    F: FnOnce(Arc<VisibilitySnapshot>) -> SectionDoc + Send + 'static,
{
    let snapshot = core.read(|r| {
        let ed = r.editor();
        let buffer = ed.buffers.get(buf)?;
        let last = SectionState::last_table(buffer);
        let plans = plan_selections(ed, buf, &last, &[]);
        Some((
            SectionState::table_for(buffer),
            last,
            plans,
            buffer.text().clone(),
            buffer.version(),
            visibility::snapshot(ed, buf),
            provider::current(ed, buf),
            editable::is_editing(ed, buf),
        ))
    })?;
    let Some((prev, last, plans, base, at, vis, generation, editing)) = snapshot else {
        return Err(CmdError::user("The buffer was killed"));
    };
    if editing {
        return Err(CmdError::user(
            "The list is being edited; commit or abort the edits first",
        ));
    }
    let state = StreamState {
        plans: Mutex::new(plans),
        prev: Mutex::new(Some(last)),
        ..StreamState::default()
    };
    let cancel = core
        .read(|r| generation.and_then(|g| provider::token(r.editor(), buf, g)))?
        .or_else(|| core.invocation().map(|inv| inv.cancel))
        .unwrap_or_else(CancelToken::detached);
    let make = move || {
        let patch = SectionDoc::diff(&prev, build(vis), &base, at);
        Some(match generation {
            Some(g) => patch.with_generation(g),
            None => patch,
        })
    };
    send(core, buf, state, cancel, make, viewport).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_sections(lines: usize, tag: &str) -> SectionDoc {
        SectionDoc::build(|w| {
            for name in ["one", "two"] {
                w.section("group", name, |w| {
                    w.heading(name, None);
                    w.insert(&numbered(lines, tag), None);
                });
            }
        })
    }

    #[test]
    fn a_render_quit_after_its_first_chunk_still_puts_cursors_and_scrolling_back() {
        use ned_text::Selection;
        const LINES: usize = 15_000;
        let t = crate::server::tests::TestCore::new();
        let buf = t.update(|cx| {
            let buf = cx
                .editor()
                .create_buffer(crate::buffer::BufferSpec::scratch("listing"));
            super::super::apply::render_inline(cx, buf, two_sections(LINES, "old")).expect("first render");
            buf
        });
        let view = t.update(|cx| {
            let ed = cx.editor();
            let frame = ed.focused_frame().expect("frame");
            let view = ed.show_buffer(ed.focused_view(frame).expect("window"), buf);
            let text = ed.buffers.get(buf).expect("listing").text().clone();
            let v = ed.views.get_mut(view).expect("window");
            v.sels.set(0, Selection::at(text.line_range(3).start + 2));
            v.sels.add(Selection::at(text.line_range(15_010).start + 4));
            v.layout.set_top(ned_layout::Top::at(15_005));
            view
        });
        let spots = || {
            t.read(|ed| {
                let v = ed.views.get(view).expect("window");
                let text = ed.buffers.get(buf).expect("listing").text();
                let heads: Vec<(u32, Pos)> = v
                    .sels
                    .as_slice()
                    .iter()
                    .map(|s| {
                        let line = text.line_of(s.head);
                        (line, s.head - text.line_range(line).start)
                    })
                    .collect();
                (heads, v.layout.top().block)
            })
        };
        let before = spots();
        assert_eq!(before.0.len(), 2);
        let cancel = CancelToken::detached();
        let mut batches = t.read(|ed| {
            let b = ed.buffers.get(buf).expect("listing");
            let prev = SectionState::last_table(b);
            let patch = SectionDoc::diff(
                &SectionState::table_for(b),
                two_sections(LINES, "new"),
                b.text(),
                b.version(),
            );
            let state = StreamState {
                cancel: Some(cancel.clone()),
                plans: Mutex::new(plan_selections(ed, buf, &prev, &patch.kept)),
                prev: Mutex::new(Some(prev)),
                ..StreamState::default()
            };
            split_sharing(buf, patch, 0..1, Arc::new(state), false)
        });
        assert!(batches.len() > 1);
        while matches!(t.update(|cx| apply_batch(cx, &mut batches[0])), Progress::More) {}
        cancel.cancel();
        for batch in &mut batches[1..] {
            while matches!(t.update(|cx| apply_batch(cx, batch)), Progress::More) {}
        }
        let new = numbered(LINES, "new");
        let text = t.read(|ed| {
            let text = ed.buffers.get(buf).expect("listing").text();
            text.slice(0..text.len()).to_string()
        });
        assert!(text == format!("one\n{new}two\n{new}"), "the render finished");
        assert_eq!(spots(), before);
    }

    #[test]
    fn long_text_is_cut_at_a_line_end_never_inside_a_character() {
        let line = "é".repeat(40);
        let text: String = (0..4000).map(|_| format!("{line}\n")).collect();
        let mut from = 0;
        while from < text.len() {
            let to = cut(&text, from, from + CHUNK_BYTES);
            assert!(text.is_char_boundary(to), "a cut at {to} is a character boundary");
            assert!(
                to == text.len() || text.as_bytes()[to - 1] == b'\n',
                "cuts end lines"
            );
            from = to;
        }
    }

    fn numbered(lines: usize, tag: &str) -> String {
        (0..lines).map(|i| format!("{tag} {i:06}\n")).collect()
    }

    fn applied(edits: &[Edit], units: &[Unit], first: usize, old: &Text) -> String {
        let mut applied = Applied {
            contrib: vec![0; edits.len()],
            pieces: vec![Vec::new(); edits.len()],
            cuts: vec![Vec::new(); edits.len()],
        };
        let mut text = old.clone();
        for unit in units[first..].iter().chain(&units[..first]) {
            let (cs, _) = unit_change(edits, unit, &mut applied, text.len());
            cs.apply(&mut text);
        }
        text.slice(0..text.len()).to_string()
    }

    #[test]
    fn long_removals_are_cut_at_line_ends_and_many_edits_split() {
        let old = Text::from(numbered(20_000, "old").as_str());
        let line = 11;
        let mut builder = ChangeSet::builder(old.len());
        for i in 0..300 {
            builder.delete(i * 2 * line..(i * 2 + 1) * line);
        }
        let inserted = numbered(9_000, "new");
        builder.replace(1_000 * line..19_000 * line, &inserted);
        let cs = builder.build();
        let edits = cs.edits();
        let units = units(edits, &[], |i| cs.post_range(i), &old);
        let removal = edits.len() - 1;
        let cuts: Vec<Range<Pos>> = units
            .iter()
            .filter_map(|u| match u {
                Unit::Cut { edit, bytes } if *edit == removal => Some(bytes.clone()),
                _ => None,
            })
            .collect();
        assert!(cuts.len() > 4, "the removal is cut: {} pieces", cuts.len());
        let first_cut = units
            .iter()
            .position(|u| matches!(u, Unit::Cut { edit, .. } if *edit == removal));
        assert!(
            matches!(
                first_cut.and_then(|i| units.get(i.checked_sub(1)?)),
                Some(Unit::Piece { edit, bytes }) if *edit == removal && bytes.start == 0
            ),
            "the first piece of the insertion goes in before the removal's"
        );
        assert_eq!(cuts.first().map(|c| c.start), Some(0));
        assert!(
            cuts.windows(2).all(|w| w[0].end == w[1].start),
            "the cuts tile the removal"
        );
        assert_eq!(cuts.last().map(|c| c.end), Some(edits[removal].at.len()));
        for c in &cuts {
            assert!(
                c.len() <= CHUNK_REMOVED + line && c.len() % line == 0,
                "{c:?} ends a line"
            );
        }
        let small = units
            .iter()
            .filter_map(|u| match u {
                Unit::Edits(range) => Some(range.len()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(small.iter().all(|&n| n <= CHUNK_EDITS) && small.len() >= 300 / CHUNK_EDITS);
        let mut expected = old.clone();
        cs.apply(&mut expected);
        let expected = expected.slice(0..expected.len()).to_string();
        for first in [0, units.len() / 2, units.len() - 1] {
            assert_eq!(applied(edits, &units, first, &old), expected, "from unit {first}");
        }
    }
}
