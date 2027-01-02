// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Segment commits can share an undo node. Rollback restores positions without advancing the version.

use std::ops::Range;
use std::sync::Arc;
use std::time::SystemTime;

use ned_base::{BufferId, Payload, Pos, Version, ViewId};
use ned_text::{ChangeSet, Committed, Plan, RegionState, SelSnapshot, SelectionSet, SpanOp, SpanTree};
use smallvec::SmallVec;

use super::open_tx::{Caps, Checkpoint, EditError, Origin, Places, Step, TxOwner, TxRecord, TxRef, TxSpec};
use crate::buffer::lifecycle::UndoRecord;
use crate::buffer::{BufferKind, ScratchEdit};
use crate::command::def::CmdError;
use crate::cx::Cx;
use crate::diagnostics::map::changed_kind;
use crate::editor::Editor;
use crate::event::bus::QueuedEvent;
use crate::event::kinds::EventKind;
use crate::registry::{RegisterError, Registrar};
use crate::select::ops;
use crate::value::{Handle, Value};

#[derive(Clone, Debug)]
pub struct BufferChange {
    pub buffer: BufferId,
    pub version: Version,
    pub changes: Arc<ChangeSet>,
    pub origin: Origin,
    pub history_navigation: bool,
}

/// Leave explicit transactions to the code that opened them.
pub fn commit_current(cx: &mut Cx<'_>) {
    let owner = cx.runtime().segment.get().map_or(TxOwner::Call, TxOwner::Segment);
    commit_owned(cx, owner);
}

pub(crate) fn commit_owned(cx: &mut Cx<'_>, owner: TxOwner) {
    let ed = cx.editor();
    for b in ed.open_owned_by(|o| o == owner) {
        commit_or_report(ed, b);
    }
}

pub(crate) fn rollback_owned(cx: &mut Cx<'_>, owned: impl Fn(TxOwner) -> bool) {
    rollback_to_owned(cx.editor(), &[], owned);
}

pub(crate) fn checkpoints(ed: &mut Editor) -> SmallVec<[(BufferId, Checkpoint); 2]> {
    ed.open_owned_by(|_| true)
        .into_iter()
        .filter_map(|b| Some((b, checkpoint(ed, b)?)))
        .collect()
}

pub(crate) fn checkpoint(ed: &mut Editor, b: BufferId) -> Option<Checkpoint> {
    let view = ed.buffers.get(b)?.open_tx()?.view();
    let places = places(ed, b, view);
    Some(ed.buffers.get(b)?.open_tx()?.checkpoint(places))
}

/// The transaction saves its own view's selections separately.
pub(crate) fn places(ed: &mut Editor, b: BufferId, view: Option<ViewId>) -> Places {
    let other = |id: ViewId, shown: BufferId| shown == b && Some(id) != view;
    if !ed.diagnostics.follows(b) && !ed.views.iter().any(|(id, v)| other(id, v.buffer)) {
        return Places::default();
    }
    ed.flush(b);
    Places {
        views: ed
            .views
            .iter()
            .filter(|(id, v)| other(*id, v.buffer))
            .map(|(id, v)| (id, v.sels.snapshot()))
            .collect(),
        diagnostics: ed.diagnostics.following(b),
    }
}

fn put_back(ed: &mut Editor, b: BufferId, places: &Places) {
    for (view, snapshot) in &places.views {
        if let Some(v) = ed.views.get_mut(*view).filter(|v| v.buffer == b) {
            restore_selections(&mut v.sels, snapshot);
        }
    }
    ed.diagnostics.put_back(b, &places.diagnostics);
}

pub(crate) fn rollback_to(ed: &mut Editor, checkpoints: &[(BufferId, Checkpoint)]) {
    rollback_to_owned(ed, checkpoints, |_| true);
}

