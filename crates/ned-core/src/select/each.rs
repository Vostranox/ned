// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Visit selections last to first. Points still within reach of edits wait in a heap.
//! Once edits can only shift a point, it shares the cumulative offset. A failed body
//! rolls back its own edits. Quit and cancellation interrupt the entire visit.

use std::cell::RefCell;
use std::collections::BinaryHeap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, Pos, Version, ViewId};
use ned_text::{SelSnapshot, Selection, SelectionSet};
use smallvec::SmallVec;

use super::ops;
use crate::command::args::{ArgSpec, ArgValue, cancellable};
use crate::command::def::{CmdError, CmdResult, DelSel};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::edit::commit;
use crate::edit::open_tx::{Checkpoint, EditError};
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};
use crate::value::{ScriptFn, Value};

pub const MANY_SELECTIONS: usize = 10_000;

pub const OVERLAP: &str = "its edit overlaps another cursor's";

pub struct SelCx<'a, 'b> {
    cx: &'a mut Cx<'b>,
    buffer: BufferId,
    view: ViewId,
    index: usize,
    last_edit: Option<usize>,
    selection: Selection,
    edits: BodyEdits,
}

/// Map points through primitive edits in order. Merging touching edits into one
/// replacement would move points at their shared boundary.
#[derive(Clone, Debug, Default)]
struct BodyEdits {
    steps: SmallVec<[(Range<Pos>, usize); 2]>,
    window: Option<Window>,
}

/// The text a body changed: `lo..before` in the text before the body is `lo..now` after its edits so far.
#[derive(Clone, Copy, Debug)]
struct Window {
    lo: Pos,
    before: Pos,
    now: Pos,
}

impl BodyEdits {
    fn push(&mut self, r: Range<Pos>, inserted: usize) {
        self.window = Some(match self.window {
            None => Window {
                lo: r.start,
                before: r.end,
                now: r.start + inserted,
            },
            Some(w) => Window {
                lo: w.lo.min(r.start),
                // Beyond the window, undo the body's length change to recover the original end.
                before: if r.end > w.now {
                    w.before + (r.end - w.now)
                } else {
                    w.before
                },
                now: w.now.max(r.end) + inserted - r.len(),
            },
        });
        self.steps.push((r, inserted));
    }

    fn map(&self, p: Pos) -> Pos {
        self.steps
            .iter()
            .fold(p, |p, (r, inserted)| map_edit(r, *inserted, p))
    }

    /// Original range before the body ran and net length change.
    fn changed(&self) -> Option<(Range<Pos>, isize)> {
        self.window
            .map(|w| (w.lo..w.before, to_isize(w.now) - to_isize(w.before)))
    }
}

/// Match `Assoc::Before` even at the far end of a replacement.
fn map_edit(r: &Range<Pos>, inserted: usize, p: Pos) -> Pos {
    if p < r.start {
        p
    } else if p <= r.end {
        r.start
    } else {
        p - r.len() + inserted
    }
}

impl<'b> SelCx<'_, 'b> {
    pub fn selection(&self) -> Selection {
        self.selection
    }

    pub fn index(&self) -> usize {
        self.index
    }

    /// The most recent cursor in this visit whose edit was accepted.
    /// Skipped cursors and edits rolled back for overlap do not count.
    pub fn last_edit_index(&self) -> Option<usize> {
        self.last_edit
    }

    pub fn buffer(&self) -> BufferId {
        self.buffer
    }

    pub fn view(&self) -> ViewId {
        self.view
    }

    /// The context for reads. Reads of derived positions need a flush first (see [`Editor::flush_for`]).
    /// Edits go through the methods of this handle, which keep the selections in place.
    pub fn cx(&mut self) -> &mut Cx<'b> {
        self.cx
    }

    /// Inserts `text` at the head; the head moves after it, a mark after the head moves with the text.
    pub fn insert(&mut self, text: &str) -> Result<(), EditError> {
        let at = self.selection.head;
        self.replace(at..at, text)?;
        self.selection.head = at + text.len();
        Ok(())
    }

    pub fn delete(&mut self, r: Range<Pos>) -> Result<Arc<str>, EditError> {
        let removed = self.cx.edit(self.buffer)?.delete(r.clone())?;
        self.track(r, 0);
        Ok(removed)
    }

    pub fn replace(&mut self, r: Range<Pos>, text: &str) -> Result<(), EditError> {
        self.cx.edit(self.buffer)?.replace(r.clone(), text)?;
        self.track(r, text.len());
        Ok(())
    }

    pub fn set_head(&mut self, p: Pos) {
        self.selection.head = p;
    }

    pub fn set_mark(&mut self, m: Option<Pos>) {
        self.selection.mark = m;
    }

    fn track(&mut self, r: Range<Pos>, inserted: usize) {
        if r.is_empty() && inserted == 0 {
            return;
        }
        self.selection.head = map_edit(&r, inserted, self.selection.head);
        self.selection.mark = self.selection.mark.map(|m| map_edit(&r, inserted, m));
        self.edits.push(r, inserted);
    }
}

