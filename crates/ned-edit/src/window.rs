// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ViewId};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Invocation, Prefix, SourceSpec,
    StaticPlace,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::display_rule::{self, DisplayAction};
use ned_core::view::ops::{self, Place, WindowError};
use ned_core::view::{Axis, history, side, tab};

use crate::buffer;

/// Commands invoked from a prompt target the frame's selected window.
fn window(cx: &mut Cx<'_>, inv: &Invocation) -> Result<ViewId, CmdError> {
    let ed = cx.editor();
    match ops::locate(ed, inv.view).map(|l| l.place) {
        Some(Place::Window | Place::Side) => Ok(inv.view),
        _ => ops::selected(ed, inv.frame).ok_or_else(|| WindowError::NoWindow.into()),
    }
}

fn count_of(prefix: Prefix) -> i32 {
    i32::try_from(prefix.numeric().clamp(-10_000, 10_000)).unwrap_or_default()
}

fn split(cx: &mut Cx<'_>, inv: &Invocation, axis: Axis) -> CmdResult {
    let view = window(cx, inv)?;
    ops::split_after(cx, view, axis, inv.prefix)?;
    Ok(())
}

fn split_below(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    split(cx, inv, Axis::Vertical)
}

fn split_right(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    split(cx, inv, Axis::Horizontal)
}

/// The last main window can't be deleted. Quit its popup buffer instead.
fn delete(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let view = window(cx, inv)?;
    let ed = cx.editor();
    let sole = ops::locate(ed, view).is_some_and(|l| {
        l.place == Place::Window
            && side::side_of(ed, view).is_none()
            && ed
                .frames
                .get(l.frame)
                .and_then(|f| f.tabs.get(l.tab))
                .is_some_and(|t| side::main_count(ed, l.frame, l.tab, t) == 1)
    });
    let buffer = ed.views.get(view).map(|v| v.buffer);
    let popup_buffer = buffer
        .and_then(|b| display_rule::matching(ed, b))
        .is_some_and(|(action, _)| action == DisplayAction::BottomPopup);
    if sole && popup_buffer {
        ops::quit(ed, view)?;
    } else {
        ops::delete(ed, view)?;
    }
    Ok(())
}

fn delete_others(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let view = window(cx, inv)?;
    ops::delete_others(cx.editor(), view)?;
    Ok(())
}

fn other(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    step_window(cx.editor(), inv, i64::from(count_of(inv.prefix)))
}

fn step_window(ed: &mut Editor, inv: &Invocation, count: i64) -> CmdResult {
    let before = ed.focused_view(inv.frame);
    let after = ops::other(ed, inv.frame, count).ok_or(WindowError::NoWindow)?;
    if inv.origin.is_interactive() && count.abs() == 1 && before == Some(after) {
        ed.message("No other window to select");
    }
    Ok(())
}

fn balance(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    ops::balance(cx.editor(), inv.frame);
    Ok(())
}

fn rotate(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    if inv.origin.is_interactive()
        && let Some(frame) = ed.frames.get(inv.frame)
        && frame
            .tab()
            .is_some_and(|tab| side::main_count(ed, inv.frame, frame.current, tab) == 1)
    {
        ed.message("Only one window to rotate");
    }
    ops::rotate(ed, inv.frame);
    Ok(())
}

fn swap(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let view = window(cx, inv)?;
    let ed = cx.editor();
    let loc = ops::locate(ed, view)
        .filter(|l| l.place == Place::Window)
        .ok_or(WindowError::NoWindow)?;
    // The next main window: side windows keep their buffers.
    let next = ed
        .frames
        .get(loc.frame)
        .and_then(|f| f.tabs.get(loc.tab))
        .and_then(|t| {
            (1..t.root.count())
                .filter_map(|k| t.root.cycle(view, i64::try_from(k).ok()?))
                .find(|next| side::side_of(ed, *next).is_none())
        })
        .filter(|next| *next != view)
        .ok_or_else(|| CmdError::user("No other window to swap with"))?;
    ops::swap(ed, view, next)?;
    Ok(())
}

fn resize(cx: &mut Cx<'_>, inv: &Invocation, axis: Axis, grow: bool) -> CmdResult {
    let view = window(cx, inv)?;
    let delta = count_of(inv.prefix);
    ops::resize(cx, view, axis, if grow { delta } else { -delta })?;
    Ok(())
}

