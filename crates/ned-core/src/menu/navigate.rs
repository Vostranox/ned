// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Isearch runs in the menu window while the window the menu acts on stays selected. This lets the
//! menu handle a key that ends the search. If the menu has no binding for that key, it closes and
//! the key runs in the selected window.
//! Popup navigation uses `transient.el` (GPL-3.0-or-later) as a reference.

use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{FrameId, Pos, ViewId};
use ned_display::{
    Hit, HitArea, HitTarget, InputEvent, InputOrigin, KeySeq, MouseButton, PointerKind, parse_keys,
};
use ned_layout::Doc;
use ned_text::Selection;
use smallvec::SmallVec;

use super::engine::{MenuKey, act, echo_whole, item_key, places, show_preview, shown_view};
use crate::command::StaticPlace;
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::dispatch::{PointerSink, ResolvedCall, run_nested};
use crate::command::invocation::{Invocation, InvokeOrigin, Prefix};
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::keymap::map::{self, Predicate};
use crate::keymap::resolve::KeyCtx;
use crate::keymap::transient::{Keep, Transient, TransientId, is_active, pop_transient, push_transient};
use crate::registry::{RegisterError, Registrar};
use crate::view::ops;

/// The keys of a menu while point moves between its items, above the menu's own.
pub const NAVIGATION_MAP: &str = "menu-navigation";

const PUSH_ITEM: &str = "menu.push_item";
const SEARCH_FORWARD: &str = "search.forward";
const SEARCH_BACKWARD: &str = "search.backward";
const SEARCH_EXIT: &str = "isearch.exit";
const SEARCH_DONE: &str = "isearch.done";
const SHOWN: &str = "menu.shown";

#[derive(Default)]
struct Navigation {
    transient: Option<TransientId>,
    clicked: Option<MenuKey>,
}

fn state(ed: &mut Editor) -> &mut Navigation {
    ed.ext.get_or_default::<Navigation>()
}

fn not_shown() -> CmdError {
    CmdError::user("No menu is shown")
}

pub(super) fn end(cx: &mut Cx<'_>) {
    let ended = std::mem::take(state(cx.editor()));
    if let Some(id) = ended.transient {
        pop_transient(cx, id);
    }
}

fn settings_menu(ed: &Editor) -> bool {
    super::top(ed).is_some_and(|menu| super::settings::owner(ed, &menu.spec.name).is_some())
}

pub(super) fn place(cx: &mut Cx<'_>, view: ViewId, at: Pos) {
    let ed = cx.editor();
    if settings_menu(ed) {
        let item = item_at(ed, at);
        show_preview(cx, item);
    }
    let ed = cx.editor();
    if let Some(buffer) = ed.views.get(view).map(|v| v.buffer) {
        ed.flush(buffer);
    }
    let Some(v) = ed.views.get_mut(view) else {
        return;
    };
    let primary = v.sels.primary_index();
    let kept = *v.sels.primary();
    v.sels.set(
        primary,
        Selection {
            head: at,
            mark: kept.mark,
            goal: None,
        },
    );
}

/// Point at the end of an item still counts as on it.
fn item_at(ed: &Editor, at: Pos) -> Option<MenuKey> {
    places(ed)
        .iter()
        .find(|(range, _)| range.start <= at && at <= range.end)
        .map(|(_, item)| *item)
}

pub(super) fn current(ed: &Editor) -> Option<MenuKey> {
    let (_, at) = point(ed)?;
    item_at(ed, at)
}

fn point(ed: &Editor) -> Option<(ViewId, Pos)> {
    let view = shown_view(ed)?;
    Some((view, ed.views.get(view)?.sels.primary().head))
}

fn key_at_point(ed: &Editor) -> Option<Arc<str>> {
    item_key(ed, current(ed)?)
}

/// A redraw can move items. Restore focus by key and preserve navigation key precedence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Focus {
    key: Arc<str>,
    navigating: bool,
}

pub fn focus(ed: &Editor) -> Option<Focus> {
    let navigating = ed
        .ext
        .get::<Navigation>()
        .and_then(|n| n.transient)
        .is_some_and(|id| is_active(ed, id));
    Some(Focus {
        key: key_at_point(ed)?,
        navigating,
    })
}

pub fn refocus(cx: &mut Cx<'_>, focus: Option<&Focus>) {
    let ed = cx.editor();
    let Some(view) = shown_view(ed) else {
        return;
    };
    let start = focus.and_then(|focus| {
        places(ed)
            .iter()
            .find(|(_, item)| item_key(ed, *item).is_some_and(|key| key == focus.key))
            .map(|(range, _)| range.start)
    });
    place(cx, view, start.unwrap_or(0));
    if start.is_some() && focus.is_some_and(|focus| focus.navigating) {
        navigating(cx);
    }
}

fn navigating(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let current = state(ed).transient;
    if current.is_some_and(|id| is_active(ed, id)) {
        return;
    }
    let Some(keymap) = ed.reg.keymaps.id(NAVIGATION_MAP) else {
        return;
    };
    let id = push_transient(
        cx,
        Transient {
            keymap,
            keep: Keep::WhileInMap,
            timeout: None,
            on_exit: None,
            echo: None,
        },
    );
    state(cx.editor()).transient = Some(id);
}