/// A nested command shares its caller's segment but can only rewind that segment's transactions.
pub(crate) fn rollback_to_owned(
    ed: &mut Editor,
    checkpoints: &[(BufferId, Checkpoint)],
    owned: impl Fn(TxOwner) -> bool,
) {
    for b in ed.open_owned_by(owned) {
        match checkpoints.iter().find(|(at, _)| *at == b) {
            Some((_, cp)) => rewind(ed, b, cp.clone()),
            None => rollback(ed, b),
        }
    }
}

/// If the checkpoint's transaction already committed, roll back the entire new transaction.
pub(crate) fn rewind(ed: &mut Editor, b: BufferId, mut cp: Checkpoint) {
    let Some(tx) = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.open_tx())
        .filter(|tx| tx.has(&cp))
    else {
        rollback(ed, b);
        return;
    };
    // If the hook failed before editing, even a flush is unnecessary.
    if !tx.changed_since(&cp) {
        return;
    }
    ed.flush(b);
    let Some(tx) = ed.buffers.get_mut(b).and_then(|buffer| buffer.open_tx_mut()) else {
        return;
    };
    let places = std::mem::take(&mut cp.places);
    let undone = tx.rewind(cp);
    replay(ed, b, undone);
    put_back(ed, b, &places);
}

/// Replay newest first. Restore text before its spans and anchors.
fn replay(ed: &mut Editor, b: BufferId, steps: impl IntoIterator<Item = Step>) {
    let mut text_changed = false;
    for step in steps {
        match step {
            Step::Text(inverse) => {
                text_changed = true;
                if let Some(buffer) = ed.buffers.get_mut(b) {
                    buffer.edit_text(&inverse);
                }
                ed.map_derived(b, &inverse);
            }
            Step::Anchors(saved) => {
                if let Some(buffer) = ed.buffers.get_mut(b) {
                    buffer.anchors_mut().restore(saved);
                }
            }
            Step::Locations(saved) => saved.restore(),
            Step::Span { inverse, .. } => {
                if let Some(buffer) = ed.buffers.get_mut(b) {
                    buffer.derived().spans.restore(&inverse);
                }
            }
            // The transaction hands its prepared change back as its inverse's text step.
            Step::Prepared => {}
        }
    }
    if text_changed {
        redraw_diagnostics(ed, b);
    }
}

/// Undoing a deletion restores text but cannot recover the diagnostic underlines it erased.
fn redraw_diagnostics(ed: &mut Editor, b: BufferId) {
    if ed.diagnostics.sources(b).next().is_none() {
        return;
    }
    let kind = changed_kind();
    let asked = |e: &QueuedEvent| e.kind == kind && e.buffer == Some(b);
    if !ed.queued_events().iter().any(asked) {
        ed.queue_event(kind, Some(b), Vec::new());
    }
}

/// `None` can also mean the commit was refused and the error already reported.
pub fn commit_buffer(cx: &mut Cx<'_>, b: BufferId) -> Option<Version> {
    commit_or_report(cx.editor(), b)
}

/// Implicit commits have no caller to return an edit error to.
pub(crate) fn commit_or_report(ed: &mut Editor, b: BufferId) -> Option<Version> {
    commit(ed, b).unwrap_or_else(|err| {
        ed.message_literal(err.to_string());
        None
    })
}

/// A transaction already changed the rope. Undo those steps if its commit is too late.
pub(super) fn may_commit(ed: &mut Editor, b: BufferId) -> Result<(), EditError> {
    ed.may_change(b).inspect_err(|_| rollback(ed, b))
}

pub(crate) fn commit(ed: &mut Editor, b: BufferId) -> Result<Option<Version>, EditError> {
    may_commit(ed, b)?;
    Ok(finish(ed, b))
}

