// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! List commands can call Lua or wait for a file to load. During edits the edit map
//! replaces the major chain. Browsing keys must also yield if another layer reaches the list map.

use std::collections::VecDeque;
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, InvocationId, ItemKey, Pos, ViewId};
use ned_text::Selection;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use tokio::sync::oneshot;

use super::behavior_of;
use super::editable;
use super::index::{Item, ItemFlags, ItemIndex, ListBehavior, Visit};
use super::locus;
use super::provider;
use super::target;
use crate::buffer::provider::Refresh;
use crate::command::StaticPlace;
use crate::command::args::{Args, cancellable};
use crate::command::def::{CmdError, CmdFlags, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::keymap::map::{self, Predicate};
use crate::modal::{self, state::SPECIAL};
use crate::registry::{RegisterError, Registrar};

pub const LIST_MAP: &str = "list";

pub const EDIT_MAP: &str = "list-edit";

pub const BROWSING: &str = "list.browsing";

pub(crate) type AsyncHandler = fn(AsyncCx, Invocation, Args) -> LocalBoxFuture<'static, CmdResult>;

pub fn navigable(behavior: Option<&dyn ListBehavior>, item: &Item) -> bool {
    !item.flags.intersects(ItemFlags::SKIP | ItemFlags::HIDDEN) && !behavior.is_some_and(|b| b.skip(item))
}

/// In whole-line lists, the last navigable item starting on the line wins.
pub(super) fn line_item(ed: &Editor, buf: BufferId, p: Pos) -> Option<ItemKey> {
    let behavior = behavior_of(ed, buf).filter(|b| b.whole_lines())?;
    let b = ed.buffers.get(buf)?;
    let text = b.text();
    let line = text.line_range(text.line_of(p));
    let keep = |_: ItemKey, item: &Item| navigable(Some(behavior.as_ref()), item);
    let key = b.items.prev_before(line.end, keep)?;
    let starts_here = b.items.range(key).is_some_and(|r| r.start >= line.start);
    starts_here.then_some(key)
}

/// Flush before comparing point with the items' current ranges.
pub fn point(cx: &mut Cx<'_>, inv: &Invocation) -> Option<(BufferId, Pos)> {
    let ed = cx.editor();
    let buf = ed.views.get(inv.view)?.buffer;
    ed.flush(buf);
    let head = ed.views.get(inv.view)?.sels.primary().head;
    Some((buf, head))
}

/// The flag means the list ended before all steps were taken.
fn walk(items: &ItemIndex, behavior: Option<&dyn ListBehavior>, p: Pos, n: i64) -> (Option<ItemKey>, bool) {
    let keep = |_: ItemKey, item: &Item| navigable(behavior, item);
    let mut at = items.at(p).filter(|&k| items.get(k).is_some_and(|i| keep(k, i)));
    for _ in 0..n.unsigned_abs() {
        let next = match (at, n >= 0) {
            (Some(k), true) => items.following(k, keep),
            (None, true) => items.next_after(p, keep),
            (Some(k), false) => items.preceding(k, keep),
            (None, false) => items.prev_before(p, keep),
        };
        let Some(next) = next else {
            return (at, true);
        };
        at = Some(next);
    }
    (at, false)
}

/// Zero requires a navigable item at point. A nonzero step can start between items.
pub fn step_from(
    items: &ItemIndex,
    behavior: Option<&dyn ListBehavior>,
    p: Pos,
    n: i64,
) -> Result<ItemKey, CmdError> {
    match walk(items, behavior, p, n) {
        (_, true) if n >= 0 => Err(CmdError::user("Moved past last item")),
        (_, true) => Err(CmdError::user("Moved back before first item")),
        (at, false) => at.ok_or_else(|| CmdError::user("No item here")),
    }
}

fn nearest(items: &ItemIndex, behavior: Option<&dyn ListBehavior>, p: Pos, down: bool) -> Option<ItemKey> {
    let keep = |_: ItemKey, item: &Item| navigable(behavior, item);
    let after = || items.next_after(p, keep);
    let before = || items.prev_before(p, keep);
    walk(items, behavior, p, 0).0.or_else(|| {
        if down {
            after().or_else(before)
        } else {
            before().or_else(after)
        }
    })
}

fn step_bounded(items: &ItemIndex, behavior: Option<&dyn ListBehavior>, p: Pos, n: i64) -> Option<ItemKey> {
    walk(items, behavior, p, n)
        .0
        .or_else(|| nearest(items, behavior, p, n >= 0))
}

fn landing(ed: &Editor, buf: BufferId, behavior: Option<&dyn ListBehavior>, key: ItemKey) -> Option<Pos> {
    behavior
        .and_then(|b| b.landing(ed, buf, key))
        .or_else(|| ed.buffers.get(buf)?.items.range(key).map(|r| r.start))
}

pub fn goto_item(cx: &mut Cx<'_>, view: ViewId, buf: BufferId, key: ItemKey) {
    let ed = cx.editor();
    let behavior = behavior_of(ed, buf);
    let Some(at) = landing(ed, buf, behavior.as_deref(), key) else {
        return;
    };
    if let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == buf) {
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
    }
}

