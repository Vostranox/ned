// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Kill ring and paste operations. With equal counts, a linear yank gives each selection
//! one part in buffer order. Otherwise each gets the parts joined by newlines.

use std::cell::OnceCell;
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, CommandId, InvocationId, Pos, Prio, Version, ViewId};
use ned_lang::syntax::CharCursor;
use ned_text::{
    ChangeSet, PreparedChange, RegionState, SelSnapshot, Selection, SelectionSet, SpanKeys, SpanPatch,
    SpanProps, Text,
};
use smallvec::SmallVec;

use crate::buffer::{Buffer, BufferFlags, BufferKind};
use crate::clipboard;
use crate::command::cancellable;
use crate::command::def::{CmdError, CmdFlags, CmdResult, DelSel};
use crate::command::invocation::{Invocation, Prefix};
use crate::cx::{AsyncCx, Cx};
use crate::edit::{
    EditError, MAX_REPEATED, PASTE_ON_POOL, TxRef, check_prepared, prepare_on_pool, prepared, readonly,
};
use crate::editor::Editor;
use crate::option::{INDENT_TABS, TAB_WIDTH, opt};
use crate::registry::{RegisterError, Registrar};
use crate::select::each::{report, visit_each, visit_ranges};
use crate::select::{SelCx, ops, rect, shape};
use crate::view;

pub const KILL_RING_SIZE: usize = 120;

/// The span runs of killed text, relative to its start.
pub type KilledSpans = Arc<[(Range<Pos>, SpanProps)]>;

const YANK_EXCLUDED: SpanKeys = SpanKeys::READ_ONLY
    .union(SpanKeys::INTANGIBLE)
    .union(SpanKeys::FIELD)
    .union(SpanKeys::KEYMAP)
    .union(SpanKeys::LOCAL_MAP);

#[derive(Clone, Debug, Default)]
pub struct KillEntry {
    /// Parts in buffer order. Touching kills share a part and rectangles keep one per row.
    pub parts: SmallVec<[Arc<str>; 1]>,
    pub spans: Option<KilledSpans>,
    pub rect: bool,
}

impl KillEntry {
    pub fn text(text: impl Into<Arc<str>>) -> Self {
        Self {
            parts: SmallVec::from_buf([text.into()]),
            spans: None,
            rect: false,
        }
    }

    pub fn joined(&self) -> Arc<str> {
        join(&self.parts)
    }

    fn is_empty(&self) -> bool {
        self.parts.iter().all(|part| part.is_empty())
    }

    /// Adjacent deletions leave a single cursor for their combined text.
    fn join_touching(&mut self, ranges: &[Range<Pos>]) {
        // Only a continuing kill can have an old part for the failed final cursor.
        let ranges = &ranges[..ranges.len().min(self.parts.len())];
        if ranges.len() < 2 {
            return;
        }
        let mut start = 0;
        let mut kept = 0;
        for group in ranges.chunk_by(|a, b| a.end == b.start) {
            let end = start + group.len();
            if group.len() == 1 {
                self.parts.swap(kept, start);
            } else {
                let joined: String = self.parts[start..end].iter().map(|p| &**p).collect();
                self.parts[kept] = Arc::from(joined);
            }
            start = end;
            kept += 1;
        }
        self.parts.truncate(kept);
    }

    /// Convert before placing the cursors. Only a single-part kill carries spans.
    fn normalize_cr(&mut self) {
        for part in &mut self.parts {
            if !part.contains('\r') {
                continue;
            }
            if let Some(spans) = &mut self.spans {
                let removed: Vec<_> = part.match_indices("\r\n").map(|(at, _)| at).collect();
                let map = |p| p - removed.partition_point(|&at| at < p);
                for (range, _) in Arc::make_mut(spans) {
                    *range = map(range.start)..map(range.end);
                }
            }
            *part = Arc::from(part.replace("\r\n", "\n").replace('\r', "\n"));
        }
    }

    /// Count the bytes before joining or repeating anything. Matching parts are each used once.
    fn yank_len(&self, count: usize) -> Result<usize, CmdError> {
        let bytes = self
            .parts
            .iter()
            .try_fold(0_usize, |n, part| n.checked_add(part.len()))
            .ok_or_else(paste_too_large)?;
        if self.parts.len() == count {
            return Ok(bytes);
        }
        bytes
            .checked_add(self.parts.len().saturating_sub(1))
            .and_then(|joined| joined.checked_mul(count))
            .filter(|&total| count <= 1 || total <= MAX_REPEATED)
            .ok_or_else(paste_too_large)
    }

    fn part_for(&self, i: usize, count: usize, joined: &OnceCell<Arc<str>>) -> Arc<str> {
        match self.parts.get(i) {
            Some(part) if self.parts.len() == count => Arc::clone(part),
            _ => Arc::clone(joined.get_or_init(|| self.joined())),
        }
    }
}

fn paste_too_large() -> CmdError {
    CmdError::user(format!(
        "Paste requires more than {} MiB of text",
        MAX_REPEATED >> 20
    ))
}

#[derive(Clone, Debug, Default)]
pub struct KillRing {
    entries: VecDeque<KillEntry>,
    /// Only the cursors left by this kill need an empty final part.
    missed_eof: Option<(BufferId, Version, u64, u64)>,
    yank: usize,
    /// The head is still the entry recorded by the preceding kill command.
    appendable: bool,
    inserted: Option<Insertion>,
}

/// The selections delimit the insertion until they or the editable text change.
#[derive(Clone, Copy, Debug)]
struct Insertion {
    by: InvocationId,
    view: ViewId,
    buffer: BufferId,
    version: Version,
    cursors: Cursors,
    rect: bool,
}

impl KillRing {
    /// A completed paste can be cycled only if this invocation actually inserted text.
    pub(crate) fn finish_paste(&mut self, inv: &Invocation, result: &CmdResult) {
        self.inserted = self.inserted.filter(|placed| {
            result.is_ok() && placed.by == inv.id && placed.view == inv.view && placed.buffer == inv.buffer
        });
    }

    /// Repeating the newest kill replaces its spans without adding a duplicate.
    pub fn push(&mut self, e: KillEntry) {
        self.missed_eof = None;
        self.appendable = false;
        self.yank = 0;
        if let Some(head) = self
            .entries
            .front_mut()
            .filter(|head| head.parts == e.parts && head.rect == e.rect)
        {
            head.spans = e.spans;
            return;
        }
        self.entries.push_front(e);
        self.entries.truncate(KILL_RING_SIZE);
    }

    /// Append matching parts, prepending for backward kills. A different shape starts a new entry.
    pub fn append(&mut self, e: KillEntry, before: bool) {
        self.record(e, true, before, &[]);
    }

    /// A fresh entry must have its final shape before push compares it with the previous one.
    /// Only a continuing kill combines the old and new text per cursor before joining neighbours.
    fn record(&mut self, mut e: KillEntry, continuing: bool, before: bool, ranges: &[Range<Pos>]) -> bool {
        self.missed_eof = None;
        let fits = |n| n == e.parts.len() || (!ranges.is_empty() && n == ranges.len());
        let Some(head) = self
            .entries
            .front_mut()
            .filter(|head| continuing && fits(head.parts.len()) && head.rect == e.rect)
        else {
            e.join_touching(ranges);
            self.push(e);
            return false;
        };
        let old_len = head.parts.first().map_or(0, |p| p.len());
        let new_len = e.parts.first().map_or(0, |p| p.len());
        head.spans = if before {
            combine(e.spans.as_ref(), new_len, head.spans.as_ref())
        } else {
            combine(head.spans.as_ref(), old_len, e.spans.as_ref())
        };
        for (old, new) in head.parts.iter_mut().zip(e.parts) {
            let joined = if before { [&*new, &**old] } else { [&**old, &*new] };
            *old = Arc::from(joined.concat());
        }
        head.join_touching(ranges);
        self.yank = 0;
        true
    }

    pub fn current(&self) -> Option<&KillEntry> {
        self.entries.get(self.yank)
    }

    pub fn rotate(&mut self, n: i64) -> Option<&KillEntry> {
        let len = i64::try_from(self.entries.len()).ok().filter(|len| *len > 0)?;
        let at = i64::try_from(self.yank).unwrap_or(0) + n.rem_euclid(len);
        self.yank = usize::try_from(at.rem_euclid(len)).unwrap_or(0);
        self.entries.get(self.yank)
    }

    /// The entry `n` places older than the yank pointer, without moving it.
    pub fn get(&self, n: usize) -> Option<&KillEntry> {
        let len = self.entries.len();
        (len > 0).then(|| &self.entries[(self.yank + n % len) % len])
    }