fn step(cx: &mut Cx<'_>, forward: bool) -> CmdResult {
    let ed = cx.editor();
    let (view, at) = point(ed).ok_or_else(not_shown)?;
    let places = places(ed);
    let target = if forward {
        places
            .iter()
            .find(|(range, _)| range.start > at)
            .or(places.first())
    } else {
        let from = places
            .iter()
            .find(|(range, _)| range.start <= at && at <= range.end)
            .map_or(at, |(range, _)| range.start);
        places
            .iter()
            .rev()
            .find(|(range, _)| range.start < from)
            .or(places.last())
    };
    let Some(to) = target.map(|(range, _)| range.start) else {
        return Ok(());
    };
    place(cx, view, to);
    navigating(cx);
    echo_whole(cx, None);
    Ok(())
}

fn next_item(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    step(cx, true)
}

fn previous_item(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    step(cx, false)
}

fn scroll(cx: &mut Cx<'_>, down: bool) -> CmdResult {
    let ed = cx.editor();
    let (view, at) = point(ed).ok_or_else(not_shown)?;
    let Some(buffer) = ed.views.get(view).map(|v| v.buffer) else {
        return Ok(());
    };
    ed.flush(buffer);
    let page = {
        let Editor { views, buffers, .. } = &mut *ed;
        let (Some(v), Some(b)) = (views.get_mut(view), buffers.get(buffer)) else {
            return Ok(());
        };
        v.layout
            .scroll_page(&Doc::new(buffer, b.text(), b.version()), at, down)
    };
    place(cx, view, page.pos);
    Ok(())
}

fn scroll_up(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    scroll(cx, true)
}

fn scroll_down(cx: &mut Cx<'_>, _: &Invocation, _: &Args) -> CmdResult {
    scroll(cx, false)
}

async fn run_item(core: &AsyncCx, inv: &Invocation, key: &str) -> CmdResult {
    let keys = parse_keys(key).map_err(|_| CmdError::user(format!("{key} is not a key")))?;
    let pressed = Invocation { keys, ..inv.clone() };
    act(core, &pressed, key).await
}

fn push_item(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let key = core.update(|cx| {
            let ed = cx.editor();
            match state(ed).clicked.take() {
                Some(item) => item_key(ed, item),
                None => key_at_point(ed),
            }
        })?;
        let key = key.ok_or_else(|| CmdError::user("No menu item here"))?;
        run_item(&core, &inv, &key).await
    })
}

async fn isearch(core: &AsyncCx, inv: &Invocation, name: &str) -> CmdResult {
    let (view, command) = core.read(|r| {
        let ed = r.editor();
        (shown_view(ed), ed.reg.commands.id(name))
    })?;
    let view = view.ok_or_else(not_shown)?;
    let command = command.ok_or_else(|| CmdError::user(format!("{name} is not defined")))?;
    let in_menu = Invocation { view, ..inv.clone() };
    run_nested(core, &in_menu, command, inv.origin, None).await
}

fn isearch_forward(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { isearch(&core, &inv, SEARCH_FORWARD).await })
}

fn isearch_backward(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { isearch(&core, &inv, SEARCH_BACKWARD).await })
}

fn searching_menu(cx: &mut Cx<'_>) -> bool {
    let Some(view) = shown_view(cx.editor()) else {
        return false;
    };
    map::named_predicate(cx.editor(), "search-in-menu").is_some_and(|p| map::holds_in(cx, &p, Some(view)))
}

async fn end_search(core: &AsyncCx, inv: &Invocation, name: &str) -> Result<bool, CmdError> {
    let command = core
        .read(|r| r.editor().reg.commands.id(name))?
        .ok_or_else(|| CmdError::user(format!("{name} is not defined")))?;
    let in_menu = core.update(searching_menu)?;
    run_nested(core, inv, command, inv.origin, None).await?;
    Ok(in_menu && !core.update(searching_menu)?)
}

fn isearch_exit(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if !end_search(&core, &inv, SEARCH_EXIT).await? {
            return Ok(());
        }
        match core.read(|r| key_at_point(r.editor()))? {
            Some(key) => {
                // The echo area shows a truncated item's full text before it runs.
                core.update(|cx| echo_whole(cx, None))?;
                run_item(&core, &inv, &key).await
            }
            None => Ok(()),
        }
    })
}

fn isearch_done(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if !end_search(&core, &inv, SEARCH_DONE).await? {
            return Ok(());
        }
        core.update(|cx| {
            if let Some((view, at)) = point(cx.editor())
                && item_at(cx.editor(), at).is_some()
            {
                place(cx, view, at);
                navigating(cx);
                echo_whole(cx, None);
            }
        })?;
        Ok(())
    })
}

/// Ignore extra left presses to keep the target window selected.
struct MenuPointer {
    inner: Option<Rc<dyn PointerSink>>,
}