fn by_items(ed: &Editor, view: ViewId) -> Option<(BufferId, Rc<dyn ListBehavior>)> {
    let buf = ed.views.get(view)?.buffer;
    let special = modal::state::named(ed, SPECIAL)?;
    if modal::current(ed, buf) != Some(special) || editable::is_editing(ed, buf) {
        return None;
    }
    let behavior = behavior_of(ed, buf).filter(|b| b.line_moves())?;
    Some((buf, behavior))
}

/// A head without a landing position returns to its starting point in `from`, if available.
fn place_heads(
    ed: &mut Editor,
    view: ViewId,
    from: &[Pos],
    pick: impl Fn(&ItemIndex, Option<&dyn ListBehavior>, Pos) -> Option<ItemKey>,
) -> bool {
    let Some((buf, behavior)) = by_items(ed, view) else {
        return false;
    };
    ed.flush(buf);
    let (Some(v), Some(buffer)) = (ed.views.get(view), ed.buffers.get(buf)) else {
        return false;
    };
    let behavior = Some(&*behavior);
    let heads: SmallVec<[Option<Pos>; 2]> = v
        .sels
        .as_slice()
        .iter()
        .enumerate()
        .map(|(i, s)| {
            pick(&buffer.items, behavior, s.head)
                .and_then(|key| landing(ed, buf, behavior, key))
                .or_else(|| from.get(i).copied())
        })
        .collect();
    if let Some(v) = ed.views.get_mut(view) {
        v.sels.update(|i, s| {
            if let Some(&Some(head)) = heads.get(i) {
                s.head = head;
                s.goal = None;
            }
        });
    }
    true
}

/// Each command gets its own turn, including motions that can stop at a boundary.
/// Dropping the turn wakes the reader to release the next command.
type RowTurn = oneshot::Sender<()>;

#[derive(Default)]
struct PendingRows {
    owner: InvocationId,
    resuming: Option<InvocationId>,
    waiting: VecDeque<(InvocationId, oneshot::Sender<RowTurn>)>,
}

type Landings = FxHashMap<(ViewId, BufferId), PendingRows>;

/// A second expansion in the queue takes over the remaining commands for this view.
pub async fn read_rows(
    core: &AsyncCx,
    inv: &Invocation,
    view: ViewId,
    buf: BufferId,
    wait: oneshot::Receiver<()>,
    ready: impl FnOnce(&mut Editor) -> bool,
) -> CmdResult {
    let key = (view, buf);
    core.update(|cx| {
        let rows = cx.editor().ext.get_or_default::<Landings>();
        let pending = rows.entry(key).or_default();
        // Only a queued expansion can carry the previous listing's commands forward.
        if pending.resuming.take() != Some(inv.id) {
            pending.waiting.clear();
        }
        pending.owner = inv.id;
    })?;
    let _input = core.open_lane();
    let listed = matches!(cancellable(&inv.cancel, wait).await, Ok(Ok(())));
    let mut check = Some(ready);
    loop {
        let next = core.update(|cx| {
            let ed = cx.editor();
            if ed.ext.get::<Landings>()?.get(&key)?.owner != inv.id {
                return None;
            }
            let valid = listed
                && !inv.cancel.is_cancelled()
                && ed.views.get(view).is_some_and(|v| v.buffer == buf)
                && check.take().is_none_or(|ready| {
                    ed.flush(buf);
                    ready(ed)
                });
            let rows = ed.ext.get_mut::<Landings>()?;
            let pending = rows.get_mut(&key)?;
            if valid && let Some((id, next)) = pending.waiting.pop_front() {
                pending.resuming = Some(id);
                return Some(next);
            }
            rows.remove(&key);
            None
        })?;
        let Some(next) = next else {
            return inv.cancel.check().map_err(Into::into);
        };
        let (turn, resumed) = oneshot::channel();
        if next.send(turn).is_ok() {
            let _ = resumed.await;
        }
    }
}