fn enlarge(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    resize(cx, inv, Axis::Vertical, true)
}

fn enlarge_horizontally(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    resize(cx, inv, Axis::Horizontal, true)
}

fn shrink_horizontally(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    resize(cx, inv, Axis::Horizontal, false)
}

fn shrink(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    resize(cx, inv, Axis::Vertical, false)
}

fn quit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let view = window(cx, inv)?;
    ops::quit_window(cx, view, inv.prefix != Prefix::None)?;
    Ok(())
}

fn side_toggle(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    side::toggle(cx.editor()).ok_or_else(|| CmdError::user("No side windows in this tab"))?;
    Ok(())
}

fn window_and_buffer(core: &AsyncCx, inv: &Invocation) -> Result<(ViewId, BufferId), CmdError> {
    core.update(|cx| {
        let view = window(cx, inv)?;
        cx.editor()
            .views
            .get(view)
            .map(|v| (view, v.buffer))
            .ok_or_else(|| WindowError::NoWindow.into())
    })?
}

fn kill_buffer_and_window(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (view, buffer) = window_and_buffer(&core, &inv)?;
        buffer::kill_with(&core, &Asker::of(&inv), buffer, |ed| {
            if ed.views.get(view).is_some_and(|v| v.buffer == buffer) {
                // A sole window stays and shows another buffer when its buffer goes.
                let _ = ops::delete(ed, view);
            }
            Ok(())
        })
        .await?
        .then_some(())
        .ok_or(CmdError::Cancelled)
    })
}

fn quit_and_kill(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (view, buffer) = window_and_buffer(&core, &inv)?;
        buffer::kill_with(&core, &Asker::of(&inv), buffer, |ed| {
            if ed.views.get(view).is_some_and(|v| v.buffer == buffer) {
                ops::quit(ed, view)?;
            }
            Ok(())
        })
        .await?
        .then_some(())
        .ok_or(CmdError::Cancelled)
    })
}

fn walk(cx: &mut Cx<'_>, inv: &Invocation, back: bool) -> CmdResult {
    let view = window(cx, inv)?;
    let ed = cx.editor();
    let walked = if back {
        history::back(ed, view)
    } else {
        history::forward(ed, view)
    };
    walked.map_err(|err| CmdError::user(err.to_string()))?;
    Ok(())
}

fn previous_buffer(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    walk(cx, inv, true)
}

fn next_buffer(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    walk(cx, inv, false)
}

fn popup_toggle(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let open = ed
        .focused_frame()
        .and_then(|f| ed.frames.get(f))
        .and_then(|f| f.tab())
        .is_some_and(|t| t.side.is_some());
    if display_rule::toggle_popup(cx).is_none() && !open {
        return Err(CmdError::user("No popup to show"));
    }
    Ok(())
}

fn popup_select(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    display_rule::select_popup(cx).ok_or_else(|| CmdError::user("No popup to show"))?;
    Ok(())
}

fn popup_toggle_type(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    display_rule::toggle_type(cx).ok_or_else(|| CmdError::user("Nothing to turn into a popup"))?;
    Ok(())
}

fn tab_error(err: tab::TabError) -> CmdError {
    CmdError::user(err.to_string())
}

fn tab_new(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    open_tab(cx.editor(), inv, None)
}

fn open_tab(ed: &mut Editor, inv: &Invocation, name: Option<&str>) -> CmdResult {
    let buffer = ed
        .buffers
        .find(ned_core::buffer::kind::SCRATCH, "scratch")
        .unwrap_or_else(|| ops::empty_replacement(ed, Some(inv.buffer)));
    tab::new_tab(ed, inv.frame, name, buffer).map_err(tab_error)?;
    Ok(())
}

fn tab_close(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let current = ed
        .frames
        .get(inv.frame)
        .map(|f| f.current)
        .ok_or(tab::TabError::NoTab)
        .map_err(tab_error)?;
    tab::close_tab(ed, inv.frame, current).map_err(tab_error)
}

fn tab_close_others(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    if inv.origin.is_interactive() && ed.frames.get(inv.frame).is_some_and(|f| f.tabs.len() == 1) {
        ed.message("No other tabs to close");
    }
    tab::close_other_tabs(ed, inv.frame);
    Ok(())
}