impl PointerSink for MenuPointer {
    fn pointer(&self, cx: &mut Cx<'_>, ev: &InputEvent) -> Option<ResolvedCall> {
        if let InputEvent::Pointer {
            kind: PointerKind::Move | PointerKind::Leave,
            hit,
            ..
        } = ev
        {
            hover(cx, hit.as_ref());
        }
        if let InputEvent::Pointer {
            kind:
                PointerKind::Press {
                    button: MouseButton::Left,
                    clicks,
                },
            hit: Some(hit),
            frame,
            ..
        } = ev
            && on_menu(cx.editor(), hit)
        {
            return if *clicks == 1 {
                click(cx.editor(), *frame, hit)
            } else {
                None
            };
        }
        self.inner.as_ref().and_then(|inner| inner.pointer(cx, ev))
    }
}

fn on_menu(ed: &Editor, hit: &Hit) -> bool {
    hit.area == HitArea::Float && hit.view.is_some() && hit.view == shown_view(ed)
}

fn hover(cx: &mut Cx<'_>, hit: Option<&Hit>) {
    let ed = cx.editor();
    if shown_view(ed).is_none() {
        return;
    }
    let item = hit
        .filter(|hit| on_menu(ed, hit))
        .and_then(|hit| match hit.target {
            HitTarget::Pos(at) => item_at(ed, at),
            _ => None,
        })
        .filter(|item| matches!(item, MenuKey::Suffix(..)))
        .or_else(|| if settings_menu(ed) { current(ed) } else { None });
    show_preview(cx, item);
}

fn click(ed: &mut Editor, frame: FrameId, hit: &Hit) -> Option<ResolvedCall> {
    let HitTarget::Pos(at) = hit.target else {
        return None;
    };
    let item = item_at(ed, at)?;
    let view = ops::selected(ed, frame)?;
    let command = ed.reg.commands.id(PUSH_ITEM)?;
    state(ed).clicked = Some(item);
    Some(ResolvedCall {
        command,
        keys: KeySeq::Keys(SmallVec::new()),
        origin: InvokeOrigin::Mouse,
        input: InputOrigin::Interactive,
        args: None,
        prefix: Some(Prefix::None),
        shift_translated: false,
        frame,
        view,
        press: None,
    })
}

type SyncCommand = fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult;
type AsyncCommand = fn(AsyncCx, Invocation, Args) -> LocalBoxFuture<'static, CmdResult>;

const SYNC_COMMANDS: [(&str, &str, SyncCommand); 4] = [
    (
        "menu.next_item",
        "In an open menu (such as `git.dispatch`): move to the menu's next item.",
        next_item,
    ),
    (
        "menu.previous_item",
        "In an open menu (such as `git.dispatch`): move to the menu's previous item.",
        previous_item,
    ),
    (
        "menu.scroll_up",
        "In an open menu (such as `git.dispatch`): scroll the menu's text up a page, the menu staying open.",
        scroll_up,
    ),
    (
        "menu.scroll_down",
        "In an open menu (such as `git.dispatch`): scroll the menu's text down a page, the menu staying \
         open.",
        scroll_down,
    ),
];

const ASYNC_COMMANDS: [(&str, StaticPlace, &str, AsyncCommand); 5] = [
    (
        PUSH_ITEM,
        StaticPlace::States(&["menu"]),
        "In an open menu (such as `git.dispatch`): run the menu item at point, or the one clicked.",
        push_item,
    ),
    (
        "menu.isearch_forward",
        StaticPlace::States(&["menu"]),
        "In an open menu (such as `git.dispatch`): search it forward with isearch.",
        isearch_forward,
    ),
    (
        "menu.isearch_backward",
        StaticPlace::States(&["menu"]),
        "In an open menu (such as `git.dispatch`): search it backward with isearch.",
        isearch_backward,
    ),
    (
        "menu.isearch_exit",
        StaticPlace::States(&["search-in-menu"]),
        "In an open menu (such as `git.dispatch`), searching it: end the search at its match and run the \
         menu item there.",
        isearch_exit,
    ),
    (
        "menu.isearch_done",
        StaticPlace::States(&["search-in-menu"]),
        "In an open menu (such as `git.dispatch`), searching it: end the search at its match, the menu \
         staying open with point on the item there, which `\\<menu-navigation>\\[menu.push_item]` then runs.",
        isearch_done,
    ),
];

fn shown(key: &KeyCtx<'_>) -> bool {
    shown_view(key.editor()).is_some()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for (name, doc, run) in SYNC_COMMANDS {
        reg.command(CommandDef::at(
            StaticPlace::States(&["menu"]),
            name,
            doc,
            Handler::Sync(run),
        ))?;
    }
    for (name, place, doc, run) in ASYNC_COMMANDS {
        reg.command(CommandDef::at(place, name, doc, Handler::Async(run)))?;
    }
    map::define(
        reg,
        NAVIGATION_MAP,
        Some(Arc::from(
            "While point moves between a menu's items: `\\<menu-navigation>\\[menu.push_item]` runs the item at point.",
        )),
        None,
    )?;
    map::define_predicate(reg, SHOWN, Predicate::Key(shown))?;
    let inner = reg.editor().reg.hooks.dispatch.pointer.clone();
    reg.pointer_sink(Rc::new(MenuPointer { inner }));
    Ok(())
}