fn finish(ed: &mut Editor, b: BufferId) -> Option<Version> {
    ed.flush(b);
    ed.forget_open(b);
    let buffer = ed.buffers.get_mut(b)?;
    let tx = buffer.take_tx()?;
    // A move between history nodes needs a visit version even when its edits cancel out.
    if tx.is_empty() && !tx.caps().contains(Caps::NAVIGATE) {
        return None;
    }
    let rec = tx.into_record();
    let redo = if rec.spans_changed {
        redo_spans(buffer.spans(), &rec)
    } else {
        Vec::new()
    };
    let mut sels_after = rec
        .view
        .and_then(|v| ed.views.get(v))
        .filter(|v| v.buffer == b)
        .map(|v| &v.sels)
        .or(ed.buffers.get(b)?.last_sels.as_ref())
        .map_or_else(|| rec.sels_before.clone(), SelectionSet::snapshot);
    // RegionRules runs after the commit. Redo should show the cursors the command leaves behind.
    if sels_after.region.is_active() && rec.command.is_some_and(|c| !ops::keeps_selection(ed, c)) {
        sels_after.region = RegionState::Inactive;
        sels_after.rect = false;
    }
    let buffer = ed.buffers.get_mut(b)?;
    let version = buffer.version().next();
    let changes = Arc::new(rec.applied);
    let undo = if rec.caps.contains(Caps::NAVIGATE) {
        UndoRecord::Navigate
    } else if rec.caps.contains(Caps::NO_UNDO) {
        UndoRecord::Barrier
    } else if rec.caps.contains(Caps::AMEND) {
        UndoRecord::Amend(sels_after, redo)
    } else {
        UndoRecord::Node(rec.merge, rec.sels_before.clone(), sels_after, redo)
    };
    buffer.commit_version(
        Committed {
            changes: Arc::clone(&changes),
            inverse: Arc::new(rec.inverse),
            spans: rec.span_ops,
            version,
            command: rec.command,
            time: SystemTime::now(),
        },
        undo,
    );
    crate::files::save::note_final_newline(buffer, &changes, rec.during);
    if buffer.kind == BufferKind::Scratch && !changes.is_empty() {
        if buffer.text().is_empty() {
            buffer.ext.remove::<ScratchEdit>();
        } else if rec.origin == Origin::User {
            buffer.ext.insert(ScratchEdit);
        }
    }
    let change: Payload = Arc::new(BufferChange {
        buffer: b,
        version,
        changes,
        origin: rec.origin,
        history_navigation: rec.caps.contains(Caps::NAVIGATE),
    });
    ed.queue_event(
        EventKind::BufferChanged,
        Some(b),
        vec![Value::Handle(Handle::Payload(change))],
    );
    // A terminal refresh during a command must not deactivate its region when the command ends.
    if let Some(inv) = rec.during
        && rec.origin != Origin::Terminal
    {
        ops::note_modified(ed, inv, b);
    }
    if let Some(view) = rec.view {
        ops::settle_heads(ed, view, Some(&rec.sels_before));
    }
    Some(version)
}

/// The span inverses already use pre-edit coordinates. Map them through the whole commit
/// once to avoid quadratic work mapping each operation through every later edit.
fn redo_spans(spans: &SpanTree, rec: &TxRecord) -> Vec<SpanOp> {
    let applied = &rec.applied;
    let mut touched: Vec<Range<Pos>> = (0..applied.edits().len())
        .map(|i| applied.post_range(i))
        .filter(|r| !r.is_empty())
        .collect();
    for op in &rec.span_ops {
        touched.extend(op.map(applied).ranges());
    }
    touched.sort_unstable_by_key(|r| r.start);
    let mut redo = SpanOp::default();
    let mut merged: Option<Range<Pos>> = None;
    for r in touched {
        match &mut merged {
            Some(run) if r.start <= run.end => run.end = run.end.max(r.end),
            _ => {
                if let Some(run) = merged.replace(r) {
                    redo.append(spans.capture(run));
                }
            }
        }
    }
    if let Some(run) = merged {
        redo.append(spans.capture(run));
    }
    if redo.is_empty() { Vec::new() } else { vec![redo] }
}