type PerSelection<T> = SmallVec<[T; 1]>;

/// A tracked position: selection `i`'s head is point `2 i`, its mark point `2 i + 1`.
type Point = u32;

fn point(i: usize, which: usize) -> Point {
    u32::try_from(2 * i + which).unwrap_or(u32::MAX)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Track {
    /// It waits in the heap under this ticket: no body has edited at or before it since.
    Waiting(u32),
    /// Every body since shifted it: it is at the stored position plus `delta - offset`.
    Shifted(isize),
}

#[derive(Debug)]
struct Visit {
    buffer: BufferId,
    view: ViewId,
    sels: PerSelection<Selection>,
    tracks: PerSelection<[Track; 2]>,
    /// Ignore a heap entry once its ticket no longer matches the point's.
    waiting: BinaryHeap<(Pos, Point, u32)>,
    ticket: u32,
    delta: isize,
    /// No body may edit past this: the lowest edit and occupied range of the visited selections. Every
    /// later body's edits end at or before it, so a point past it can only shift.
    floor: Pos,
    last_edit: Option<usize>,
    remaining: usize,
    primary: usize,
    shown: bool,
    delsel: Option<DelSel>,
    superseded: PerSelection<bool>,
    failed: Vec<(usize, CmdError)>,
    aside: Option<SelectionSet>,
}

impl Visit {
    fn start(cx: &mut Cx<'_>, inv: &Invocation, one_update: bool, delsel: Option<DelSel>) -> Option<Visit> {
        let ed = cx.editor();
        let buffer = ed.views.get(inv.view)?.buffer;
        ed.flush(buffer);
        let view = ed.views.get(inv.view)?;
        let sels: PerSelection<Selection> = view.sels.as_slice().iter().copied().collect();
        let (shown, primary) = (view.sels.region.is_active(), view.sels.primary_index());
        let floor = ed.buffers.get(buffer).map_or(0, |b| b.text().len());
        let count = sels.len();
        let superseded = if shown && count > 1 && delsel == Some(DelSel::Supersede) {
            sels.iter().map(|s| s.mark.is_some_and(|m| m != s.head)).collect()
        } else {
            PerSelection::new()
        };
        let mut visit = Visit {
            buffer,
            view: inv.view,
            tracks: smallvec::smallvec![[Track::Shifted(0); 2]; count],
            sels,
            waiting: BinaryHeap::new(),
            ticket: 0,
            delta: 0,
            floor,
            last_edit: None,
            remaining: count,
            primary,
            shown,
            delsel,
            superseded,
            failed: Vec::new(),
            aside: None,
        };
        visit.wait_all();
        if count > 1 && (one_update || cx.runtime().segment.get().is_some()) {
            visit.aside = set_aside(cx, buffer, inv.view);
        }
        Some(visit)
    }

    fn len(&self) -> usize {
        self.sels.len()
    }

    /// The last selection runs first and never needs to wait.
    fn wait_all(&mut self) {
        let Some(last) = self.sels.len().checked_sub(1).filter(|last| *last > 0) else {
            return;
        };
        let mut entries = Vec::with_capacity(2 * last);
        for i in 0..last {
            let s = self.sels[i];
            for (which, at) in [Some(s.head), s.mark].into_iter().enumerate() {
                if let Some(at) = at {
                    let ticket = self.next_ticket();
                    self.tracks[i][which] = Track::Waiting(ticket);
                    entries.push((at, point(i, which), ticket));
                }
            }
        }
        self.waiting = BinaryHeap::from(entries);
    }

    fn next_ticket(&mut self) -> u32 {
        self.ticket = self.ticket.wrapping_add(1);
        self.ticket
    }

    fn position(&self, stored: Pos, track: Track) -> Pos {
        match track {
            Track::Waiting(_) => stored,
            Track::Shifted(offset) => shift(stored, self.delta - offset),
        }
    }

    fn now(&self, i: usize) -> Selection {
        let (s, [head, mark]) = (self.sels[i], self.tracks[i]);
        Selection {
            head: self.position(s.head, head),
            mark: s.mark.map(|m| self.position(m, mark)),
            goal: s.goal,
        }
    }

    fn take(&mut self, i: usize) -> Option<Selection> {
        let s = self.now(i);
        self.sels[i] = s;
        self.tracks[i] = [Track::Shifted(self.delta); 2];
        self.remaining = i;
        // Another cursor may already have deleted this entire selection.
        // Do not fall through to deleting a character or word beside it.
        if s.mark == Some(s.head) && self.superseded.get(i) == Some(&true) {
            self.settle(i, s, None);
            return None;
        }
        Some(s)
    }

    fn accept(&mut self, i: usize, sel: Selection, edits: &BodyEdits) -> Result<(), CmdError> {
        let Some((changed, change)) = edits.changed() else {
            self.settle(i, sel, None);
            return Ok(());
        };
        if changed.end > self.floor {
            return Err(CmdError::user(OVERLAP));
        }
        self.last_edit = Some(i);
        let reached = self.pass(&changed, edits);
        self.delta += change;
        self.settle(i, sel, Some(changed.start));
        for (p, at) in reached {
            self.place(p, at);
        }
        Ok(())
    }

    /// Points past the edit can share the offset. Return those touched for individual placement.
    fn pass(&mut self, changed: &Range<Pos>, edits: &BodyEdits) -> SmallVec<[(Point, Pos); 4]> {
        let mut reached = SmallVec::new();
        while let Some(&(at, p, ticket)) = self.waiting.peek() {
            if at < changed.start {
                break;
            }
            self.waiting.pop();
            let (i, which) = split(p);
            if self.tracks[i][which] != Track::Waiting(ticket) {
                continue;
            }
            if at > changed.end {
                self.tracks[i][which] = Track::Shifted(self.delta);
            } else {
                reached.push((p, edits.map(at)));
            }
        }
        reached
    }

    /// An inactive mark can lie left of the floor and still be reached by later edits.
    fn settle(&mut self, i: usize, sel: Selection, lowest: Option<Pos>) {
        let extent = match sel.range() {
            Some(r) if self.shown => r.start,
            _ => sel.head,
        };
        self.floor = self.floor.min(extent).min(lowest.unwrap_or(Pos::MAX));
        self.sels[i].goal = sel.goal;
        self.sels[i].mark = sel.mark;
        self.place(point(i, 0), sel.head);
        if let Some(mark) = sel.mark {
            self.place(point(i, 1), mark);
        }
    }

    /// At the floor, a visited selection shifts with the text on the right. An unvisited
    /// selection at the same byte stays to the left of any text inserted there.
    fn place(&mut self, p: Point, at: Pos) {
        let (i, which) = split(p);
        if which == 0 {
            self.sels[i].head = at;
        } else {
            self.sels[i].mark = Some(at);
        }
        let visited_edge = at == self.floor && i >= self.remaining;
        self.tracks[i][which] = if at > self.floor || visited_edge || self.remaining == 0 {
            Track::Shifted(self.delta)
        } else {
            let ticket = self.next_ticket();
            self.waiting.push((at, p, ticket));
            Track::Waiting(ticket)
        };
    }

    fn fail(&mut self, i: usize, err: CmdError) {
        let sel = self.sels[i];
        self.settle(i, sel, None);
        self.failed.push((i, err));
    }

    fn finish(&self) -> PerSelection<Selection> {
        (0..self.sels.len()).map(|i| self.now(i)).collect()
    }
}

fn split(p: Point) -> (usize, usize) {
    let p = usize::try_from(p).unwrap_or(usize::MAX);
    (p / 2, p % 2)
}

/// Open the transaction before swapping in a placeholder so undo and rollback keep
/// the full set while flushes only map one cursor.
fn set_aside(cx: &mut Cx<'_>, buffer: BufferId, view: ViewId) -> Option<SelectionSet> {
    cx.edit(buffer).ok()?;
    let sels = &mut cx.editor().views.get_mut(view)?.sels;
    let mut one = SelectionSet::new(sels.primary().head);
    one.set(0, *sels.primary());
    // A body can change the region state through the placeholder.
    one.region = sels.region;
    one.rect = sels.rect;
    Some(std::mem::replace(sels, one))
}

fn shift(p: Pos, by: isize) -> Pos {
    p.saturating_add_signed(by)
}

fn to_isize(n: usize) -> isize {
    isize::try_from(n).unwrap_or(isize::MAX)
}

/// Ordinary body errors fail the command only if every selection fails.
pub fn run_each(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    body: impl FnMut(&mut SelCx<'_, '_>) -> CmdResult,
) -> CmdResult {
    let visited = visit_each(cx, inv, body)?;
    report(cx, visited)
}

/// A command that activates the region must not expose old, inactive marks
/// at cursors where it failed to find a new selection.
pub fn run_each_selecting(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    body: impl FnMut(&mut SelCx<'_, '_>) -> CmdResult,
) -> CmdResult {
    let visited = visit(cx, inv, None, true, body)?;
    report(cx, visited)
}

/// Use ordinary replacement when the command normally wraps its selections.
pub fn run_each_replacing(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    body: impl FnMut(&mut SelCx<'_, '_>) -> CmdResult,
) -> CmdResult {
    let block = ops::block_to_cursors(cx, inv, DelSel::Replace)?;
    let visited = visit_block(cx, inv, block, Some(DelSel::Replace), body)?;
    report(cx, visited)
}

pub(crate) struct Visited {
    pub(crate) failed: Vec<(usize, CmdError)>,
    pub(crate) total: usize,
}

/// Apply delete-selection once before a handler that runs on the whole set.
pub fn delete_selections(cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
    run_each(cx, inv, |_| Ok(()))
}

/// [`run_each`] without the report: the caller learns which bodies failed (a kill drops their parts).
/// Writes back the selections even when an interrupt cuts the visit short.
pub(crate) fn visit_each(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    body: impl FnMut(&mut SelCx<'_, '_>) -> CmdResult,
) -> Result<Visited, CmdError> {
    let (block, delsel) = first_edit_of_block(cx, inv)?;
    visit_block(cx, inv, block, delsel, body)
}

fn visit_block(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    block: ops::Block,
    delsel: Option<DelSel>,
    mut body: impl FnMut(&mut SelCx<'_, '_>) -> CmdResult,
) -> Result<Visited, CmdError> {
    if let ops::Block::Replace(edits) = block {
        return visit_ranges(cx, inv, None, |s| {
            let edit = edits[s.index()];
            if delete_row(s, edit, delsel).map_err(|err| CmdError::user(err.to_string()))? {
                body(s)?;
            }
            Ok(())
        });
    }
    if block == ops::Block::Deleted {
        return Ok(Visited {
            failed: Vec::new(),
            total: cx.editor().views.get(inv.view).map_or(1, |v| v.sels.len()),
        });
    }
    visit_ranges(cx, inv, delsel, body)
}

/// Keep the unselected columns of split tabs inside the row's insertion checkpoint.
fn delete_row(
    s: &mut SelCx<'_, '_>,
    retained: Option<(usize, usize)>,
    delsel: Option<DelSel>,
) -> Result<bool, EditError> {
    let Some((left, right)) = retained else {
        return Ok(true);
    };
    let run = delsel != Some(DelSel::Supersede);
    let Some(range) = s.selection().range() else {
        return Ok(run);
    };
    if left + right == 0 {
        ops::delete_selection(s, DelSel::Replace, true)?;
        return Ok(run);
    }
    let at = range.start + left;
    s.replace(range, &" ".repeat(left + right))?;
    s.set_head(at);
    s.set_mark(Some(at));
    Ok(run)
}

/// A kill supplies its own ranges, so it bypasses both rectangle and linear delete-selection.
pub(crate) fn visit_ranges(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    delsel: Option<DelSel>,
    body: impl FnMut(&mut SelCx<'_, '_>) -> CmdResult,
) -> Result<Visited, CmdError> {
    visit(cx, inv, delsel, false, body)
}

fn visit(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    delsel: Option<DelSel>,
    selecting: bool,
    mut body: impl FnMut(&mut SelCx<'_, '_>) -> CmdResult,
) -> Result<Visited, CmdError> {
    if selecting && crate::view::buffer_of(cx.editor(), inv.view)? != inv.buffer {
        return Err(crate::edit::prepared::changed());
    }
    let Some(mut visit) = Visit::start(cx, inv, true, delsel) else {
        return Err(CmdError::user(crate::view::WINDOW_CLOSED));
    };
    let outcome = visit_all(cx, inv, &mut visit, &mut body);
    // Selection indexes are stable until write_back normalizes the set.
    // If every cursor failed the region stays inactive and keeps its marks.
    if selecting && !visit.shown && outcome.is_ok() && visit.failed.len() < visit.len() {
        for &(i, _) in &visit.failed {
            visit.sels[i].mark = None;
        }
    }
    write_back(cx, &mut visit);
    outcome?;
    Ok(Visited {
        total: visit.sels.len(),
        failed: visit.failed,
    })
}

fn first_edit_of_block(cx: &mut Cx<'_>, inv: &Invocation) -> Result<(ops::Block, Option<DelSel>), CmdError> {
    let delsel = cx
        .editor()
        .reg
        .commands
        .get(inv.command)
        .and_then(|def| def.delsel);
    let block = match delsel {
        Some(delsel) => ops::block_to_cursors(cx, inv, delsel)?,
        None => ops::Block::None,
    };
    Ok((block, delsel))
}

fn visit_all(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    visit: &mut Visit,
    body: &mut impl FnMut(&mut SelCx<'_, '_>) -> CmdResult,
) -> CmdResult {
    for i in (0..visit.len()).rev() {
        inv.cancel.check()?;
        let Some(selection) = visit.take(i) else {
            continue;
        };
        let checkpoint = checkpoint(cx, visit.buffer);
        let mut scx = SelCx {
            cx: &mut *cx,
            buffer: visit.buffer,
            view: visit.view,
            index: i,
            last_edit: visit.last_edit,
            selection,
            edits: BodyEdits::default(),
        };
        let result = run_body(&mut scx, visit.delsel, visit.shown, body);
        let (selection, edits) = (scx.selection, scx.edits);
        conclude(cx, visit, i, checkpoint, result.map(|()| (selection, edits)))?;
    }
    Ok(())
}

fn run_body(
    scx: &mut SelCx<'_, '_>,
    delsel: Option<DelSel>,
    shown: bool,
    body: &mut impl FnMut(&mut SelCx<'_, '_>) -> CmdResult,
) -> CmdResult {
    match delsel {
        Some(delsel) => match ops::delete_selection(scx, delsel, shown) {
            Ok(true) => body(scx),
            Ok(false) => Ok(()),
            Err(err) => Err(CmdError::user(err.to_string())),
        },
        None => body(scx),
    }
}

fn conclude(
    cx: &mut Cx<'_>,
    visit: &mut Visit,
    i: usize,
    checkpoint: Option<Checkpoint>,
    outcome: Result<(Selection, BodyEdits), CmdError>,
) -> CmdResult {
    let outcome = outcome.and_then(|(sel, edits)| visit.accept(i, sel, &edits));
    match outcome {
        Ok(()) => Ok(()),
        Err(err @ (CmdError::Quit | CmdError::Cancelled)) => Err(err),
        Err(err) => {
            undo_body(cx, visit.buffer, checkpoint);
            visit.fail(i, err);
            Ok(())
        }
    }
}

fn checkpoint(cx: &mut Cx<'_>, buffer: BufferId) -> Option<Checkpoint> {
    commit::checkpoint(cx.editor(), buffer)
}

/// Without a checkpoint the failed body opened the transaction itself.
fn undo_body(cx: &mut Cx<'_>, buffer: BufferId, checkpoint: Option<Checkpoint>) {
    let ed = cx.editor();
    match checkpoint {
        Some(cp) => commit::rewind(ed, buffer, cp),
        None => commit::rollback(ed, buffer),
    }
}

/// Normalize only after all bodies run so selection indices stay stable during the visit.
fn write_back(cx: &mut Cx<'_>, visit: &mut Visit) {
    let sels = visit.finish();
    let ed = cx.editor();
    ed.flush(visit.buffer);
    let Some(view) = ed.views.get_mut(visit.view).filter(|v| v.buffer == visit.buffer) else {
        return;
    };
    if let Some(set) = visit.aside.take() {
        let placeholder = std::mem::replace(&mut view.sels, set);
        if placeholder.region != view.sels.region {
            view.sels.set_region(placeholder.region);
        }
        if placeholder.rect != view.sels.rect {
            view.sels.set_rect(placeholder.rect);
        }
    }
    if view.sels.len() == sels.len() {
        view.sels.update(|i, s| *s = sels[i]);
        return;
    }
    let snapshot = SelSnapshot {
        sels: Arc::from(sels.as_slice()),
        primary: visit.primary,
        region: view.sels.region,
        rect: view.sels.rect,
    };
    view.sels.restore(&snapshot);
}

pub(crate) fn report(cx: &mut Cx<'_>, visited: Visited) -> CmdResult {
    let Visited { mut failed, total } = visited;
    match failed.len() {
        0 => Ok(()),
        1 if total == 1 => Err(failed.remove(0).1),
        n => {
            let summary = format!("{n} of {total} cursors failed: {}", failed[0].1);
            if n == total {
                return Err(CmdError::user(summary));
            }
            cx.editor().message(summary);
            Ok(())
        }
    }
}

#[derive(Debug)]
struct Current {
    index: usize,
    selection: Selection,
    edits: BodyEdits,
    checkpoint: Option<Checkpoint>,
}

/// A script body's edits only append steps. Aborting a section also puts back the window they covered.
#[derive(Debug)]
pub(crate) struct ScriptCheckpoint {
    selection: Selection,
    steps: usize,
    window: Option<Window>,
}

impl ScriptCheckpoint {
    pub(crate) fn take(cx: &mut Cx<'_>, buffer: BufferId) -> Option<Self> {
        let run = script_run(cx)?;
        let run = run.borrow();
        let current = run.current.as_ref()?;
        (run.visit.buffer == buffer).then_some(Self {
            selection: current.selection,
            steps: current.edits.steps.len(),
            window: current.edits.window,
        })
    }

    pub(crate) fn restore(self, cx: &mut Cx<'_>) {
        with_script_selection(cx, |s| {
            s.selection = self.selection;
            s.edits.steps.truncate(self.steps);
            s.edits.window = self.window;
        });
    }
}

#[derive(Debug)]
struct ScriptRun {
    visit: Visit,
    block: ops::Block,
    current: Option<Current>,
}

#[derive(Debug)]
struct ScriptSlot(Rc<RefCell<ScriptRun>>);

fn script_run(cx: &mut Cx<'_>) -> Option<Rc<RefCell<ScriptRun>>> {
    cx.editor().ext.get::<ScriptSlot>().map(|slot| Rc::clone(&slot.0))
}

fn run_gone() -> CmdError {
    CmdError::user("The `each` run is gone")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScriptSel {
    pub selection: Selection,
    pub index: usize,
    pub primary: bool,
}

/// Script bodies run without an editor borrow between two updates and cannot yield.
pub async fn run_each_script(
    core: &AsyncCx,
    inv: &Invocation,
    script: Rc<dyn ScriptFn>,
    args: Vec<Value>,
) -> CmdResult {
    let count = core.update(|cx| begin_script(cx, inv))??;
    let mut outcome = Ok(());
    for i in (0..count).rev() {
        if let Err(err) = inv.cancel.check() {
            outcome = Err(err.into());
            break;
        }
        let result = match core.update(|cx| enter_script(cx, i))? {
            Ok(true) => script.call(core, args.clone()).map(drop).map_err(CmdError::from),
            Ok(false) => Ok(()),
            Err(err) => Err(err),
        };
        if let Err(err) = core.update(|cx| leave_script(cx, result))? {
            outcome = Err(err);
            break;
        }
    }
    let ended = core.update(|cx| end_script(cx, outcome.is_ok()))?;
    outcome.and(ended)
}

/// Bodies cannot yield, so a leftover run is stale. Outside a segment each update commits
/// separately, so the view must keep its full selection set.
fn begin_script(cx: &mut Cx<'_>, inv: &Invocation) -> Result<usize, CmdError> {
    let (block, delsel) = first_edit_of_block(cx, inv)?;
    let visit =
        Visit::start(cx, inv, false, delsel).ok_or_else(|| CmdError::user(crate::view::WINDOW_CLOSED))?;
    let count = if block == ops::Block::Deleted {
        0
    } else {
        visit.len()
    };
    let run = ScriptRun {
        visit,
        block,
        current: None,
    };
    cx.editor().ext.insert(ScriptSlot(Rc::new(RefCell::new(run))));
    Ok(count)
}

/// `Supersede` can delete the region and skip the body.
fn enter_script(cx: &mut Cx<'_>, i: usize) -> Result<bool, CmdError> {
    let run = script_run(cx).ok_or_else(run_gone)?;
    let (buffer, view, delsel, shown, selection, last_edit) = {
        let mut run = run.borrow_mut();
        let Some(selection) = run.visit.take(i) else {
            return Ok(false);
        };
        let v = &run.visit;
        (v.buffer, v.view, v.delsel, v.shown, selection, v.last_edit)
    };
    let checkpoint = checkpoint(cx, buffer);
    let mut scx = SelCx {
        cx: &mut *cx,
        buffer,
        view,
        index: i,
        last_edit,
        selection,
        edits: BodyEdits::default(),
    };
    let runs = match (&run.borrow().block, delsel) {
        (ops::Block::Replace(edits), _) => delete_row(&mut scx, edits[i], delsel),
        (_, Some(delsel)) => ops::delete_selection(&mut scx, delsel, shown),
        (_, None) => Ok(true),
    };
    let current = Current {
        index: i,
        selection: scx.selection,
        edits: scx.edits,
        checkpoint,
    };
    run.borrow_mut().current = Some(current);
    runs.map_err(|err| CmdError::user(err.to_string()))
}

fn leave_script(cx: &mut Cx<'_>, result: CmdResult) -> CmdResult {
    let run = script_run(cx).ok_or_else(run_gone)?;
    let mut run = run.borrow_mut();
    // The body can show a different buffer. Stop the whole visit so the
    // dispatcher rolls back edits made by earlier cursors as well.
    if crate::view::buffer_of(cx.editor(), run.visit.view)? != run.visit.buffer {
        return Err(crate::edit::prepared::changed());
    }
    let Some(current) = run.current.take() else {
        return Ok(());
    };
    conclude(
        cx,
        &mut run.visit,
        current.index,
        current.checkpoint,
        result.map(|()| (current.selection, current.edits)),
    )
}

/// An interrupted run still writes back selections before the dispatcher rolls it back.
fn end_script(cx: &mut Cx<'_>, completed: bool) -> CmdResult {
    let Some(ScriptSlot(run)) = cx.editor().ext.remove::<ScriptSlot>() else {
        return Ok(());
    };
    let mut run = run.borrow_mut();
    write_back(cx, &mut run.visit);
    if !completed {
        return Ok(());
    }
    let visited = Visited {
        total: run.visit.len(),
        failed: std::mem::take(&mut run.visit.failed),
    };
    drop(run);
    report(cx, visited)
}

pub fn script_selection(cx: &mut Cx<'_>) -> Option<ScriptSel> {
    let run = script_run(cx)?;
    let run = run.borrow();
    let current = run.current.as_ref()?;
    Some(ScriptSel {
        selection: current.selection,
        index: current.index,
        primary: current.index == run.visit.primary,
    })
}

pub fn with_script_selection<R>(cx: &mut Cx<'_>, f: impl FnOnce(&mut SelCx<'_, '_>) -> R) -> Option<R> {
    let run = script_run(cx)?;
    let (current, buffer, view, last_edit) = {
        let mut run = run.borrow_mut();
        let current = run.current.take()?;
        (current, run.visit.buffer, run.visit.view, run.visit.last_edit)
    };
    let mut scx = SelCx {
        cx: &mut *cx,
        buffer,
        view,
        index: current.index,
        last_edit,
        selection: current.selection,
        edits: current.edits,
    };
    let out = f(&mut scx);
    let (selection, edits) = (scx.selection, scx.edits);
    run.borrow_mut().current = Some(Current {
        selection,
        edits,
        ..current
    });
    Some(out)
}

/// Ask before exceeding [`MANY_SELECTIONS`]. Declining counts as quit.
pub async fn add_selections(core: &AsyncCx, inv: &Invocation, new: Vec<Selection>) -> CmdResult {
    let (count, shown) = core.read(|r| shown_text(r.editor(), inv.view))?;
    let total = count + new.len();
    if total > MANY_SELECTIONS {
        if !confirm_many(core, inv, total).await? {
            return Err(CmdError::Quit);
        }
        // The positions were computed before the prompt, which another task's edit may outlast.
        if core.read(|r| shown_text(r.editor(), inv.view))?.1 != shown {
            return Err(CmdError::user("The buffer changed while confirming the cursors"));
        }
    }
    core.update(|cx| {
        let ed = cx.editor();
        let Some(b) = ed.views.get(inv.view).map(|v| v.buffer) else {
            return;
        };
        ed.flush(b);
        if let Some(view) = ed.views.get_mut(inv.view) {
            view.sels.extend(new);
        }
    })?;
    Ok(())
}

fn shown_text(ed: &Editor, view: ViewId) -> (usize, Option<(BufferId, Version)>) {
    let Some(v) = ed.views.get(view) else {
        return (0, None);
    };
    let version = ed.buffers.get(v.buffer).map(|b| (v.buffer, b.version()));
    (v.sels.len(), version)
}

pub async fn confirm_many(core: &AsyncCx, inv: &Invocation, n: usize) -> Result<bool, CmdError> {
    if n <= MANY_SELECTIONS {
        return Ok(true);
    }
    let resolver = core
        .read(|r| r.editor().reg.hooks.dispatch.args.clone())?
        .ok_or_else(|| CmdError::user("No prompt is available to confirm so many cursors"))?;
    let question = ArgSpec::YesNo {
        prompt: Arc::from(format!("Make {n} cursors? ")),
    };
    let answer = cancellable(&inv.cancel, resolver.resolve(core.clone(), inv.clone(), question)).await??;
    Ok(answer == ArgValue::Bool(true))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_changed_window_covers_every_edit_in_the_coordinates_before_the_body() {
        let mut edits = BodyEdits::default();
        edits.push(10..12, 5);
        assert_eq!(edits.changed(), Some((10..12, 3)));
        edits.push(20..21, 0);
        assert_eq!(
            edits.changed(),
            Some((10..18, 2)),
            "past the window, positions move back by 3"
        );
        edits.push(2..4, 0);
        assert_eq!(edits.changed(), Some((2..18, 0)));
    }
}