pub(crate) struct RowWait {
    turn: oneshot::Receiver<RowTurn>,
    focus: Option<ViewId>,
}

impl RowWait {
    /// Register in dispatch order, before an async handler can yield.
    pub(crate) fn queue(ed: &mut Editor, inv: &Invocation, flags: CmdFlags) -> Option<Self> {
        if !flags.intersects(CmdFlags::LIST_ROWS | CmdFlags::SHIFT_SELECT) {
            return None;
        }
        let pending = ed.ext.get_mut::<Landings>()?.get_mut(&(inv.view, inv.buffer))?;
        let (tx, turn) = oneshot::channel();
        pending.waiting.push_back((inv.id, tx));
        // A motion stays in its view even behind a prompt. An action must not take over
        // a new question. A mouse command can start with another window selected.
        let focus = if flags.contains(CmdFlags::LIST_ROWS) {
            ed.focused_frame().and_then(|f| ed.focused_view(f))
        } else {
            None
        };
        Some(Self { turn, focus })
    }

    pub(crate) async fn wait(self, core: &AsyncCx, inv: &Invocation) -> CmdResult {
        let _input = core.open_lane();
        // The handler captures its target in this same poll, before the next turn can run.
        let _turn = cancellable(&inv.cancel, self.turn)
            .await?
            .map_err(|_| CmdError::Cancelled)?;
        inv.cancel.check()?;
        // A prefix can change the keymap without changing the destination.
        core.read(|r| {
            let ed = r.editor();
            if self
                .focus
                .is_some_and(|view| ed.focused_frame().and_then(|f| ed.focused_view(f)) != Some(view))
                || ed.views.get(inv.view).is_none_or(|v| v.buffer != inv.buffer)
            {
                return Err(CmdError::Cancelled);
            }
            Ok(())
        })?
    }
}

/// Clamp to the end items even when starting outside the list. Return `false` to defer to line motion.
pub fn move_lines(ed: &mut Editor, view: ViewId, n: i64) -> bool {
    place_heads(ed, view, &[], |items, behavior, p| {
        step_bounded(items, behavior, p, n)
    })
}

/// After a page or other vertical motion, prefer the nearest item in the direction of travel.
pub fn settle_lines(ed: &mut Editor, view: ViewId, down: bool, from: &[Pos]) {
    place_heads(ed, view, from, |items, behavior, p| {
        nearest(items, behavior, p, down)
    });
}

fn here(cx: &mut Cx<'_>, inv: &Invocation) -> Result<(BufferId, ItemKey), CmdError> {
    let (buf, p) = point(cx, inv).ok_or_else(|| CmdError::user("No item here"))?;
    let ed = cx.editor();
    let key = ed.buffers.get(buf).and_then(|b| b.items.at(p));
    key.or_else(|| line_item(ed, buf, p))
        .map(|k| (buf, k))
        .ok_or_else(|| locus::missed(ed, buf, locus::Miss::NotHere))
}