pub(crate) fn rollback(ed: &mut Editor, b: BufferId) {
    ed.flush(b);
    ed.forget_open(b);
    let Some(tx) = ed.buffers.get_mut(b).and_then(|buffer| buffer.take_tx()) else {
        return;
    };
    let rolled = tx.into_rollback();
    // Restore the issuing view's selections as a group to avoid mapping every cursor at each step.
    let issuing = rolled
        .view
        .filter(|v| ed.views.get(*v).is_some_and(|v| v.buffer == b));
    let aside = issuing.map(|v| {
        let sels = &mut ed.views[v].sels;
        let one = SelectionSet::new(sels.primary().head);
        std::mem::replace(sels, one)
    });
    replay(ed, b, rolled.steps);
    if let (Some(v), Some(mut sels)) = (issuing, aside) {
        restore_selections(&mut sels, &rolled.sels_before);
        ed.views[v].sels = sels;
    } else if let Some(sels) = ed.buffers.get_mut(b).and_then(|buffer| buffer.last_sels.as_mut()) {
        // Switching buffers parks the issuing view's selections here.
        // During an each command they may be just a temporary primary.
        restore_selections(sels, &rolled.sels_before);
    }
    put_back(ed, b, &rolled.places_before);
}

/// Keep the version increasing so redisplay sees the restored selections.
pub(crate) fn restore_selections(sels: &mut SelectionSet, snapshot: &SelSnapshot) {
    sels.restore(snapshot);
}

/// If the cursor count changed, keep only the mapped primary head. Undo must not bring
/// back cursors the user dismissed.
pub fn apply_undo_plan(cx: &mut Cx<'_>, view: ViewId, plan: Plan) -> Result<(), CmdError> {
    apply_plan(cx, view, plan, SelectionSet::restore_after_undo)
}

/// The selections are already mapped through the plan. The count is from before mapping.
type RestoreCursors = fn(&mut SelectionSet, &SelSnapshot, usize);

/// Single-buffer undo and redo restore every recorded cursor regardless of the current count.
fn restore_recorded(sels: &mut SelectionSet, recorded: &SelSnapshot, _before: usize) {
    restore_selections(sels, recorded);
}

fn apply_plan(cx: &mut Cx<'_>, view: ViewId, plan: Plan, restore: RestoreCursors) -> Result<(), CmdError> {
    // Attribute undo to the command so its region rules still apply.
    let during = cx.runtime().segment.get();
    let ed = cx.editor();
    let b = ed
        .views
        .get(view)
        .map(|v| v.buffer)
        .ok_or_else(|| CmdError::user("No view"))?;
    ed.flush(b);
    let buffer = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
    if !buffer.history().can_apply(&plan) || buffer.open_tx().is_some_and(|tx| !tx.is_empty()) {
        return Err(CmdError::user("Undo information is stale"));
    }
    let len = buffer.text().len();
    let moves = plan.target != buffer.history().current();
    commit(ed, b).map_err(|err| CmdError::user(err.to_string()))?;
    if !plan.changes.is_empty() && plan.changes.len_before() != len {
        return Err(CmdError::user("Undo information is stale"));
    }
    // Counted before the change maps them: one large replacement merges the cursors inside it.
    let cursors = ed.views.get(view).map_or(1, |v| v.sels.len());
    if moves {
        let spec = TxSpec {
            owner: TxOwner::Call,
            origin: Origin::User,
            caps: Caps::NAVIGATE | Caps::WRITABLE,
            merge: None,
            view: Some(view),
            command: None,
        };
        ed.open_tx(b, spec).map_err(|e| CmdError::user(e.to_string()))?;
        if let Some(tx) = ed.buffers.get_mut(b).and_then(|buffer| buffer.open_tx_mut()) {
            tx.attribute_to(during);
        }
        if let Err(err) = TxRef::new(ed, b).apply_changes(&plan.changes) {
            rollback(ed, b);
            return Err(CmdError::user(err.to_string()));
        }
        // The plan's span operations are in the reverted text's coordinates: map the spans there first.
        ed.flush(b);
        if let Some(buffer) = ed.buffers.get_mut(b) {
            for op in &plan.spans {
                let inverse = buffer.derived().spans.restore(op);
                let end = op.ranges().map(|r| r.end).max().unwrap_or_default();
                if let Some(tx) = buffer.open_tx_mut() {
                    tx.record_span(inverse, end);
                }
            }
        }
    }
    if let Some(v) = ed.views.get_mut(view) {
        // Region undo records no mark. Keep the mark mapped by the flush above.
        let mark = plan.region.then(|| v.sels.primary().mark).flatten();
        restore(&mut v.sels, &plan.selections, cursors);
        if let Some(mark) = mark {
            v.sels.update(|i, s| {
                if i == 0 {
                    s.mark = Some(mark);
                }
            });
            v.sels.region = RegionState::Inactive;
            // Every deactivation ends a rectangle (`SelectionSet::set_region`).
            v.sels.set_rect(false);
        }
    }
    if moves {
        commit(ed, b)
            .map_err(|err| CmdError::user(err.to_string()))?
            .ok_or_else(|| CmdError::user("Undo information is stale"))?;
    }
    if let Some(buffer) = ed.buffers.get_mut(b) {
        // Jumping to the current node leaves the version unchanged.
        let version = buffer.version();
        buffer.history_mut().finish(&plan, version);
    }
    Ok(())
}