    /// The entries, newest first.
    pub fn iter(&self) -> impl Iterator<Item = &KillEntry> {
        self.entries.iter()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn join(parts: &[Arc<str>]) -> Arc<str> {
    match parts {
        [one] => Arc::clone(one),
        parts => Arc::from(parts.iter().map(|p| &**p).collect::<Vec<_>>().join("\n")),
    }
}

fn combine(
    first: Option<&KilledSpans>,
    first_len: usize,
    second: Option<&KilledSpans>,
) -> Option<KilledSpans> {
    if first.is_none() && second.is_none() {
        return None;
    }
    let shifted = second
        .into_iter()
        .flat_map(|runs| runs.iter())
        .map(|(r, props)| (r.start + first_len..r.end + first_len, props.clone()));
    Some(
        first
            .into_iter()
            .flat_map(|runs| runs.iter().cloned())
            .chain(shifted)
            .collect(),
    )
}

pub fn follows_kill(ed: &Editor, inv: &Invocation) -> bool {
    ed.kill.appendable
        && inv
            .last
            .and_then(|id| ed.reg.commands.get(id))
            .is_some_and(|def| def.flags.contains(CmdFlags::KILL))
}

/// Count rectangle yanks so cycling can explain why it refuses them.
pub fn follows_yank(ed: &Editor, inv: &Invocation) -> bool {
    previous_yank(ed, inv).is_some()
}

fn previous_yank(ed: &Editor, inv: &Invocation) -> Option<Insertion> {
    yank_in(ed, inv.view, inv.last).filter(|placed| placed.buffer == inv.buffer)
}

/// A large paste can outlive the input gate before its insertion is recorded.
pub fn yank_active(cx: &mut Cx<'_>, view: ViewId) -> bool {
    let core = cx.core();
    let ed = cx.editor();
    let Ok(buffer) = view::flushed_buffer_of(ed, view) else {
        return false;
    };
    yank_in(ed, view, ed.cmdloop.outside.last_command).is_some()
        || core.runtime().running.borrow().invocations().any(|inv| {
            inv.view == view
                && inv.buffer == buffer
                && ed.reg.commands.get(inv.command).is_some_and(|d| d.is_yank())
        })
}

fn yank_in(ed: &Editor, id: ViewId, last: Option<CommandId>) -> Option<Insertion> {
    if !ed.reg.commands.get(last?)?.is_yank() {
        return None;
    }
    let placed = ed.kill.inserted?;
    let view = ed.views.get(id)?;
    let buffer = ed.buffers.get(placed.buffer)?;
    (placed.view == id
        && view.buffer == placed.buffer
        && buffer.open_tx().is_none_or(|tx| tx.is_empty())
        && placed.cursors.at_destination(view, buffer, placed.version))
    .then_some(placed)
}

/// Called in the edit's transaction. A nonempty transaction advances the version once at commit.
fn record_yank(ed: &mut Editor, inv: &Invocation, rect: bool) {
    ed.flush(inv.buffer);
    let Some(def) = ed.reg.commands.get(inv.command).filter(|def| def.is_yank()) else {
        return;
    };
    let flags = def.flags;
    let Some(buffer) = ed.buffers.get(inv.buffer) else {
        return;
    };
    if buffer.open_tx().is_none_or(|tx| tx.is_empty()) {
        return;
    }
    let version = buffer.version().next();
    // Finish the yank's own selection changes before saving the identity of all mark/head pairs.
    if !flags.contains(CmdFlags::KEEP_SELECTION) {
        ops::deactivate(ed, inv.view);
    }
    let view = &mut ed.views[inv.view];
    if !flags.contains(CmdFlags::KEEP_GOAL) {
        view.sels.clear_goals();
    }
    ed.kill.inserted = Some(Insertion {
        by: inv.id,
        view: inv.view,
        buffer: inv.buffer,
        version,
        cursors: Cursors::of(view),
        rect,
    });
}

/// A command hook that maps the pasted selections through more edits can keep the yank cyclable.
pub fn remap_yank(ed: &mut Editor, inv: &Invocation) {
    if let Some(placed) = ed.kill.inserted
        && placed.by == inv.id
        && placed.view == inv.view
        && placed.buffer == inv.buffer
        && ed
            .buffers
            .get(inv.buffer)
            .is_some_and(|b| b.version() == placed.version)
    {
        record_yank(ed, inv, placed.rect);
    }
}

pub fn record(cx: &mut Cx<'_>, inv: &Invocation, entry: KillEntry, before: bool) {
    record_parts(cx, inv, entry, before, &[]);
}

/// Save cached foreign text before overwriting the clipboard. Only the first kill writes immediately.
fn record_parts(cx: &mut Cx<'_>, inv: &Invocation, entry: KillEntry, before: bool, ranges: &[Range<Pos>]) {
    let ed = cx.editor();
    if entry.is_empty() {
        // The command still counts as a kill in invocation history. It can continue a run,
        // but must not start one with the old ring head.
        ed.kill.appendable = follows_kill(ed, inv);
        return;
    }
    if let Some(text) = clipboard::take_cached_foreign(ed) {
        ed.kill.push(KillEntry::text(text));
    }
    // Check after the import because a new ring entry ends the run.
    let continuing = follows_kill(ed, inv);
    let appending = ed.kill.record(entry, continuing, before, ranges);
    ed.kill.appendable = true;
    clipboard::write_kill(cx, appending);
}

pub fn kill_new(cx: &mut Cx<'_>, entry: KillEntry) {
    if !entry.is_empty() {
        copy_entry(cx, entry);
    }
}

/// Copy the exact result of a selection, even when filtering it removed every line.
pub fn copy_entry(cx: &mut Cx<'_>, entry: KillEntry) {
    let ed = cx.editor();
    if let Some(text) = clipboard::take_cached_foreign(ed) {
        ed.kill.push(KillEntry::text(text));
    }
    ed.kill.push(entry);
    clipboard::write_kill(cx, false);
}

pub fn kill_append(cx: &mut Cx<'_>, text: Arc<str>, before: bool) {
    if text.is_empty() {
        return;
    }
    let ed = cx.editor();
    ed.kill.append(KillEntry::text(text), before);
    clipboard::write_kill(cx, false);
}

/// Visit last to first but store parts in buffer order.
pub fn kill_each(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    backward: bool,
    mut range_of: impl FnMut(&mut SelCx<'_, '_>) -> Result<Option<Range<Pos>>, CmdError>,
) -> CmdResult {
    let ed = cx.editor();
    let b = view::flushed_buffer_of(ed, inv.view)?;
    let sels = &ed.views[inv.view].sels;
    let count = sels.len();
    let buf = ed.buffers.get(b).ok_or_else(prepared::changed)?;
    let version = buf.version().next();
    let eof = buf.text().len();
    let last_at_eof = !backward && sels.as_slice().last().is_some_and(|s| s.head == eof);
    let source =
        (backward && count > 1 && follows_kill(ed, inv)).then(|| (buf.text().clone(), sels.snapshot()));
    let mut parts = vec![None; count];
    let mut spans = None;
    let visited = visit_ranges(cx, inv, None, |s| {
        let Some(range) = range_of(s)? else {
            return Ok(());
        };
        if count == 1 {
            let b = s.buffer();
            spans = killed_spans(s.cx().editor(), b, &range);
        }
        let text = s.delete(range.clone()).map_err(edit_error)?;
        if let Some(slot) = parts.get_mut(s.index()) {
            *slot = Some((range, text));
        }
        Ok(())
    })?;
    let missed = last_at_eof
        && matches!(&visited.failed[..], [(i, _)] if *i + 1 == count)
        && parts[..count - 1].iter().all(Option::is_some);
    for (i, _) in &visited.failed {
        if let Some(slot) = parts.get_mut(*i) {
            *slot = None;
        }
    }
    report(cx, visited)?;
    // A backward deletion can pass earlier heads and move them all to its start.
    // Split the contiguous cut at the original heads before prepending to each old part.
    if let Some((text, heads)) = source {
        let mut split = false;
        for i in (1..count).rev() {
            let at = heads.sels[i - 1].head;
            if let [Some((left, _)), Some((right, _))] = &mut parts[i - 1..=i]
                && left.end == right.start
                && right.start < at
                && at <= right.end
                && text.floor_char_boundary(at) == at
            {
                left.end = at;
                right.start = at;
                split = true;
            }
        }
        if split {
            for (range, part) in parts.iter_mut().flatten() {
                *part = Arc::from(text.slice(range.clone()).to_cow());
            }
        }
    }
    let (mut ranges, parts): (SmallVec<[Range<Pos>; 1]>, _) = parts.into_iter().flatten().unzip();
    if missed {
        ranges.push(eof..eof);
    }
    let entry = KillEntry {
        parts,
        spans,
        rect: false,
    };
    record_parts(cx, inv, entry, backward, &ranges);
    if missed {
        let ed = cx.editor();
        let sels = &ed.views[inv.view].sels;
        ed.kill.missed_eof = Some((b, version, sels.generation(), sels.writes()));
    }
    Ok(())
}

/// Inactive regions count. The primary selection's direction decides whether to prepend.
pub fn kill_regions(cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
    let ed = cx.editor();
    view::flushed_buffer_of(ed, inv.view)?;
    let view = &ed.views[inv.view];
    if view.sels.rect {
        return kill_rectangle(cx, inv);
    }
    let primary = *view.sels.primary();
    let backward = primary.mark.is_some_and(|m| primary.head < m);
    kill_each(cx, inv, backward, |s| {
        ops::region_or_mark(&s.selection()).map(Some)
    })
}

/// For a large linear kill, reuse the inverse prepared on the pool as the killed text.
pub async fn kill(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    if core.update(|cx| {
        let ed = cx.editor();
        view::flushed_buffer_of(ed, inv.view)?;
        Ok::<_, CmdError>(ed.views[inv.view].sels.rect)
    })?? {
        return rect::Region::snapshot(core, inv)?
            .apply(core, inv, rect::RectangleOp::Kill)
            .await;
    }
    let Some(plan) = core.update(|cx| plan_bulk_kill(cx, inv))?? else {
        return core.update(|cx| kill_regions(cx, inv))?;
    };
    let range = plan.range.clone();
    let build = move |text: &Text| {
        let mut deletion = ChangeSet::builder(text.len());
        deletion.replace(range, "");
        deletion.build()
    };
    let _interrupt = core.keep_interruptible(&inv.cancel);
    let prepared = prepare_on_pool(core, plan.buffer, plan.base, build, &inv.cancel).await?;
    core.update(|cx| finish_bulk_kill(cx, inv, plan, prepared))?
}

#[derive(Debug)]
struct BulkKill {
    buffer: BufferId,
    base: Version,
    range: Range<Pos>,
    spans: Option<KilledSpans>,
    backward: bool,
}

fn plan_bulk_kill(cx: &mut Cx<'_>, inv: &Invocation) -> Result<Option<BulkKill>, CmdError> {
    let ed = cx.editor();
    let b = view::flushed_buffer_of(ed, inv.view)?;
    let view = &ed.views[inv.view];
    if view.sels.rect || view.sels.len() != 1 {
        return Ok(None);
    }
    let primary = *view.sels.primary();
    let range = ops::region_or_mark(&primary)?;
    if range.len() <= PASTE_ON_POOL {
        return Ok(None);
    }
    readonly::check(ed, b, &range).map_err(edit_error)?;
    let base = ed
        .buffers
        .get(b)
        .map(Buffer::version)
        .ok_or_else(|| CmdError::user("No such buffer"))?;
    let spans = killed_spans(ed, b, &range);
    Ok(Some(BulkKill {
        buffer: b,
        base,
        backward: primary.mark.is_some_and(|m| primary.head < m),
        range,
        spans,
    }))
}

fn finish_bulk_kill(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    plan: BulkKill,
    prepared: PreparedChange,
) -> CmdResult {
    let killed = prepared
        .inverse
        .edits()
        .first()
        .map(|e| Arc::clone(&e.text))
        .unwrap_or_default();
    let mut tx = cx.edit(plan.buffer).map_err(edit_error)?;
    tx.apply_prepared(prepared).map_err(prepared::refused)?;
    let entry = KillEntry {
        parts: SmallVec::from_buf([killed]),
        spans: plan.spans,
        rect: false,
    };
    record(cx, inv, entry, plan.backward);
    Ok(())
}

/// Includes inactive regions and deactivates the selection after copying.
pub fn copy_regions(cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
    let plan = plan_copy(cx, inv, false)?;
    let parts = parts_of(&plan.text, &plan.ranges, plan.rect, plan.shaped, &inv.cancel)?;
    finish_copy(cx, inv, plan, parts);
    ops::deactivate(cx.editor(), inv.view);
    Ok(())
}

pub async fn copy(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    copy_region_shape(core, inv, CopyMode::Region).await
}

pub async fn copy_keep_selection(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    copy_region_shape(core, inv, CopyMode::KeepSelection).await
}

/// Copy the rectangle between point and mark, including when the region is linear.
pub async fn copy_rectangle(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    copy_region_shape(core, inv, CopyMode::Rectangle).await
}

enum CopyMode {
    Region,
    KeepSelection,
    Rectangle,
}

async fn copy_region_shape(core: &AsyncCx, inv: &Invocation, mode: CopyMode) -> CmdResult {
    let rectangle = matches!(mode, CopyMode::Rectangle);
    let plan = core.update(|cx| plan_copy(cx, inv, rectangle))??;
    if plan.rect.is_none()
        && let Some(term) = core.read(|r| crate::term::TerminalText::of(r.editor(), inv.buffer))?
        && let Some(entry) = (term.copy)(core, inv.buffer, inv.view, &inv.cancel).await?
    {
        core.update(|cx| {
            record(cx, inv, entry, plan.backward);
            if !matches!(mode, CopyMode::KeepSelection) {
                ops::deactivate(cx.editor(), inv.view);
            }
        })?;
        return Ok(());
    }
    let parts = copy_parts(core, inv, &plan).await?;
    core.update(|cx| {
        let cursors = plan.cursors;
        finish_copy(cx, inv, plan, parts);
        if !matches!(mode, CopyMode::KeepSelection) && cursors.stayed(cx.editor(), inv) {
            ops::deactivate(cx.editor(), inv.view);
        }
    })?;
    Ok(())
}

pub async fn copy_lines(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let plan = core.update(|cx| {
        let ed = cx.editor();
        let buffer = view::buffer_of(ed, inv.view)?;
        ed.flush(buffer);
        let text = text_of(ed, buffer)?;
        let floor = crate::prompt::buffer::input_start(ed, inv.view).unwrap_or(0);
        let ranges: Vec<_> = ed.views[inv.view]
            .sels
            .as_slice()
            .iter()
            .map(|s| {
                let line = text.line_of(s.head);
                text.line_range(line).start.max(floor)
                    ..text.line_range(line.saturating_add(1)).start.max(floor)
            })
            .collect();
        let spans = match ranges.as_slice() {
            [one] => killed_spans(ed, buffer, one),
            _ => None,
        };
        Ok::<_, CmdError>(CopyPlan {
            text,
            cursors: Cursors::of(&ed.views[inv.view]),
            ranges,
            spans,
            rect: None,
            shaped: false,
            backward: false,
        })
    })??;
    let parts = copy_parts(core, inv, &plan).await?;
    core.update(|cx| {
        kill_new(
            cx,
            KillEntry {
                parts,
                spans: plan.spans,
                rect: false,
            },
        );
        if plan.cursors.stayed(cx.editor(), inv) {
            ops::deactivate(cx.editor(), inv.view);
        }
    })?;
    Ok(())
}

async fn copy_parts(
    core: &AsyncCx,
    inv: &Invocation,
    plan: &CopyPlan,
) -> Result<SmallVec<[Arc<str>; 1]>, CmdError> {
    let large = match plan.rect {
        Some(tab) => plan
            .ranges
            .iter()
            .any(|r| rect::RectangleOp::Kill.on_pool(&plan.text, r.start, r.end, tab)),
        None => plan.ranges.iter().map(|r| r.len()).sum::<usize>() > PASTE_ON_POOL,
    };
    if !large {
        return parts_of(&plan.text, &plan.ranges, plan.rect, plan.shaped, &inv.cancel);
    }
    let _activity =
        crate::redisplay::modeline::RunningActivity::begin(core, "copy", "Copying selection".into())?;
    let (text, ranges, rect, shaped) = (plan.text.clone(), plan.ranges.clone(), plan.rect, plan.shaped);
    let parts = core
        .services()
        .cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |cancel| {
            parts_of(&text, &ranges, rect, shaped, cancel)
        })
        .await?;
    inv.cancel.check()?;
    parts
}

/// Copy the selected columns for a register without touching the kill ring or clipboard.
pub async fn rectangle_text(core: &AsyncCx, inv: &Invocation) -> Result<String, CmdError> {
    let plan = core.update(|cx| plan_copy(cx, inv, true))??;
    let parts = copy_parts(core, inv, &plan).await?;
    Ok(parts.join("\n"))
}

/// If deletion is refused, copy the displayed columns and keep the rectangle selected.
pub(crate) async fn save_refused_rectangle(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let plan = core.update(|cx| plan_copy(cx, inv, true))??;
    let parts = copy_parts(core, inv, &plan).await?;
    core.update(|cx| record_rectangle(cx, inv, parts))?;
    Ok(())
}

struct CopyPlan {
    text: Text,
    cursors: Cursors,
    ranges: Vec<Range<Pos>>,
    spans: Option<KilledSpans>,
    rect: Option<u32>,
    /// The buffer shaped the region ([`shape::shaped`]). Its ranges copy as one text, a line each.
    shaped: bool,
    backward: bool,
}

/// Override a linear copy where the buffer contains display-only formatting.
pub struct CopyText(pub fn(&Editor, BufferId, Range<Pos>) -> Option<String>);

/// Source text for a linear range in a flushed buffer, if it differs from the display.
pub fn copy_range(ed: &Editor, b: BufferId, range: Range<Pos>) -> Option<String> {
    let buf = ed.buffers.get(b)?;
    let copy = buf.ext.get::<CopyText>()?;
    buf.text().get_slice(range.clone())?;
    (copy.0)(ed, b, range)
}

pub(crate) fn copy_text(ed: &Editor, view: ViewId) -> Option<String> {
    let v = ed.views.get(view)?;
    if v.sels.rect || v.sels.len() != 1 {
        return None;
    }
    copy_range(ed, v.buffer, v.sels.primary().range()?)
}

fn plan_copy(cx: &mut Cx<'_>, inv: &Invocation, rectangle: bool) -> Result<CopyPlan, CmdError> {
    let ed = cx.editor();
    let b = view::buffer_of(ed, inv.view)?;
    ed.flush(b);
    let view = &ed.views[inv.view];
    let cursors = Cursors::of(view);
    let primary = *view.sels.primary();
    ops::region_or_mark(&primary)?;
    let backward = primary.mark.is_some_and(|m| primary.head < m);
    // A region reaching rows that show another buffer's lines copies the text as shown.
    if rectangle && let Some(refusal) = view::rows::rectangle_refusal(ed, inv.view) {
        return Err(CmdError::user(refusal));
    }
    if !rectangle
        && let Some(shown) =
            crate::view::rows::selected_text(ed, inv.view).or_else(|| copy_text(ed, inv.view))
    {
        let text = Text::from(shown.as_str());
        let whole = 0..text.len();
        return Ok(CopyPlan {
            ranges: Vec::from([whole]),
            text,
            cursors,
            spans: None,
            rect: None,
            shaped: false,
            backward,
        });
    }
    let view = &ed.views[inv.view];
    let text = text_of(ed, b)?;
    let rect = (rectangle || view.sels.rect).then(|| opt(ed, TAB_WIDTH, b, inv.view));
    let shaped_ranges = match (rect, primary.mark) {
        (None, Some(mark)) if view.sels.len() == 1 => ed
            .buffers
            .get(b)
            .and_then(|buffer| shape::shaped(buffer, mark, primary.head, 0..text.len())),
        _ => None,
    };
    let shaped = shaped_ranges.is_some();
    let ranges: Vec<Range<Pos>> =
        shaped_ranges.unwrap_or_else(|| view.sels.as_slice().iter().filter_map(Selection::range).collect());
    let spans = match ranges.as_slice() {
        [one] if rect.is_none() && !shaped => killed_spans(ed, b, one),
        _ => None,
    };
    Ok(CopyPlan {
        text,
        cursors,
        ranges,
        spans,
        rect,
        shaped,
        backward,
    })
}

/// Rectangle rows keep their display width by expanding tabs and padding short lines.
fn parts_of(
    text: &Text,
    ranges: &[Range<Pos>],
    rect: Option<u32>,
    shaped: bool,
    cancel: &CancelToken,
) -> Result<SmallVec<[Arc<str>; 1]>, CmdError> {
    Ok(match rect {
        Some(tab) => {
            let mut rows = SmallVec::new();
            let mut remaining = MAX_REPEATED;
            for r in ranges {
                for part in rect::copy_rows(text, r.start, r.end, tab, cancel)? {
                    remaining = remaining.checked_sub(part.len()).ok_or_else(rect::too_large)?;
                    rows.push(part);
                }
            }
            rows
        }
        None if shaped => {
            let lines: Vec<_> = ranges.iter().map(|r| text.slice(r.clone()).to_cow()).collect();
            std::iter::once(Arc::from(lines.join("\n"))).collect()
        }
        None => ranges
            .iter()
            .map(|r| Arc::from(text.slice(r.clone()).to_cow()))
            .collect(),
    })
}

fn finish_copy(cx: &mut Cx<'_>, inv: &Invocation, plan: CopyPlan, parts: SmallVec<[Arc<str>; 1]>) {
    let entry = KillEntry {
        parts,
        spans: plan.spans,
        rect: plan.rect.is_some(),
    };
    record(cx, inv, entry, plan.backward);
}

fn kill_rectangle(cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
    let ed = cx.editor();
    let b = view::flushed_buffer_of(ed, inv.view)?;
    let mut sels = ed.views[inv.view].sels.snapshot();
    ops::region_or_mark(ed.views[inv.view].sels.primary())?;
    let indent = rect::Indent {
        tab_width: opt(ed, TAB_WIDTH, b, inv.view),
        tabs: false,
    };
    let edit = rect::edit(
        &text_of(ed, b)?,
        &mut sels,
        indent,
        &rect::RectangleOp::Kill,
        &inv.cancel,
    )?;
    apply_rect(cx, b, &edit.change)?;
    cx.editor().flush(b);
    cx.editor().views[inv.view].sels.restore(&sels);
    record_rectangle(cx, inv, edit.killed);
    Ok(())
}

pub(crate) fn record_rectangle(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    killed: impl IntoIterator<Item = Arc<str>>,
) {
    let entry = KillEntry {
        parts: killed.into_iter().collect(),
        spans: None,
        rect: true,
    };
    record(cx, inv, entry, false);
}

pub(crate) fn apply_rect(cx: &mut Cx<'_>, b: BufferId, change: &ChangeSet) -> CmdResult {
    if change.is_empty() {
        return Ok(());
    }
    cx.edit(b)
        .map_err(edit_error)?
        .apply_user_changes(change)
        .map_err(edit_error)
}

pub(crate) fn place_primary(ed: &mut Editor, b: BufferId, view: ViewId, head: Pos, mark: Pos) {
    ed.flush(b);
    let sels = &mut ed.views[view].sels;
    let index = sels.primary_index();
    sels.set(
        index,
        ned_text::Selection {
            head,
            mark: Some(mark),
            goal: None,
        },
    );
}

/// Skip masked prompts. Hold typed keys during the read but allow interruption.
pub async fn import_clipboard(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    read_for_yank(core, inv).await.map(drop)
}

type ImagePaste = futures_util::future::LocalBoxFuture<'static, Result<bool, CmdError>>;

/// Capture the destination before reading the clipboard. Only poll the image paste when there
/// was no text. False keeps the kill-ring fallback.
#[derive(Clone, Copy)]
pub struct PasteImage(pub fn(&mut Cx<'_>, &Invocation) -> ImagePaste);

enum Yank {
    Ring,
    Secret(KillEntry),
    Image(ImagePaste, YankTarget),
}

struct YankTarget {
    cursors: Cursors,
    version: Version,
    edge: Option<Arc<[u32]>>,
}

impl YankTarget {
    fn check(&self, ed: &Editor, inv: &Invocation) -> CmdResult {
        let buffer = ed.buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?;
        let mask = buffer.ext.get::<crate::prompt::buffer::MaskTransition>();
        if !self
            .cursors
            .at_destination(&ed.views[inv.view], buffer, self.version)
            && !mask.is_some_and(|m| {
                m.before == (self.version, self.cursors)
                    && m.after == (buffer.version(), Cursors::of(&ed.views[inv.view]))
                    && buffer.open_tx().is_none_or(|tx| tx.is_empty())
            })
        {
            return Err(CmdError::Cancelled);
        }
        if self.edge.is_some() && ops::waiting_edge(ed, inv.view) != self.edge {
            return Err(CmdError::Cancelled);
        }
        Ok(())
    }
}

async fn clipboard_wait<T>(
    core: &AsyncCx,
    inv: &Invocation,
    read: impl Future<Output = T>,
) -> Result<T, CmdError> {
    let gate = &core.runtime().gate;
    let kept = gate.keep_until_prompt(inv.id);
    let result = cancellable(&inv.cancel, read).await;
    if kept {
        gate.asks_nothing(inv.id);
    }
    result
}

/// A masked prompt gets foreign text directly. Other destinations take it from the ring.
async fn read_for_yank(core: &AsyncCx, inv: &Invocation) -> Result<Yank, CmdError> {
    let (target, image) = core.update(|cx| {
        let ed = cx.editor();
        destination(ed, inv)?;
        let buffer = ed.buffers.get(inv.buffer).ok_or_else(prepared::changed)?;
        let cursors = Cursors::of(&ed.views[inv.view]);
        let version = buffer.version();
        let edge = ops::waiting_edge(ed, inv.view);
        let paste = buffer.ext.get::<PasteImage>().copied();
        let image = paste.map(|PasteImage(start)| start(cx, inv));
        Ok::<_, CmdError>((
            YankTarget {
                cursors,
                version,
                edge,
            },
            image,
        ))
    })??;
    let read = clipboard_wait(core, inv, clipboard::read_for_paste(core)).await??;
    inv.cancel.check()?;
    core.update(|cx| {
        if inv.prompt.is_some() {
            crate::prompt::buffer::sync_secrets(cx);
        }
        let ed = cx.editor();
        destination(ed, inv)?;
        let buffer = ed.buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?;
        let secret = buffer.flags.contains(BufferFlags::SECRET);
        // A transcript can grow during the read. Only inserting text needs the original cursors.
        if !secret
            && read.empty()
            && let Some(image) = image
        {
            let _ = read.take_foreign(ed)?;
            return Ok(Yank::Image(image, target));
        }
        target.check(ed, inv)?;
        if secret {
            return Ok(match read.take_secret(ed)? {
                Some(text) => Yank::Secret(KillEntry::text(text)),
                None => Yank::Ring,
            });
        }
        if let Some(text) = read.take_foreign(ed)? {
            ed.kill.push(KillEntry::text(text));
        }
        Ok(Yank::Ring)
    })?
}

/// Without rotation, hold the input gate during the clipboard read. A changed buffer or
/// selection leaves foreign text available for the next yank.
pub async fn yank(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let (swap, rotate) = match inv.prefix {
        Prefix::None => (false, 0),
        Prefix::Universal(_) => (true, 0),
        Prefix::Number(n) => (false, i128::from(n) - 1),
        Prefix::Minus => (false, -2),
    };
    if rotate == 0 {
        match read_for_yank(core, inv).await? {
            Yank::Secret(secret) => return insert_entry(core, inv, secret, swap).await,
            Yank::Image(paste, target) => {
                if clipboard_wait(core, inv, paste).await?? {
                    return Ok(());
                }
                core.update(|cx| {
                    let ed = cx.editor();
                    destination(ed, inv)?;
                    target.check(ed, inv)
                })??;
            }
            Yank::Ring => {}
        }
    }
    let entry = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let sels = &ed.views.get(inv.view)?.sels;
            let version = ed.buffers.get(inv.buffer)?.version();
            // Deactivating the region and clearing goals leave the write count alone.
            let restore = follows_kill(ed, inv)
                && !sels.region.is_active()
                && ed.kill.missed_eof == Some((inv.buffer, version, sels.generation(), sels.writes()));
            let ring = &mut ed.kill;
            let len = i128::try_from(ring.len()).ok()?.max(1);
            let mut entry = ring.rotate(i64::try_from(rotate.rem_euclid(len)).ok()?)?.clone();
            if restore && ring.yank == 0 && entry.parts.len() + 1 == sels.len() {
                entry.parts.push(Arc::from(""));
            }
            Some(entry)
        })?
        .ok_or_else(|| CmdError::user("Kill ring is empty"))?;
    insert_entry(core, inv, entry, swap).await
}

/// Restore spans only at a single selection outside prompts. Preserve cursors moved
/// during preparation and disable cycling in that case.
pub async fn insert_entry(core: &AsyncCx, inv: &Invocation, mut entry: KillEntry, swap: bool) -> CmdResult {
    // A rectangle has one insertion corner. Multiple destinations use the ordinary part distribution.
    if entry.rect && core.read(|cx| selection_count(cx.editor(), inv.view) == 1)? {
        return insert_rectangle(core, inv, entry, swap).await;
    }
    let start = |cx: &mut Cx<'_>, entry: &KillEntry| {
        let ed = cx.editor();
        let targets = paste_targets(ed, inv.view, entry, replaces_region(ed, inv))?;
        let large = targets.total > PASTE_ON_POOL;
        if !large && targets.block_index.is_none() {
            insert_text(cx, inv, entry, swap, &targets.ranges)?;
            return Ok::<_, CmdError>(None);
        }
        let plan = plan_paste(ed, inv, entry, swap, targets)?;
        if large {
            return Ok(Some(plan));
        }
        let len = ed
            .buffers
            .get(inv.buffer)
            .ok_or_else(prepared::changed)?
            .text()
            .len();
        let edits = paste_change(len, &plan.ranges, entry);
        readonly::user_changes(ed, inv.buffer, &edits).map_err(edit_error)?;
        ops::push_mark(ed, inv.buffer, plan.primary.mark, plan.primary.head);
        let mut tx = cx.edit(inv.buffer).map_err(edit_error)?;
        tx.apply_changes(&edits).map_err(edit_error)?;
        finish_paste(cx, inv, &plan, true)?;
        Ok(None)
    };
    let mut pending = None;
    let mut plan = core.update(|cx| {
        let ed = cx.editor();
        destination(ed, inv)?;
        let b = ed.buffers.get(inv.buffer).ok_or_else(prepared::changed)?;
        if b.form().cr_only() {
            if entry.yank_len(1)? > PASTE_ON_POOL {
                pending = Some((Cursors::of(&ed.views[inv.view]), b.version()));
                return Ok(None);
            }
            entry.normalize_cr();
        }
        start(cx, &entry)
    })??;
    if pending.is_none() && plan.is_none() {
        return Ok(());
    }
    let _interrupt = core.keep_interruptible(&inv.cancel);
    if let Some((cursors, version)) = pending {
        entry = core
            .services()
            .cpu
            .run(Prio::Interactive, inv.cancel.clone(), move |_| {
                entry.normalize_cr();
                entry
            })
            .await?;
        inv.cancel.check()?;
        plan = core.update(|cx| {
            let ed = cx.editor();
            if !cursors.stayed(ed, inv)
                || ed
                    .buffers
                    .get(inv.buffer)
                    .is_none_or(|b| b.version() != version || !b.form().cr_only())
            {
                return Err(prepared::changed());
            }
            start(cx, &entry)
        })??;
    }
    let Some(mut plan) = plan else { return Ok(()) };
    let ranges = std::mem::take(&mut plan.ranges);
    let build = move |text: &Text| paste_change(text.len(), &ranges, &entry);
    let prepared = prepare_on_pool(core, plan.buffer, plan.base, build, &inv.cancel).await?;
    core.update(|cx| place_paste(cx, inv, &mut plan, prepared))?
}