fn tab_step(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let ed = cx.editor();
    let (current, len) = ed
        .frames
        .get(inv.frame)
        .map(|f| (f.current, f.tabs.len()))
        .ok_or(tab::TabError::NoTab)
        .map_err(tab_error)?;
    if inv.origin.is_interactive() && len == 1 {
        ed.message("No other tab to select");
    }
    let len = i64::try_from(len).unwrap_or(1).max(1);
    let step = inv.prefix.numeric() % len;
    let index = (i64::try_from(current).unwrap_or(0) + if forward { step } else { -step }).rem_euclid(len);
    tab::select_tab(ed, inv.frame, usize::try_from(index).unwrap_or(0)).map_err(tab_error)
}

fn tab_next(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    tab_step(cx, inv, true)
}

fn tab_previous(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    tab_step(cx, inv, false)
}

fn tab_rename(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (id, old) = core
            .read(|r| {
                let ed = r.editor();
                let f = ed.frames.get(inv.frame)?;
                let tab = f.tabs.get(f.current)?;
                Some((tab.id, tab::name(ed, tab)))
            })?
            .ok_or(tab::TabError::NoTab)
            .map_err(tab_error)?;
        let frame = inv.frame;
        let index = move |ed: &Editor| id.index(ed, frame).map_err(tab_error);
        let check = move |ed: &Editor, name: &str| {
            tab::rename_title(ed, frame, index(ed)?, name)
                .map(drop)
                .map_err(tab_error)
        };
        let name = match args.get(0) {
            Some(ArgValue::Text(name)) => ned_core::prompt::clean_name(name)?.to_owned(),
            _ => ned_core::prompt::ask_name(&core, Asker::of(&inv), &old, check).await?,
        };
        core.update(|cx| {
            let current = index(cx.editor())?;
            tab::rename_tab(cx.editor(), frame, current, &name).map_err(tab_error)
        })?
    })
}

fn tab_switch(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let choices = core
            .read(|r| {
                let ed = r.editor();
                let tabs = &ed.frames.get(inv.frame)?.tabs;
                Some(
                    tab::switch_choices(ed, inv.frame)
                        .into_iter()
                        .map(|(index, label)| (label, tabs[index].id))
                        .collect::<Vec<_>>(),
                )
            })?
            .ok_or_else(|| tab_error(tab::TabError::NoTab))?;
        let spec = ArgSpec::Choose {
            prompt: Arc::from("Switch tab: "),
            source: SourceSpec::Named(Arc::from("tab-names")),
        };
        let ArgValue::Text(name) = ask(&core, Asker::of(&inv), &spec, None).await? else {
            return Ok(());
        };
        core.update(|cx| {
            let ed = cx.editor();
            if let Some((_, id)) = choices.iter().find(|(label, _)| *label == name) {
                let index = id.index(ed, inv.frame).map_err(tab_error)?;
                return tab::select_tab(ed, inv.frame, index).map_err(tab_error);
            }
            match tab::named(ed, inv.frame, &name) {
                Some(index) => tab::select_tab(ed, inv.frame, index).map_err(tab_error),
                None => open_tab(ed, &inv, Some(&name)),
            }
        })?
    })
}

fn tab_history_back(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    tab::history_back(cx.editor(), inv.frame).map_err(tab_error)
}

fn tab_history_forward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    tab::history_forward(cx.editor(), inv.frame).map_err(tab_error)
}