/// After a break in the chain, undo can undo earlier undos.
pub fn undo(cx: &mut Cx<'_>, view: ViewId, n: usize, chained: bool) -> Result<(), CmdError> {
    let (plan, in_region) = with_history(cx, view, |h| (h.plan_undo(n, chained), h.in_region()))?;
    let plan = plan.ok_or_else(|| {
        CmdError::user(if in_region {
            "No further undo information for region"
        } else {
            "No further undo information"
        })
    })?;
    apply_and_echo(cx, view, plan, SelectionSet::restore_after_undo)
}

pub fn undo_buffer(cx: &mut Cx<'_>, view: ViewId) -> Result<(), CmdError> {
    let plan = with_history(cx, view, ned_text::UndoTree::plan_undo_buffer)?
        .ok_or_else(|| CmdError::user("No further undo information"))?;
    apply_and_echo(cx, view, plan, restore_recorded)
}

pub fn redo_buffer(cx: &mut Cx<'_>, view: ViewId) -> Result<(), CmdError> {
    let plan = with_history(cx, view, |h| h.plan_redo(1))?
        .map_err(|_| CmdError::user("No undone changes to redo"))?;
    apply_and_echo(cx, view, plan, restore_recorded)
}

/// A chained undo continues the existing chain even if it began outside the region.
pub fn undo_region(
    cx: &mut Cx<'_>,
    view: ViewId,
    r: Range<Pos>,
    n: usize,
    chained: bool,
) -> Result<(), CmdError> {
    let (plan, in_region) = with_history(cx, view, |h| (h.plan_region(r, n, chained), h.in_region()))?;
    let plan = plan.map_err(|err| match err {
        ned_text::RegionUndoError::NoFurtherForRegion if in_region => {
            CmdError::user("No further undo information for region")
        }
        ned_text::RegionUndoError::NoFurtherForRegion => CmdError::user("No further undo information"),
        ned_text::RegionUndoError::Stale => CmdError::user("Undo information is stale"),
        ned_text::RegionUndoError::Full => CmdError::user("The undo history is full"),
    })?;
    apply_and_echo(cx, view, plan, SelectionSet::restore_after_undo)
}

fn undo_echo(plan: &Plan) -> &'static str {
    match (plan.redo, plan.region) {
        (true, true) => "Redo in region",
        (true, false) => "Redo",
        (false, true) => "Undo in region",
        (false, false) => "Undo",
    }
}