/// Flushes pending edits if the window still shows the original buffer.
pub fn destination(ed: &mut Editor, inv: &Invocation) -> CmdResult {
    if view::flushed_buffer_of(ed, inv.view)? == inv.buffer {
        return Ok(());
    }
    Err(CmdError::Cancelled)
}

/// The uninterrupted run of provider edits before the editable tail. A stream can outlive the change log.
#[derive(Default)]
struct ProtectedPrefix {
    since: Version,
    through: Version,
    end: Pos,
}

/// Call after a single committed replacement strictly inside a protected prefix.
/// Each such replacement maps the view's selections exactly once.
pub fn prefix_changed(buffer: &mut Buffer, before: Version, end: Pos) {
    let through = buffer.version();
    let prefix = buffer.ext.get_or_default::<ProtectedPrefix>();
    if prefix.through != before {
        prefix.since = before;
    }
    prefix.through = through;
    prefix.end = end;
}

/// A replacement selection set can start at the same version. A region change alone bumps the version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cursors {
    generation: u64,
    version: u64,
}

impl Cursors {
    pub(crate) fn at_destination(self, view: &view::View, buffer: &Buffer, base: Version) -> bool {
        if buffer.version() == base {
            return self == Self::of(view);
        }
        let Some(prefix) = buffer.ext.get::<ProtectedPrefix>() else {
            return false;
        };
        let sels = &view.sels;
        prefix.through == buffer.version()
            && prefix.since <= base
            && base < prefix.through
            && buffer.open_tx().is_none_or(|tx| tx.is_empty())
            && self.generation == sels.generation()
            && sels.version().checked_sub(self.version) == Some(prefix.through.0 - base.0)
            && sels.as_slice().iter().all(|s| {
                s.head >= prefix.end && (!sels.region.is_active() || s.mark.is_none_or(|m| m >= prefix.end))
            })
    }