/// In locus lists, follow the walk's skips and show the target without moving focus.
async fn step(core: AsyncCx, inv: Invocation, n: i64) -> CmdResult {
    let (buf, key, locus) = core.update(|cx| -> Result<_, CmdError> {
        let (buf, p) = point(cx, &inv).ok_or_else(|| CmdError::user("No item here"))?;
        let ed = cx.editor();
        let behavior = behavior_of(ed, buf);
        let buffer = ed
            .buffers
            .get(buf)
            .ok_or_else(|| CmdError::user("No item here"))?;
        let locus = buffer.items.is_locus();
        let key = if locus {
            locus::step_from_point(ed, buf, inv.view, p, n)?
        } else {
            step_from(&buffer.items, behavior.as_deref(), p, n)?
        };
        goto_item(cx, inv.view, buf, key);
        Ok((buf, key, locus))
    })??;
    if locus {
        locus::show_item(&core, inv.view, buf, key, Visit::Preview).await
    } else {
        Ok(())
    }
}

async fn visit(core: AsyncCx, inv: Invocation, how: Visit) -> CmdResult {
    let (buf, key) = core.update(|cx| here(cx, &inv))??;
    visit_key(&core, inv.view, buf, key, how).await
}

/// Visiting a locus also makes it current for subsequent walks.
pub async fn visit_key(core: &AsyncCx, view: ViewId, buf: BufferId, key: ItemKey, how: Visit) -> CmdResult {
    let locus = core.read(|r| r.editor().buffers.get(buf).is_some_and(|b| b.items.is_locus()))?;
    if locus {
        locus::show_item(core, view, buf, key, how).await?;
        core.update(|cx| locus::echo_current(cx.editor(), buf))?;
        Ok(())
    } else {
        target::visit_item(core, buf, key, how).await
    }
}

fn next(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    let n = inv.prefix.numeric();
    Box::pin(step(core, inv, n))
}

fn previous(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    let n = inv.prefix.numeric().saturating_neg();
    Box::pin(step(core, inv, n))
}

fn end(core: AsyncCx, inv: Invocation, last: bool) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (buf, _) = point(cx, &inv).ok_or_else(|| CmdError::user("No items"))?;
            let ed = cx.editor();
            let behavior = behavior_of(ed, buf);
            let keep = |_: ItemKey, item: &Item| navigable(behavior.as_deref(), item);
            let items = &ed
                .buffers
                .get(buf)
                .ok_or_else(|| CmdError::user("No items"))?
                .items;
            let key = if last { items.last(keep) } else { items.first(keep) };
            let key = key.ok_or_else(|| CmdError::user("No items"))?;
            goto_item(cx, inv.view, buf, key);
            Ok(())
        })?
    })
}

fn first(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    end(core, inv, false)
}

fn last(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    end(core, inv, true)
}

fn preview(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(visit(core, inv, Visit::Preview))
}

fn visit_here(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(visit(core, inv, Visit::Here))
}

fn visit_other(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(visit(core, inv, Visit::Other))
}

fn up(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, behavior) = core
            .update(|cx| {
                let buf = cx.editor().views.get(inv.view).map(|v| v.buffer);
                buf.map(|b| (b, behavior_of(cx.editor(), b)))
            })?
            .ok_or_else(|| CmdError::user("No list here"))?;
        if let Some(behavior) = behavior {
            return behavior.up(core.clone(), buf).await;
        }
        core.update(|cx| {
            let (buf, key) = here(cx, &inv)?;
            let parent = cx
                .editor()
                .buffers
                .get(buf)
                .and_then(|b| b.items.get(key)?.parent);
            let parent = parent.ok_or_else(|| CmdError::user("Nothing above this item"))?;
            goto_item(cx, inv.view, buf, parent);
            Ok(())
        })?
    })
}

fn refine(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, key, behavior) =
            core.update(|cx| here(cx, &inv).map(|(buf, key)| (buf, key, behavior_of(cx.editor(), buf))))??;
        match behavior {
            Some(behavior) => behavior.refine(core.clone(), buf, key).await,
            None => Err(CmdError::user("This list cannot be narrowed")),
        }
    })
}

fn refresh(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let buf = core
            .read(|r| r.editor().views.get(inv.view).map(|v| v.buffer))?
            .ok_or_else(|| CmdError::user("No list here"))?;
        provider::refresh(&core, buf, Refresh::User).await
    })
}