const COMMANDS: [crate::SyncCommand; 27] = [
    (
        "window.split_below",
        "Split the window into two, the new one below.",
        split_below,
    ),
    (
        "window.split_right",
        "Split the window into two side by side, the new one right.",
        split_right,
    ),
    (
        "window.delete",
        "Delete the window; close the popup; quit a sole window showing a popup buffer.",
        delete,
    ),
    (
        "window.delete_others",
        "Maximize this window in its tab, keeping its cursor and scroll position.",
        delete_others,
    ),
    (
        "window.previous",
        "Select the previous window, skipping popups.",
        |cx, inv, _| step_window(cx.editor(), inv, -i64::from(count_of(inv.prefix))),
    ),
    (
        "window.other",
        "Select the next window, skipping popups; a prefix moves that many.",
        other,
    ),
    (
        "window.balance",
        "Give the windows of each combination the same size.",
        balance,
    ),
    ("window.rotate", "Rotate the window layout clockwise.", rotate),
    (
        "window.swap",
        "Exchange the window's buffer and state with the next window's.",
        swap,
    ),
    (
        "window.enlarge",
        "Make the window taller by the prefix (one row).",
        enlarge,
    ),
    (
        "window.enlarge_horizontally",
        "Make the window wider by the prefix (one column).",
        enlarge_horizontally,
    ),
    (
        "window.shrink_horizontally",
        "Make the window narrower by the prefix (one column).",
        shrink_horizontally,
    ),
    (
        "window.shrink",
        "Make the window shorter by the prefix (one row).",
        shrink,
    ),
    (
        "window.quit",
        "Quit the window: close a popup, delete a window opened for its buffer, else show the previous buffer; \
         kill a hidden buffer that loses nothing (\\[prefix.universal]: bury it).",
        quit,
    ),
    (
        "window.side_toggle",
        "Close the tab's side windows, or open the ones this closed again.",
        side_toggle,
    ),
    (
        "buffer.previous",
        "Show the window's previous buffer.",
        previous_buffer,
    ),
    (
        "buffer.next",
        "Show the buffer the window left by going back.",
        next_buffer,
    ),
    (
        "popup.toggle",
        "Hide the popup, or show the last one again.",
        popup_toggle,
    ),
    (
        "popup.select",
        "Select the popup, reopening the last one when none is open.",
        popup_select,
    ),
    (
        "popup.toggle_type",
        "Turn the popup into a window, or the window's buffer into a popup.",
        popup_toggle_type,
    ),
    (
        "tab.new",
        "Open a tab right of the current one, showing scratch.\n\
         If scratch is closed, create a new scratch or untitled document according to `files.start_untitled`.",
        tab_new,
    ),
    ("tab.close", "Close the current tab.", tab_close),
    ("tab.close_others", "Close every other tab.", tab_close_others),
    (
        "tab.next",
        "Select the next tab; a prefix moves that many.",
        tab_next,
    ),
    (
        "tab.previous",
        "Select the previous tab; a prefix moves that many.",
        tab_previous,
    ),
    (
        "tab.history_back",
        "Restore the tab's previous window layout.",
        tab_history_back,
    ),
    (
        "tab.history_forward",
        "Restore the window layout the last history step left.",
        tab_history_forward,
    ),
];

const SIDE_COMMANDS: [(StaticPlace, &str, &str, crate::SyncHandler); 2] = [
    (
        StaticPlace::Modes(&["project-tree"]),
        "window.side_collapse",
        "In the project tree (`dir.side`): fold the tree to its header or unfold it.",
        |cx, inv, _| side::collapse(cx.editor(), inv.view),
    ),
    (
        StaticPlace::Modes(&["project-tree", "live-panel"]),
        "window.side_next",
        "In the project tree (`dir.side`) or Live panel (`live.side`): focus the next section, including folded headers.",
        |cx, inv, _| side::next(cx.editor(), inv.view),
    ),
];

const ASYNC_COMMANDS: [crate::AsyncCommand; 4] = [
    (
        "window.kill_buffer_and_window",
        "Kill the window's buffer and delete the window.",
        kill_buffer_and_window,
    ),
    (
        "window.quit_and_kill",
        "Quit the window as window.quit does and kill its buffer.",
        quit_and_kill,
    ),
    (
        "tab.rename",
        "Rename the current tab; an empty name names it after its buffer again.",
        tab_rename,
    ),
    (
        "tab.switch",
        "Select a tab by name. On empty input, \\<picker>\\[prompt.submit_input] selects the most recently used other tab. A new name opens a tab.",
        tab_switch,
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for (name, doc, handler) in COMMANDS {
        let def = CommandDef::anywhere(name, doc, Handler::Sync(handler));
        reg.command(def)?;
    }
    for (place, name, doc, handler) in SIDE_COMMANDS {
        reg.command(CommandDef::at(place, name, doc, Handler::Sync(handler)))?;
    }
    for (name, doc, handler) in ASYNC_COMMANDS {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(handler)))?;
    }
    Ok(())
}