    pub(crate) fn of(view: &view::View) -> Self {
        Self {
            generation: view.sels.generation(),
            version: view.sels.version(),
        }
    }

    /// Check before applying the edit, which maps the selections and bumps their version.
    pub(crate) fn stayed(self, ed: &mut Editor, inv: &Invocation) -> bool {
        ed.flush(inv.buffer);
        ed.views
            .get(inv.view)
            .is_some_and(|v| v.buffer == inv.buffer && self == Self::of(v))
    }
}

/// A failed cursor can still have an unrelated mark. Only a complete yank can be cycled.
fn yank_each(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    body: impl FnMut(&mut SelCx<'_, '_>) -> CmdResult,
) -> CmdResult {
    let visited = visit_each(cx, inv, body)?;
    if visited.failed.is_empty() {
        record_yank(cx.editor(), inv, false);
    }
    report(cx, visited)
}

struct PasteTargets {
    ranges: Vec<rect::Piece>,
    block_index: Option<usize>,
    bytes: usize,
    total: usize,
}

/// Use the same original ranges for the preview, the size limit and both insertion paths.
fn paste_targets(
    ed: &Editor,
    view: ViewId,
    entry: &KillEntry,
    replaces: bool,
) -> Result<PasteTargets, CmdError> {
    let v = ed.views.get(view).ok_or_else(prepared::changed)?;
    let text = ed.buffers.get(v.buffer).ok_or_else(prepared::changed)?.text();
    let (ranges, block_index) = if replaces && let Some(rows) = ops::block_rows(ed, view, DelSel::Yank) {
        (rows.pieces, Some(rows.primary))
    } else {
        let ranges = paste_ranges(text, &v.sels, replaces)
            .map(|range| rect::Piece { range, short: 0 })
            .collect();
        (ranges, None)
    };
    let bytes = entry.yank_len(ranges.len())?;
    let mut total = bytes;
    for piece in &ranges {
        if piece.short != 0 {
            total = total
                .checked_add(piece.short as usize)
                .filter(|&n| n <= MAX_REPEATED)
                .ok_or_else(paste_too_large)?;
        }
    }
    Ok(PasteTargets {
        ranges,
        block_index,
        bytes,
        total,
    })
}