fn edit_toggle(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let buf = list_of(&core, &inv)?;
        if core.read(|r| editable::is_editing(r.editor(), buf))? {
            editable::abort(&core, buf).await
        } else {
            editable::start(&core, buf).await
        }
    })
}

fn edit_commit(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let buf = list_of(&core, &inv)?;
        editable::commit(&core, buf).await.map(drop)
    })
}

fn edit_abort(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let buf = list_of(&core, &inv)?;
        editable::abort(&core, buf).await
    })
}

fn list_of(core: &AsyncCx, inv: &Invocation) -> Result<BufferId, CmdError> {
    core.read(|r| r.editor().views.get(inv.view).map(|v| v.buffer))?
        .ok_or_else(|| CmdError::user("No list here"))
}

pub fn editing(ctx: &crate::keymap::KeyCtx<'_>) -> bool {
    editable::is_editing(ctx.editor(), ctx.buffer())
}

fn browsing(ctx: &crate::keymap::KeyCtx<'_>) -> bool {
    !editing(ctx)
}

const COMMANDS: [(&str, StaticPlace, &str, AsyncHandler); 13] = [
    (
        "list.next",
        StaticPlace::Modes(&["list"]),
        "In a list (the results of `grep.project`, `symbol.references` and the like): move to the next item; \
         in a locus list, show its target.",
        next,
    ),
    (
        "list.previous",
        StaticPlace::Modes(&["list"]),
        "In a list (the results of `grep.project`, `symbol.references` and the like): move to the previous \
         item; in a locus list, show its target.",
        previous,
    ),
    (
        "list.first",
        StaticPlace::Modes(&["list"]),
        "In a list (the results of `grep.project`, `symbol.references` and the like): move to the first item.",
        first,
    ),
    (
        "list.last",
        StaticPlace::Modes(&["list"]),
        "In a list (the results of `grep.project`, `symbol.references` and the like): move to the last item.",
        last,
    ),
    (
        "list.preview",
        StaticPlace::Modes(&["list"]),
        "In a directory listing or another list (`dir.open`, `grep.project` …): show the item at point in another \
         window, keeping the focus here.",
        preview,
    ),
    (
        "list.visit",
        StaticPlace::Modes(&["list"]),
        "In a directory listing or another list (`dir.open`, `grep.project` …): visit the item at point in this window.",
        visit_here,
    ),
    (
        "list.visit_other",
        StaticPlace::Modes(&["list"]),
        "In a directory listing or another list (`dir.open`, `grep.project` …): visit the item at point in another \
         window.",
        visit_other,
    ),
    (
        "list.up",
        StaticPlace::Modes(&["list"]),
        "In a list with a parent, go up to the parent directory or enclosing section.",
        up,
    ),
    (
        "list.refine",
        StaticPlace::Modes(&["list"]),
        "In a list that supports narrowing, narrow the list to the item at point.",
        refine,
    ),
    (
        "list.refresh",
        StaticPlace::Modes(&["list"]),
        "In a list (the results of `grep.project`, `symbol.references` and the like): render the list again.",
        refresh,
    ),
    (
        "list.edit_toggle",
        StaticPlace::Modes(&["list"]),
        "In a directory listing or another list (`dir.open`, `grep.project` …): edit the list's fields, or abandon the \
         edits.",
        edit_toggle,
    ),
    (
        "list.edit_commit",
        StaticPlace::States(&["list-edit"]),
        "While editing a list (`list.edit_toggle`): apply the edited fields to their targets.",
        edit_commit,
    ),
    (
        "list.edit_abort",
        StaticPlace::States(&["list-edit"]),
        "While editing a list (`list.edit_toggle`): abandon the edits, restoring the original fields.",
        edit_abort,
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for (name, place, doc, run) in COMMANDS {
        reg.command(CommandDef::at(place, name, doc, Handler::Async(run)).with_flags(CmdFlags::LIST_ROWS))?;
    }
    map::define_predicate(reg, BROWSING, Predicate::Key(browsing))?;
    reg.keymap(LIST_MAP);
    reg.keymap(EDIT_MAP);
    Ok(())
}
