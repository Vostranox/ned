// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Undo follows the originating window. A copy is one step in the destination buffer's
//! history, even when undone from the source. Never undo past newer destination edits.

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, Version, ViewId};
use ned_text::{HistoryPolicy, NodeIx};

use super::model::Side;
use super::session;
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdResult};
use crate::command::dispatch::run_nested;
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::edit::commit;
use crate::editor::Editor;
use crate::view::ops;
use crate::view::view::ViewRole;

pub(super) const CHANGED_UNDO: &str = "The other side changed since; undo it there";

pub(super) const CHANGED_REDO: &str = "The other side changed since; copy the hunk again";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Copied {
    buffer: BufferId,
    /// Where the source and target histories began. A refill can reuse node numbers.
    bases: [Version; 2],
    before: NodeIx,
    with: NodeIx,
    /// Later edits at the source take precedence over the copy on undo. Git bases may lack history.
    own: Option<NodeIx>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Undone {
    /// The node left by undo. Moving away from it invalidates the pending redo.
    Own(NodeIx),
    Copy(Copied),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Journal {
    copies: Vec<Copied>,
    undone: Vec<Undone>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Way {
    Undo,
    Redo,
}

impl Way {
    fn command(self) -> &'static str {
        match self {
            Way::Undo => "undo.undo",
            Way::Redo => "undo.redo",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Keeper {
    Side(u64, Side),
    Window(ViewId),
}

#[derive(Debug)]
struct Copying {
    view: ViewId,
    target: ViewId,
    journal: Journal,
}

#[derive(Debug, Default)]
struct Windows(Vec<Copying>);

/// Merge panes also need cross-buffer undo outside a comparison.
pub fn keep_journal(ed: &mut Editor, view: ViewId, target: ViewId) {
    let windows = ed.ext.get_or_default::<Windows>();
    windows.0.retain(|w| w.view != view);
    windows.0.push(Copying {
        view,
        target,
        journal: Journal::default(),
    });
}

pub fn drop_journal(ed: &mut Editor, view: ViewId) {
    if let Some(windows) = ed.ext.get_mut::<Windows>() {
        windows.0.retain(|w| w.view != view);
    }
}

pub fn window_copied(cx: &mut Cx<'_>, view: ViewId, to: BufferId, before: NodeIx) {
    if let Some((keeper, mine)) = keeper_of(cx.editor(), view) {
        record(cx, keeper, mine, to, before);
    }
}

fn keeper_of(ed: &Editor, view: ViewId) -> Option<(Keeper, BufferId)> {
    if let Some((c, side)) = session::of_view(ed, view) {
        return Some((Keeper::Side(c.id, side), c.buffer(side)));
    }
    let mine = ed.views.get(view)?.buffer;
    copying(ed, view).map(|_| (Keeper::Window(view), mine))
}

fn copying(ed: &Editor, view: ViewId) -> Option<&Copying> {
    ed.ext.get::<Windows>()?.0.iter().find(|w| w.view == view)
}

/// A merge pane can have several neighbours, so name the target buffer in the error.
fn refusal(ed: &Editor, keeper: Keeper, b: BufferId, way: Way) -> String {
    let name = ed.buffers.get(b).map(|buffer| buffer.name().to_string());
    match (keeper, name) {
        (Keeper::Window(_), Some(name)) => match way {
            Way::Undo => format!("{name} changed since; undo it there"),
            Way::Redo => format!("{name} changed since; copy it again"),
        },
        _ => match way {
            Way::Undo => CHANGED_UNDO,
            Way::Redo => CHANGED_REDO,
        }
        .to_owned(),
    }
}

fn journal(ed: &Editor, keeper: Keeper) -> Option<&Journal> {
    match keeper {
        Keeper::Side(id, side) => session::get(ed, id).map(|c| &c.journals[side.index()]),
        Keeper::Window(view) => copying(ed, view).map(|w| &w.journal),
    }
}

fn target(ed: &Editor, keeper: Keeper) -> Option<ViewId> {
    match keeper {
        Keeper::Side(id, side) => session::get(ed, id)?.view(side.other()),
        Keeper::Window(view) => copying(ed, view).map(|w| w.target),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    Copy,
    /// `None` without a journal or buffer history.
    Own(Option<NodeIx>),
}

pub(super) fn undo(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { step(&core, &inv, Way::Undo).await })
}

pub(super) fn redo(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { step(&core, &inv, Way::Redo).await })
}

/// Delegate local steps so the usual count, region and read-only rules apply.
async fn step(core: &AsyncCx, inv: &Invocation, way: Way) -> CmdResult {
    let Route::Own(from) = core.update(|cx| route(cx, inv.view, way))?? else {
        return Ok(());
    };
    let command = core
        .read(|r| r.editor().reg.commands.id(way.command()))?
        .ok_or_else(|| CmdError::user(format!("No command {}", way.command())))?;
    run_nested(core, inv, command, inv.origin, None).await?;
    if let Some(from) = from {
        core.update(|cx| own_stepped(cx, inv.view, way, from))?;
    }
    Ok(())
}

/// Commits pending edits before reading the node.
pub fn node(cx: &mut Cx<'_>, b: BufferId) -> Option<NodeIx> {
    commit::commit_buffer(cx, b);
    let history = cx.editor().buffers.get(b)?.history();
    (history.policy() != HistoryPolicy::None).then(|| history.current())
}

fn current(ed: &Editor, b: BufferId) -> Option<NodeIx> {
    ed.buffers.get(b).map(|buffer| buffer.history().current())
}

fn history_bases(ed: &Editor, from: BufferId, to: BufferId) -> Option<[Version; 2]> {
    Some([
        ed.buffers.get(from)?.history_base(),
        ed.buffers.get(to)?.history_base(),
    ])
}

fn holds(ed: &Editor, copy: &Copied) -> bool {
    let Some(buffer) = ed.buffers.get(copy.buffer) else {
        return false;
    };
    let history = buffer.history();
    // A node's parent is older, so it has a lower index.
    let mut at = Some(history.current());
    while let Some(node) = at.filter(|node| *node > copy.with) {
        at = history.parent(node);
    }
    at == Some(copy.with)
}

pub(super) fn copied(cx: &mut Cx<'_>, id: u64, side: Side, to: BufferId, before: NodeIx) {
    if let Some(mine) = session::get(cx.editor(), id).map(|c| c.buffer(side)) {
        record(cx, Keeper::Side(id, side), mine, to, before);
    }
}

fn record(cx: &mut Cx<'_>, keeper: Keeper, mine: BufferId, to: BufferId, before: NodeIx) {
    let own = node(cx, mine);
    let Some(with) = node(cx, to).filter(|with| *with != before) else {
        return;
    };
    let Some(bases) = history_bases(cx.editor(), mine, to) else {
        return;
    };
    update(cx.editor(), keeper, |journal| {
        journal.undone.clear();
        journal.copies.push(Copied {
            buffer: to,
            bases,
            before,
            with,
            own,
        });
    });
}

fn update<R>(ed: &mut Editor, keeper: Keeper, f: impl FnOnce(&mut Journal) -> R) -> Option<R> {
    let journal = match keeper {
        Keeper::Side(id, side) => &mut session::get_mut(ed, id)?.journals[side.index()],
        Keeper::Window(view) => {
            &mut ed
                .ext
                .get_mut::<Windows>()?
                .0
                .iter_mut()
                .find(|w| w.view == view)?
                .journal
        }
    };
    Some(f(journal))
}

/// A different source node invalidates pending redos.
fn redone(journal: &mut Journal, own: Option<NodeIx>) -> Option<Copied> {
    match journal.undone.last().copied() {
        Some(Undone::Copy(copy)) if copy.own == own => Some(copy),
        Some(Undone::Own(at)) if Some(at) == own => None,
        Some(_) => {
            journal.undone.clear();
            None
        }
        None => None,
    }
}

/// A matching destination node can still have pending edits that a jump would overwrite.
pub(super) fn route(cx: &mut Cx<'_>, view: ViewId, way: Way) -> Result<Route, CmdError> {
    let Some((keeper, mine)) = keeper_of(cx.editor(), view) else {
        return Ok(Route::Own(None));
    };
    let own = node(cx, mine);
    let ed = cx.editor();
    let stale = |copy: &Copied| history_bases(ed, mine, copy.buffer) != Some(copy.bases);
    let copy = match way {
        Way::Undo => {
            // Skip copies already undone or pruned in the destination.
            let gone = journal(ed, keeper)
                .map(|j| j.copies.as_slice())
                .unwrap_or_default()
                .iter()
                .rev()
                .take_while(|copy| stale(copy) || !holds(ed, copy))
                .count();
            update(ed, keeper, |journal| {
                let kept = journal.copies.len() - gone;
                journal.copies.truncate(kept);
                journal.copies.last().copied().filter(|copy| copy.own == own)
            })
            .flatten()
        }
        Way::Redo => {
            // Skip copies already redone in the destination.
            let back = journal(ed, keeper)
                .map(|j| j.undone.as_slice())
                .unwrap_or_default()
                .iter()
                .rev()
                .take_while(|step| matches!(step, Undone::Copy(copy) if stale(copy) || holds(ed, copy)))
                .count();
            update(ed, keeper, |journal| {
                let kept = journal.undone.len() - back;
                journal.undone.truncate(kept);
                redone(journal, own)
            })
            .flatten()
        }
    };
    let Some(copy) = copy else {
        return Ok(Route::Own(own));
    };
    let (from, to) = match way {
        Way::Undo => (copy.with, copy.before),
        Way::Redo => (copy.before, copy.with),
    };
    if current(ed, copy.buffer) != Some(from)
        || !ed
            .buffers
            .get(copy.buffer)
            .is_some_and(|b| b.history().contains(to) && b.open_tx().is_none_or(|tx| tx.is_empty()))
    {
        return Err(CmdError::user(refusal(ed, keeper, copy.buffer, way)));
    }
    let shown = target(ed, keeper).filter(|v| ed.views.get(*v).is_some_and(|v| v.buffer == copy.buffer));
    goto(cx, copy.buffer, to, shown)?;
    let ed = cx.editor();
    update(ed, keeper, |journal| match way {
        Way::Undo => {
            journal.copies.pop();
            journal.undone.push(Undone::Copy(copy));
        }
        Way::Redo => {
            journal.undone.pop();
            journal.copies.push(copy);
        }
    });
    ed.message(match way {
        Way::Undo => "Undo",
        Way::Redo => "Redo",
    });
    Ok(Route::Copy)
}

pub(super) fn own_stepped(cx: &mut Cx<'_>, view: ViewId, way: Way, from: NodeIx) {
    let Some((keeper, mine)) = keeper_of(cx.editor(), view) else {
        return;
    };
    let Some(at) = node(cx, mine) else {
        return;
    };
    update(cx.editor(), keeper, |journal| match way {
        Way::Undo => {
            let left = match journal.undone.last() {
                Some(Undone::Own(node)) => Some(*node),
                Some(Undone::Copy(copy)) => copy.own,
                None => Some(from),
            };
            if left != Some(from) {
                journal.undone.clear();
            }
            journal.undone.push(Undone::Own(at));
        }
        Way::Redo => {
            if journal.undone.last() == Some(&Undone::Own(from)) {
                journal.undone.pop();
            }
        }
    });
}

/// Inline A may have no window. A temporary view lets saved positions follow its edits.
fn goto(cx: &mut Cx<'_>, b: BufferId, to: NodeIx, view: Option<ViewId>) -> CmdResult {
    let ed = cx.editor();
    if crate::files::marks::read_only_why(ed, b).is_some() {
        return Err(CmdError::user(crate::files::marks::refusal(ed, b)));
    }
    let plan = ed
        .buffers
        .get(b)
        .ok_or_else(|| CmdError::user("A side of the comparison is gone"))?
        .history()
        .plan_goto(to);
    if let Some(view) = view {
        return commit::apply_undo_plan(cx, view, plan);
    }
    let view = ed.create_view(b, ViewRole::Preview, 0);
    let done = commit::apply_undo_plan(cx, view, plan);
    ops::close_view(cx.editor(), view);
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_history_destination_is_not_counted_as_an_undo() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let ed = cx.editor();
            let source = ed.test_invocation(ned_base::CommandId(0)).view;
            let b = ed.create_buffer(crate::buffer::BufferSpec::scratch("target"));
            let other = crate::view::ops::split_showing(
                cx,
                source,
                crate::view::window::Axis::Horizontal,
                true,
                None,
                b,
            )
            .unwrap();
            keep_journal(cx.editor(), source, other);
            cx.edit(b).unwrap().insert(0, "copy").unwrap();
            window_copied(cx, source, b, NodeIx(u64::MAX));
            assert!(route(cx, source, Way::Undo).is_err());
            let journal = journal(cx.editor(), Keeper::Window(source)).unwrap();
            assert_eq!(journal.copies.len(), 1);
            assert!(journal.undone.is_empty());
        });
    }
}