/// Leave an oversized candidate selectable. Only acceptance reports a paste error.
pub fn preview_ranges(
    ed: &mut Editor,
    view: ViewId,
    buffer: BufferId,
    entry: &KillEntry,
) -> Result<Vec<rect::Piece>, CmdError> {
    if view::flushed_buffer_of(ed, view)? != buffer {
        return Ok(Vec::new());
    }
    Ok(paste_targets(ed, view, entry, true)
        .map(|targets| targets.ranges)
        .unwrap_or_default())
}

/// A point between CR and LF belongs before the whole break.
/// Resolve insertions before deleting any regions. A deletion can itself bring a CR and LF together.
fn paste_ranges<'a>(
    text: &'a Text,
    sels: &'a SelectionSet,
    replaces: bool,
) -> impl Iterator<Item = Range<Pos>> + 'a {
    let chars = CharCursor::new(text);
    let mut region_end = 0;
    sels.as_slice().iter().map(move |s| {
        if replaces && let Some(range) = ops::active_region(sels, s) {
            region_end = range.end;
            return range;
        }
        // A preceding region may already include the CR.
        let at = chars.snap(s.head).max(region_end);
        at..at
    })
}

fn insert_text(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    entry: &KillEntry,
    swap: bool,
    ranges: &[rect::Piece],
) -> CmdResult {
    let ed = cx.editor();
    let b = view::flushed_buffer_of(ed, inv.view)?;
    let primary = *ed.views[inv.view].sels.primary();
    ops::push_mark(ed, b, primary.mark, primary.head);
    let buffer = ed.buffers.get(b).ok_or_else(prepared::changed)?;
    let count = ranges.len();
    let prompt = matches!(buffer.kind, BufferKind::Prompt(_));
    let spans = entry.spans.clone().filter(|_| count == 1 && !prompt);
    let joined = OnceCell::new();
    yank_each(cx, inv, |s| {
        let text = entry.part_for(s.index(), count, &joined);
        let start = ranges[s.index()].range.start;
        s.replace(start..start, &text).map_err(edit_error)?;
        if let Some(runs) = &spans {
            let b = s.buffer();
            let mut tx = s.cx().edit(b).map_err(edit_error)?;
            restore_spans(&mut tx, start, runs)?;
        }
        let end = start + text.len();
        let (head, mark) = if swap { (start, end) } else { (end, start) };
        s.set_head(head);
        s.set_mark(Some(mark));
        Ok(())
    })
}