pub fn redo(cx: &mut Cx<'_>, view: ViewId, n: usize) -> Result<(), CmdError> {
    let plan = with_history(cx, view, |h| h.plan_redo(h.redo_steps(n)))?
        .map_err(|_| CmdError::user("No undone changes to redo"))?;
    apply_and_echo(cx, view, plan, SelectionSet::restore_after_undo)
}

fn apply_and_echo(
    cx: &mut Cx<'_>,
    view: ViewId,
    plan: Plan,
    restore: RestoreCursors,
) -> Result<(), CmdError> {
    let echo = undo_echo(&plan);
    apply_plan(cx, view, plan, restore)?;
    cx.editor().message(echo);
    Ok(())
}

/// Undo must start from committed text.
fn with_history<R>(
    cx: &mut Cx<'_>,
    view: ViewId,
    f: impl FnOnce(&mut ned_text::UndoTree) -> R,
) -> Result<R, CmdError> {
    let ed = cx.editor();
    let b = ed
        .views
        .get(view)
        .map(|v| v.buffer)
        .ok_or_else(|| CmdError::user("No view"))?;
    commit(ed, b).map_err(|err| CmdError::user(err.to_string()))?;
    let buffer = ed.buffers.get_mut(b).ok_or_else(|| CmdError::user("No buffer"))?;
    if buffer.history().policy() == ned_text::HistoryPolicy::None {
        return Err(CmdError::user("No undo information in this buffer"));
    }
    Ok(f(buffer.history_mut()))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tests::TestCore;
    use ned_text::{Gravity, PreparedChange, SpanKeys, SpanPatch, SpanProps};

    fn styled(protected: bool) -> (TestCore, ViewId, BufferId) {
        let t = TestCore::new();
        let (v, b) = t.update(|cx| {
            let ed = cx.editor();
            let v = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
            let b = ed.views[v].buffer;
            let mut tx = cx.edit(b).unwrap();
            tx.insert(0, "abcde").unwrap();
            commit_buffer(cx, b);
            cx.edit(b)
                .unwrap()
                .set_span(
                    1..4,
                    SpanPatch {
                        keys: SpanKeys::FACE | SpanKeys::READ_ONLY,
                        props: SpanProps {
                            face: Some(ned_base::FaceId(9)),
                            read_only: protected.then_some(true),
                            ..Default::default()
                        },
                    },
                )
                .unwrap();
            commit_buffer(cx, b);
            (v, b)
        });
        (t, v, b)
    }

    #[test]
    fn rewind_and_rollback_restore_live_anchors_and_their_collapsed_flags() {
        let (t, _, b) = styled(false);
        t.update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let anchors = ed.buffers.get_mut(b).unwrap().anchors_mut();
            let start = anchors.create(1, Gravity::Right);
            let inside = anchors.create(2, Gravity::Left);
            let end = anchors.create(4, Gravity::Left);
            let gone = anchors.create(3, Gravity::Right);
            cx.edit(b).unwrap().delete(1..4).unwrap();
            let ed = cx.editor();
            ed.flush(b);
            ed.buffers.get_mut(b).unwrap().anchors_mut().release(gone);
            let cp = checkpoint(ed, b).unwrap();
            cx.edit(b).unwrap().replace(0..2, "X").unwrap();
            let ed = cx.editor();
            rewind(ed, b, cp);
            let anchors = ed.buffers.get(b).unwrap().anchors();
            assert_eq!(anchors.pos(inside), Some(1));
            assert!(anchors.collapsed(inside));
            rollback(ed, b);
            let anchors = ed.buffers.get(b).unwrap().anchors();
            assert_eq!(anchors.pos(start), Some(1));
            assert_eq!(anchors.pos(inside), Some(2));
            assert!(!anchors.collapsed(inside));
            assert_eq!(anchors.pos(end), Some(4));
            assert_eq!(anchors.pos(gone), None);
        });
    }

    #[test]
    fn a_failed_replacement_restores_the_middle_of_a_styled_run() {
        let (t, _, b) = styled(false);
        t.update(|cx| {
            cx.edit(b).unwrap().replace(2..3, "XYZ").unwrap();
            rollback(cx.editor(), b);
            let buf = cx.editor().buffers.get(b).unwrap();
            assert_eq!(buf.spans().at(2).and_then(|s| s.face), Some(ned_base::FaceId(9)));
        });
    }

    #[test]
    fn undo_and_redo_move_through_edits_that_cancel_out() {
        for steps in [1, 2] {
            let t = TestCore::new();
            t.update(|cx| {
                let ed = cx.editor();
                let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
                let b = ed.views[view].buffer;
                ed.buffers.get_mut(b).unwrap().set_unmodified();
                cx.edit(b).unwrap().insert(0, "x").unwrap();
                if steps == 2 {
                    commit_buffer(cx, b).unwrap();
                }
                cx.edit(b).unwrap().delete(0..1).unwrap();
                let before = commit_buffer(cx, b).unwrap();
                assert!(cx.editor().buffers.get(b).unwrap().modified());
                undo(cx, view, steps, false).unwrap();
                let buf = cx.editor().buffers.get(b).unwrap();
                assert!(!buf.modified(), "undo {steps} reaches the saved node");
                assert_eq!(buf.version(), before.next());
                redo(cx, view, 1).unwrap();
                let buf = cx.editor().buffers.get_mut(b).unwrap();
                assert!(buf.modified());
                assert_eq!(buf.version(), before.next().next());
                buf.set_unmodified();
                undo(cx, view, steps, false).unwrap();
                assert!(cx.editor().buffers.get(b).unwrap().modified());
                redo(cx, view, 1).unwrap();
                assert!(!cx.editor().buffers.get(b).unwrap().modified());
            });
        }
    }

    #[test]
    fn undo_of_just_properties_commits_before_saving() {
        let (t, v, b) = styled(false);
        t.update(|cx| {
            let before = cx.editor().buffers.get(b).unwrap().version();
            cx.editor().take_events();
            undo(cx, v, 1, false).unwrap();
            let ed = cx.editor();
            assert!(
                ed.queued_events()
                    .iter()
                    .any(|e| e.kind == EventKind::BufferChanged && e.buffer == Some(b))
            );
            let buf = ed.buffers.get_mut(b).unwrap();
            assert_eq!(buf.version(), before.next());
            assert!(buf.spans().at(2).is_none());
            buf.set_unmodified();
            redo(cx, v, 1).unwrap();
            assert!(cx.editor().buffers.get(b).unwrap().modified());
        });
    }

    #[test]
    fn a_same_length_commit_invalidates_a_prepared_undo() {
        let (t, v, b) = styled(false);
        t.update(|cx| {
            let root = ned_text::undo::NodeIx(0);
            let plan = cx.editor().buffers.get(b).unwrap().history().plan_goto(root);
            cx.edit(b).unwrap().replace(0..1, "A").unwrap();
            commit_buffer(cx, b);
            assert!(apply_undo_plan(cx, v, plan).is_err());
            let text = cx.editor().buffers.get(b).unwrap().text();
            assert_eq!(text.slice(0..text.len()).to_cow(), "Abcde");
        });
    }

    #[test]
    fn prepared_user_edits_respect_protected_text() {
        let (t, _, b) = styled(true);
        t.update(|cx| {
            let buf = cx.editor().buffers.get(b).unwrap();
            let mut edits = ChangeSet::builder(buf.text().len());
            edits.replace(2..3, "X");
            let change = PreparedChange::from_edits(buf.text(), buf.version(), edits.build());
            assert!(cx.edit(b).unwrap().apply_prepared(change).is_err());
        });
    }
}