fn replaces_region(ed: &Editor, inv: &Invocation) -> bool {
    ed.reg
        .commands
        .get(inv.command)
        .is_some_and(|def| def.delsel == Some(DelSel::Yank))
}

fn restore_spans(tx: &mut TxRef<'_>, start: Pos, runs: &KilledSpans) -> CmdResult {
    for (range, props) in runs.iter() {
        let patch = SpanPatch {
            keys: keys_of(props),
            props: props.clone(),
        };
        tx.set_span(start + range.start..start + range.end, patch)
            .map_err(edit_error)?;
    }
    Ok(())
}

fn keys_of(props: &SpanProps) -> SpanKeys {
    let mut keys = SpanKeys::empty();
    keys.set(SpanKeys::READ_ONLY, props.read_only.is_some());
    keys.set(SpanKeys::INTANGIBLE, props.intangible.is_some());
    keys.set(SpanKeys::FACE, props.face.is_some());
    keys.set(SpanKeys::COLOR, props.color.is_some());
    keys.set(SpanKeys::KEYMAP, props.keymap.is_some());
    keys.set(SpanKeys::LOCAL_MAP, props.local_map.is_some());
    keys.set(SpanKeys::FIELD, props.field.is_some());
    keys.set(SpanKeys::DATA, props.data.is_some());
    keys
}

/// Prepare delete-selection and the rectangle together. A refusal, cancellation or
/// stale buffer must leave the selection and its text intact.
async fn insert_rectangle(core: &AsyncCx, inv: &Invocation, entry: KillEntry, swap: bool) -> CmdResult {
    let (text, base, indent, eol, primary, replace, cursors) = core.update(|cx| {
        let ed = cx.editor();
        let b = view::flushed_buffer_of(ed, inv.view)?;
        if b != inv.buffer {
            return Err(prepared::changed());
        }
        if let Some(refusal) = view::rows::refusal(ed, inv.view) {
            return Err(CmdError::user(refusal));
        }
        let indent = rect::Indent {
            tab_width: opt(ed, TAB_WIDTH, b, inv.view),
            tabs: opt(ed, INDENT_TABS, b, inv.view),
        };
        let buffer = ed.buffers.get(b).ok_or_else(prepared::changed)?;
        let sels = &ed.views[inv.view].sels;
        let replaces = sels.region.is_active() && replaces_region(ed, inv);
        Ok((
            buffer.text().clone(),
            buffer.version(),
            indent,
            buffer.form().text_eol().line_break(),
            *sels.primary(),
            replaces.then(|| sels.clone()),
            Cursors::of(&ed.views[inv.view]),
        ))
    })??;
    let large = replace.is_some()
        || rect::yank_on_pool(
            &text,
            primary.head,
            entry.parts.len(),
            entry.yank_len(1)?,
            indent.tab_width,
        );
    let build = move |cancel: &CancelToken| {
        let mut target = text.clone();
        let mut at = primary.head;
        let mut deletion = ChangeSet::empty(text.len());
        if let Some(sels) = replace {
            (deletion, at) = rect::clear_for_yank(&text, &sels, indent.tab_width, cancel)?;
            deletion.apply(&mut target);
        }
        let edit = rect::yank(&target, at, &entry.parts, indent, eol, cancel)?;
        cancel.check()?;
        let change = deletion.compose(&edit.change);
        Ok((
            PreparedChange::from_edits(&text, base, change),
            edit.head,
            edit.mark,
        ))
    };
    let (mut change, mut head, mut mark) = rect::prepare(core, inv, large, build).await?;
    core.update(|cx| {
        let ed = cx.editor();
        let b = inv.buffer;
        let mut primary = primary;
        let followed = follow_prefix(ed, inv, cursors, &mut change)?;
        if let Some((old, new)) = followed {
            primary = *ed.views[inv.view].sels.primary();
            head = head - old + new;
            mark = mark - old + new;
        }
        if let Some(error) = rect::refusal(ed, inv, &change)? {
            return Err(error);
        }
        let stayed = followed.is_some() || cursors.stayed(ed, inv);
        ops::push_mark(ed, b, primary.mark, primary.head);
        cx.edit(b)
            .map_err(edit_error)?
            .apply_prepared(change)
            .map_err(prepared::refused)?;
        if !stayed {
            return Ok(());
        }
        let (head, mark) = if swap { (mark, head) } else { (head, mark) };
        place_primary(cx.editor(), b, inv.view, head, mark);
        ops::deactivate(cx.editor(), inv.view);
        record_yank(cx.editor(), inv, true);
        Ok(())
    })?
}

#[derive(Debug)]
struct PastePlan {
    buffer: BufferId,
    base: Version,
    primary: Selection,
    /// Ranges refer to the original text, before padding short lines.
    ranges: Vec<rect::Piece>,
    /// Each insertion's own selection, even when the change joins touching ranges.
    placed: SelSnapshot,
    cursors: Cursors,
    spans: Option<KilledSpans>,
}

fn plan_paste(
    ed: &mut Editor,
    inv: &Invocation,
    entry: &KillEntry,
    swap: bool,
    targets: PasteTargets,
) -> Result<PastePlan, CmdError> {
    let b = inv.buffer;
    let view = &ed.views[inv.view];
    let buffer = ed.buffers.get(b).ok_or_else(prepared::changed)?;
    let PasteTargets {
        ranges,
        block_index,
        bytes,
        ..
    } = targets;
    let count = ranges.len();
    let mut primary = *view.sels.primary();
    let (base, prompt) = (buffer.version(), matches!(buffer.kind, BufferKind::Prompt(_)));
    let (index, region, rect) = match block_index {
        Some(index) => {
            let range = &ranges[index].range;
            primary.mark = Some(if primary.head == range.end {
                range.start
            } else {
                range.end
            });
            (index, RegionState::Inactive, false)
        }
        None => (view.sels.primary_index(), view.sels.region, view.sels.rect),
    };
    let mut placed = Vec::with_capacity(count);
    let (mut before, mut after) = (0, 0);
    for (i, piece) in ranges.iter().enumerate() {
        inv.cancel.check()?;
        readonly::check(ed, b, &piece.range).map_err(edit_error)?;
        let start = after + (piece.range.start - before) + piece.short as usize;
        let len = if entry.parts.len() == count {
            entry.parts[i].len()
        } else {
            bytes / count
        };
        let end = start + len;
        let (head, mark) = if swap { (start, end) } else { (end, start) };
        placed.push(Selection {
            head,
            mark: Some(mark),
            goal: None,
        });
        before = piece.range.end;
        after = end;
    }
    Ok(PastePlan {
        buffer: b,
        base,
        primary,
        ranges,
        placed: SelSnapshot {
            sels: placed.into(),
            primary: index,
            region,
            rect,
        },
        cursors: Cursors::of(&ed.views[inv.view]),
        spans: entry.spans.clone().filter(|_| count == 1 && !prompt),
    })
}

fn paste_change(len: usize, ranges: &[rect::Piece], entry: &KillEntry) -> ChangeSet {
    let joined = OnceCell::new();
    let mut builder = ChangeSet::builder(len);
    for (i, piece) in ranges.iter().enumerate() {
        let text = entry.part_for(i, ranges.len(), &joined);
        if piece.short > 0 {
            builder.insert(piece.range.start, &" ".repeat(piece.short as usize));
        }
        builder.replace_shared(piece.range.clone(), &text);
    }
    builder.build()
}

/// Keep the worker's edited tail and the live prefix. Rope slices share the large, unchanged pieces.
fn follow_prefix(
    ed: &mut Editor,
    inv: &Invocation,
    cursors: Cursors,
    prepared: &mut PreparedChange,
) -> Result<Option<(Pos, Pos)>, CmdError> {
    ed.flush(inv.buffer);
    let buffer = ed.buffers.get(inv.buffer).ok_or_else(prepared::changed)?;
    if prepared.base == buffer.version() {
        return Ok(None);
    }
    let view = ed.views.get(inv.view).ok_or_else(prepared::changed)?;
    if view.buffer != inv.buffer || !cursors.at_destination(view, buffer, prepared.base) {
        return Err(prepared::changed());
    }
    let new = buffer
        .ext
        .get::<ProtectedPrefix>()
        .ok_or_else(prepared::changed)?
        .end;
    let tail = buffer.text().len() - new;
    let old = prepared
        .changes
        .len_before()
        .checked_sub(tail)
        .ok_or_else(prepared::changed)?;
    if prepared.changes.edits().first().is_none_or(|e| e.at.start < old) {
        return Err(prepared::changed());
    }
    let shift = |cs: &ChangeSet| {
        let mut builder = ChangeSet::builder(cs.len_before() - old + new);
        for edit in cs.edits() {
            builder.replace_shared(edit.at.start - old + new..edit.at.end - old + new, &edit.text);
        }
        builder.build()
    };
    let prefix = Text::from_rope(buffer.text().rope().byte_slice(..new).into());
    let result = Text::from_rope(prepared.result.rope().byte_slice(old..).into());
    prepared.result = prefix.appended(&result);
    prepared.changes = shift(&prepared.changes);
    prepared.inverse = shift(&prepared.inverse);
    prepared.base = buffer.version();
    Ok(Some((old, new)))
}

fn place_paste(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    plan: &mut PastePlan,
    mut prepared: PreparedChange,
) -> CmdResult {
    let b = plan.buffer;
    let ed = cx.editor();
    let followed = follow_prefix(ed, inv, plan.cursors, &mut prepared)?;
    if let Some((old, new)) = followed {
        plan.primary = *ed.views[inv.view].sels.primary();
        for sel in Arc::make_mut(&mut plan.placed.sels) {
            sel.head = sel.head - old + new;
            sel.mark = sel.mark.map(|p| p - old + new);
        }
    }
    let stayed = followed.is_some() || plan.cursors.stayed(ed, inv);
    // Check the joined text and the snapshot before saving the old mark.
    check_prepared(cx.editor(), b, &prepared).map_err(prepared::refused)?;
    ops::push_mark(cx.editor(), b, plan.primary.mark, plan.primary.head);
    let mut tx = cx.edit(b).map_err(edit_error)?;
    tx.apply_prepared(prepared).map_err(prepared::refused)?;
    finish_paste(cx, inv, plan, stayed)
}

fn finish_paste(cx: &mut Cx<'_>, inv: &Invocation, plan: &PastePlan, stayed: bool) -> CmdResult {
    let b = plan.buffer;
    if let Some(runs) = &plan.spans
        && let Some(range) = plan.placed.sels.first().and_then(Selection::range)
    {
        let mut tx = cx.edit(b).map_err(edit_error)?;
        restore_spans(&mut tx, range.start, runs)?;
    }
    let ed = cx.editor();
    ed.flush(b);
    if !stayed {
        return Ok(());
    }
    ed.views[inv.view].sels.restore(&plan.placed);
    record_yank(ed, inv, false);
    Ok(())
}

/// Replace the last linear yank at each selection, preserving its orientation.
pub fn yank_pop(cx: &mut Cx<'_>, inv: &Invocation, n: i64) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let placed = previous_yank(ed, inv).ok_or_else(|| CmdError::user("Previous command was not a yank"))?;
    if placed.rect {
        return Err(CmdError::user("A rectangle yank cannot be cycled"));
    }
    let count = selection_count(ed, inv.view);
    let previous = ed.kill.yank;
    let entry = ed
        .kill
        .rotate(n)
        .ok_or_else(|| CmdError::user("Kill ring is empty"))?;
    if let Err(err) = entry.yank_len(count) {
        ed.kill.yank = previous;
        return Err(err);
    }
    let mut entry = entry.clone();
    if ed.buffers.get(inv.buffer).is_some_and(|b| b.form().cr_only()) {
        entry.normalize_cr();
    }
    let joined = OnceCell::new();
    yank_each(cx, inv, |s| {
        let sel = s.selection();
        let range = sel.range().unwrap_or(sel.head..sel.head);
        let forward = sel.mark.is_none_or(|m| m <= sel.head);
        let text = entry.part_for(s.index(), count, &joined);
        s.replace(range.clone(), &text).map_err(edit_error)?;
        let (start, end) = (range.start, range.start + text.len());
        let (head, mark) = if forward { (end, start) } else { (start, end) };
        s.set_head(head);
        s.set_mark(Some(mark));
        Ok(())
    })
}

fn killed_spans(ed: &mut Editor, b: BufferId, range: &Range<Pos>) -> Option<KilledSpans> {
    ed.flush(b);
    let runs = ed
        .buffers
        .get_mut(b)?
        .derived()
        .spans
        .extract(range.clone(), YANK_EXCLUDED);
    let runs: Vec<_> = runs
        .into_iter()
        .filter(|(_, props)| !keys_of(props).is_empty())
        .collect();
    (!runs.is_empty()).then(|| Arc::from(runs))
}

fn selection_count(ed: &Editor, view: ViewId) -> usize {
    ed.views.get(view).map_or(0, |v| v.sels.len())
}

fn text_of(ed: &Editor, b: BufferId) -> Result<ned_text::Text, CmdError> {
    ed.buffers
        .get(b)
        .map(|buffer| buffer.text().clone())
        .ok_or_else(|| CmdError::user("No such buffer"))
}

fn edit_error(err: EditError) -> CmdError {
    CmdError::user(err.to_string())
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touching_parts_are_compared_in_their_final_shape() {
        let mut ring = KillRing::default();
        let pair = KillEntry {
            parts: smallvec::smallvec![Arc::from("a"), Arc::from("b")],
            ..Default::default()
        };
        ring.push(pair.clone());
        let touching = [0..1, 1..2];
        assert!(!ring.record(pair.clone(), false, false, &touching));
        assert_eq!(ring.len(), 2);
        assert_eq!(&*ring.current().unwrap().joined(), "ab");
        assert_eq!(ring.get(1).unwrap().parts, pair.parts);
        assert!(!ring.record(pair.clone(), true, false, &touching));
        assert_eq!(
            ring.len(),
            2,
            "a different part count starts a fresh, duplicate kill"
        );
        ring.push(pair.clone());
        assert!(ring.record(pair, true, false, &touching));
        assert_eq!(&*ring.current().unwrap().joined(), "aabb");
    }

    #[test]
    fn a_missed_final_cursor_contributes_only_its_previous_cut() {
        let mut ring = KillRing::default();
        let words = KillEntry {
            parts: smallvec::smallvec![Arc::from("one"), Arc::from("two")],
            ..Default::default()
        };
        assert!(!ring.record(words.clone(), false, false, &[0..3, 4..7, 8..8]));
        assert_eq!(ring.current().unwrap().parts, words.parts);
        assert!(!ring.record(words, false, false, &[0..3, 4..7]));
        assert!(ring.record(KillEntry::text("\n"), true, false, &[0..1, 1..1]));
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.current().unwrap().parts.len(), 1);
        assert_eq!(&*ring.current().unwrap().joined(), "one\ntwo");
    }

    #[test]
    fn repeated_pastes_count_separators_and_check_for_overflow() {
        let entry = KillEntry {
            parts: smallvec::smallvec![Arc::from("a"), Arc::from("bc")],
            ..Default::default()
        };
        assert_eq!(entry.yank_len(2).unwrap(), 3);
        let joined = OnceCell::new();
        assert_eq!(&*entry.part_for(1, 2, &joined), "bc");
        assert!(joined.get().is_none());
        assert_eq!(entry.yank_len(MAX_REPEATED / 4).unwrap(), MAX_REPEATED);
        assert!(entry.yank_len(MAX_REPEATED / 4 + 1).is_err());
        assert!(entry.yank_len(usize::MAX).is_err());
    }

    #[test]
    fn a_cr_paste_places_the_cursor_after_logical_breaks() {
        for size in [1, PASTE_ON_POOL] {
            let t = crate::server::tests::TestCore::new();
            let inv = yank_invocation(&t);
            t.update(|cx| {
                let buffer = cx.editor().buffers.get_mut(inv.buffer).unwrap();
                buffer.set_meta(ned_text::TextMeta {
                    eol: ned_text::Eol::Cr,
                    ..Default::default()
                });
            });
            let body = "X".repeat(size);
            let entry = KillEntry::text(format!("{body}\r\n"));
            tokio::task::LocalSet::new()
                .block_on(&t.rt, insert_entry(&t.core, &inv, entry, false))
                .unwrap();
            t.read(|ed| {
                assert_eq!(
                    text_of(ed, inv.buffer).unwrap().rope().to_string(),
                    format!("a{body}\nbc\ndef")
                );
                assert_eq!(ed.views[inv.view].sels.primary().head, size + 2);
            });
        }
    }

    #[test]
    fn yanking_into_a_block_distributes_the_parts_at_both_sizes() {
        for size in [1, PASTE_ON_POOL] {
            let t = crate::server::tests::TestCore::new();
            let inv = yank_invocation(&t);
            t.update(|cx| {
                let s = &mut cx.editor().views[inv.view].sels;
                s.update(|_, p| {
                    p.mark = Some(1);
                    p.head = 6;
                });
                s.set_region(ned_text::RegionState::Active);
                s.set_rect(true);
            });
            let x = "x".repeat(size);
            let entry = KillEntry {
                parts: smallvec::smallvec![Arc::from(x.as_str()), Arc::from("y")],
                ..Default::default()
            };
            tokio::task::LocalSet::new()
                .block_on(&t.rt, insert_entry(&t.core, &inv, entry, false))
                .unwrap();
            assert_eq!(
                t.read(|ed| {
                    let text = ed.buffers.get(inv.buffer).unwrap().text();
                    text.slice(0..text.len()).to_string()
                }),
                format!("a{x}c\ndyf")
            );
        }
    }

    #[test]
    fn a_paste_uses_the_previewed_rows_of_both_blocks_at_either_size() {
        for size in [1, PASTE_ON_POOL + 1] {
            let t = crate::server::tests::TestCore::new();
            let inv = yank_invocation(&t);
            let part = "Q".repeat(size);
            let entry = KillEntry::text(part.as_str());
            t.update(|cx| {
                let ed = cx.editor();
                let rows = [0, 4].map(|head| Selection {
                    head,
                    mark: Some(head + 1),
                    goal: None,
                });
                ed.views[inv.view]
                    .sels
                    .assign(&rows, 1, RegionState::Active, true);
                let preview = preview_ranges(ed, inv.view, inv.buffer, &entry).unwrap();
                assert_eq!(
                    preview.iter().map(|p| p.range.clone()).collect::<Vec<_>>(),
                    [0..1, 4..5]
                );
            });
            tokio::task::LocalSet::new()
                .block_on(&t.rt, insert_entry(&t.core, &inv, entry, false))
                .unwrap();
            t.read(|ed| {
                assert_eq!(
                    text_of(ed, inv.buffer).unwrap().rope().to_string(),
                    format!("{part}bc\n{part}ef")
                );
                assert_eq!(ed.views[inv.view].sels.primary_index(), 1);
            });
        }
    }

    fn yank_invocation(t: &crate::server::tests::TestCore) -> Invocation {
        use crate::command::{CommandDef, Handler};
        t.update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("test");
            let command = Registrar::new(ed, unit, crate::registry::OwnerClass::User)
                .command(CommandDef {
                    delsel: Some(DelSel::Yank),
                    ..CommandDef::anywhere(
                        "test.yank",
                        "Yank.",
                        Handler::Async(|core, inv, _| Box::pin(async move { yank(&core, &inv).await })),
                    )
                    .with_flags(CmdFlags::YANK)
                })
                .unwrap();
            let inv = ed.test_invocation(command);
            cx.edit(inv.buffer).unwrap().insert(0, "abc\ndef").unwrap();
            crate::edit::commit::commit_buffer(cx, inv.buffer);
            cx.editor().views[inv.view].sels = ned_text::SelectionSet::new(1);
            inv
        })
    }

    #[test]
    fn a_paste_stays_active_from_gate_expiry_through_insertion() {
        use crate::command::dispatch::{ResolvedCall, dispatch};
        let t = crate::server::tests::TestCore::new();
        let mut inv = yank_invocation(&t);
        let mut call = t.update(|cx| {
            let ed = cx.editor();
            ed.kill.push(KillEntry::text("x".repeat(PASTE_ON_POOL + 1)));
            ed.kill.push(KillEntry::text("short"));
            ResolvedCall::mouse(ed, "test.yank", None, inv.frame, inv.view).unwrap()
        });
        call.prefix = Some(Prefix::Number(2));
        let held = t.hold(Prio::Interactive);
        let local = tokio::task::LocalSet::new();
        local.block_on(&t.rt, async { dispatch(&t.core, call) });
        let rt = t.core.runtime();
        let gate = &rt.gate;
        let late = t.core.services().clock.now() + std::time::Duration::from_secs(2);
        gate.background(gate.expired(late)[0].0);
        assert!(gate.open());
        assert!(t.read(|ed| ed.kill.inserted.is_none()));
        assert!(t.update(|cx| yank_active(cx, inv.view)));
        drop(held);
        local.block_on(&t.rt, async {
            while rt.tasks.len() != 0 {
                rt.wake.woken().await;
            }
        });
        assert!(gate.is_idle());
        assert!(t.update(|cx| yank_active(cx, inv.view)));
        inv.last = Some(inv.command);
        t.update(|cx| yank_pop(cx, &inv, 1)).unwrap();
        assert_eq!(
            t.read(|ed| text_of(ed, inv.buffer)).unwrap(),
            Text::from("ashortbc\ndef")
        );
    }

    #[test]
    fn an_oversized_rectangle_leaves_the_mark_ring_alone() {
        if usize::BITS <= u32::BITS {
            return;
        }
        let t = crate::server::tests::TestCore::new();
        let mut inv = yank_invocation(&t);
        inv.buffer = t.update(|cx| {
            let ed = cx.editor();
            let text = crate::edit::open_tx::tests::near_limit();
            let b = ed.create_buffer(crate::buffer::BufferSpec::scratch("large").with_text(text));
            ed.show_buffer(inv.view, b);
            ed.views[inv.view].sels.update(|_, s| s.mark = Some(1));
            b
        });
        let mut entry = KillEntry::text("é");
        entry.rect = true;
        let err = tokio::task::LocalSet::new()
            .block_on(&t.rt, insert_entry(&t.core, &inv, entry, false))
            .unwrap_err();
        assert_eq!(err.to_string(), EditError::TooLarge.to_string());
        assert!(t.read(|ed| ed.buffers.get(inv.buffer).unwrap().marks.is_empty()));
    }

    #[test]
    fn a_paste_without_an_insertion_leaves_no_text_to_cycle() {
        let t = crate::server::tests::TestCore::new();
        let inv = yank_invocation(&t);
        t.update(|cx| {
            let ring = &mut cx.editor().kill;
            ring.push(KillEntry::text("older"));
            ring.push(KillEntry::text("newest"));
        });
        for outcome in [Ok(()), Err(CmdError::Cancelled)] {
            tokio::task::LocalSet::new()
                .block_on(&t.rt, yank(&t.core, &inv))
                .unwrap();
            let mut next = t.update(|cx| cx.editor().test_invocation(inv.command));
            next.last = Some(inv.command);
            assert!(t.read(|ed| follows_yank(ed, &next)));
            t.update(|cx| cx.editor().kill.finish_paste(&next, &outcome));
            assert!(!t.read(|ed| follows_yank(ed, &next)));
        }
    }

    #[test]
    fn cycling_a_rectangular_yank_preserves_the_intervening_text() {
        let t = crate::server::tests::TestCore::new();
        let mut inv = yank_invocation(&t);
        t.update(|cx| {
            let ring = &mut cx.editor().kill;
            ring.push(KillEntry::text("old"));
            ring.push(KillEntry {
                parts: smallvec::smallvec![Arc::from("x"), Arc::from("y")],
                rect: true,
                ..Default::default()
            });
        });
        tokio::task::LocalSet::new()
            .block_on(&t.rt, yank(&t.core, &inv))
            .unwrap();
        inv.last = Some(inv.command);
        assert!(t.update(|cx| yank_pop(cx, &inv, 1)).is_err());
        assert_eq!(
            t.read(|ed| {
                let text = ed.buffers.get(inv.buffer).unwrap().text();
                text.slice(0..text.len()).to_string()
            }),
            "axbc\ndyef"
        );
    }
}
