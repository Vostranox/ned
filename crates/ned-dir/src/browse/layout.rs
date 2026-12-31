// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Three-pane directory layout, at most one per tab. Leaving restores the saved windows
//! unless the user explicitly deleted a pane.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{FrameId, SubId, UnitId, ViewId};
use ned_complete::preview::{self, Focus};
use ned_core::command::dispatch::{CommandEnd, PostInvocationHook};
use ned_core::event::EventKind;
use ned_core::event::bus::{BufferKinds, Scope, SubOptions, Subscription, subscribe_with};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::value::{Callback, Handle, Value};
use ned_core::view::config::{self, WindowConfig};
use ned_core::view::ops::{self, Place};
use ned_core::view::{Axis, Dedication};
use ned_core::{CmdError, CmdResult, Cx, Editor};

use crate::browse::collapse;
use crate::buffer::{self, entry_at};

const QUIT_COMMAND: &str = "window.quit";

const PARENT_PERCENT: u32 = 11;

const PREVIEW_PERCENT: u32 = 55;

#[derive(Debug)]
struct Layout {
    frame: FrameId,
    saved: WindowConfig,
    listing: ViewId,
    parent: Option<ViewId>,
    preview: ViewId,
}

impl Layout {
    fn panes(&self) -> impl Iterator<Item = ViewId> {
        self.parent.into_iter().chain([self.preview])
    }

    fn fills(&self, ed: &Editor, frame: FrameId, tab: usize) -> bool {
        std::iter::once(self.listing)
            .chain(self.panes())
            .filter_map(|view| ops::locate(ed, view))
            .any(|loc| loc.frame == frame && loc.tab == tab)
    }
}

#[derive(Default)]
struct Layouts(Vec<Layout>);

/// Subscribe only while a layout exists to avoid a core turn on every cursor move.
struct Listening(UnitId);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    Kept,
    /// Also remove the listing window from the restored layout unless it is the only one.
    Deleted,
}

pub(crate) fn toggle(cx: &mut Cx<'_>, view: ViewId) -> CmdResult {
    let ed = cx.editor();
    let loc = ops::locate(ed, view)
        .filter(|l| l.place == Place::Window)
        .ok_or_else(|| CmdError::user("The layout needs a window"))?;
    if let Some(at) = layouts(ed).iter().position(|l| l.fills(ed, loc.frame, loc.tab)) {
        end(cx, at, Ending::Kept);
        return Ok(());
    }
    let listing = ed
        .views
        .get(view)
        .is_some_and(|v| buffer::state(ed, v.buffer).is_some());
    if !listing {
        return Err(CmdError::user("Not a directory listing"));
    }
    begin(cx, view, loc.frame, loc.tab)
}

fn layouts(ed: &Editor) -> &[Layout] {
    ed.ext.get::<Layouts>().map_or(&[], |l| &l.0)
}

fn begin(cx: &mut Cx<'_>, view: ViewId, frame: FrameId, tab: usize) -> CmdResult {
    let ed = cx.editor();
    let saved = ed
        .frames
        .get(frame)
        .and_then(|f| f.tabs.get(tab))
        .map(|t| WindowConfig::of_tab(ed, t))
        .ok_or_else(|| CmdError::user("The layout needs a window"))?;
    let at_root = ed
        .views
        .get(view)
        .and_then(|v| buffer::state(ed, v.buffer))
        .is_some_and(|d| ned_platform::fs::ssh::parent(&d.root).is_none());
    let (parent, preview) = match split(cx, view, frame, at_root) {
        Ok(panes) => panes,
        Err(err) => {
            config::restore(cx.editor(), frame, tab, &saved);
            return Err(err);
        }
    };
    for pane in parent.into_iter().chain([preview]) {
        make_pane(cx, pane);
    }
    let layout = Layout {
        frame,
        saved,
        listing: view,
        parent,
        preview,
    };
    cx.editor().ext.get_or_default::<Layouts>().0.push(layout);
    listen(cx.editor());
    follow(cx, view);
    Ok(())
}

fn listen(ed: &mut Editor) {
    if ed.ext.get::<Listening>().is_some() {
        return;
    }
    let unit = ed.units.open("dir layout");
    let mut reg = Registrar::new(ed, unit, OwnerClass::Base);
    hear(&mut reg, EventKind::ViewSelectionChanged, selection_changed);
    hear(&mut reg, EventKind::ViewVisibleRange, visible_range);
    hear(&mut reg, EventKind::LayoutChanged, layout_changed);
    reg.post_invocation(Rc::new(QuitEnds));
    ed.ext.insert(Listening(unit));
}

fn stop_listening(cx: &mut Cx<'_>) {
    if !layouts(cx.editor()).is_empty() {
        return;
    }
    if let Some(Listening(unit)) = cx.editor().ext.remove::<Listening>() {
        ned_core::unit::rollback(cx, unit);
    }
}

fn split(
    cx: &mut Cx<'_>,
    view: ViewId,
    frame: FrameId,
    at_root: bool,
) -> Result<(Option<ViewId>, ViewId), CmdError> {
    ops::delete_others(cx.editor(), view).map_err(failed)?;
    let cols = width(cx, frame, view);
    let share = |percent: u32| (cols * percent + 50) / 100;
    let preview =
        ops::split(cx, view, Axis::Horizontal, true, Some(share(PREVIEW_PERCENT))).map_err(failed)?;
    let parent = if at_root {
        None
    } else {
        Some(split_parent(cx, view, cols)?)
    };
    Ok((parent, preview))
}

fn failed(err: ops::WindowError) -> CmdError {
    CmdError::user(err.to_string())
}

fn width(cx: &mut Cx<'_>, frame: FrameId, view: ViewId) -> u32 {
    let metrics = ned_core::view::frame::metrics_of(cx, frame);
    let ed = cx.editor();
    let Some(loc) = ops::locate(ed, view) else {
        return 0;
    };
    let cells = ops::window_cells(ed, frame, loc.tab, &metrics);
    let left = cells.iter().map(|(_, c)| c.col).min().unwrap_or(0);
    let right = cells.iter().map(|(_, c)| c.col + c.cols).max().unwrap_or(0);
    right - left
}

fn split_parent(cx: &mut Cx<'_>, view: ViewId, cols: u32) -> Result<ViewId, CmdError> {
    let share = (cols * PARENT_PERCENT + 50) / 100;
    ops::split(cx, view, Axis::Horizontal, false, Some(share)).map_err(failed)
}

fn make_pane(cx: &mut Cx<'_>, pane: ViewId) {
    if let Some(v) = cx.editor().views.get_mut(pane) {
        v.no_other_window = true;
        v.dedicated = Dedication::Strong;
    }
    preview::attach(cx, pane);
}

fn end(cx: &mut Cx<'_>, at: usize, ending: Ending) {
    let Some(layout) = cx.editor().ext.get_mut::<Layouts>().map(|l| l.0.remove(at)) else {
        return;
    };
    for pane in layout.panes() {
        preview::detach(cx, pane);
    }
    stop_listening(cx);
    let ed = cx.editor();
    // Restoring would lose the current buffer, point and scroll position.
    let now = ed
        .views
        .get(layout.listing)
        .map(|v| (v.buffer, v.sels.clone(), v.layout.top()));
    let Some(tab) = restore(ed, &layout) else { return };
    // A layout of a tab the user is not in ends without taking them there.
    let current = ed.frames.get(layout.frame).is_some_and(|f| f.current == tab);
    match (ending, now) {
        (Ending::Kept, Some((buffer, sels, top))) if ed.buffers.get(buffer).is_some() => {
            ed.show_buffer(layout.listing, buffer);
            if let Some(v) = ed.views.get_mut(layout.listing) {
                v.sels = sels;
                v.layout.set_top(top);
            }
            if current {
                let _ = ops::select(ed, layout.listing);
            }
        }
        (Ending::Deleted, _) => {
            let selected = ed
                .frames
                .get(layout.frame)
                .and_then(|f| f.tabs.get(tab))
                .map(|t| t.selected);
            if let Some(window) = selected {
                // The tab's only window stays.
                let _ = ops::delete(ed, window);
            }
        }
        (Ending::Kept, _) => {}
    }
}

/// Restore only the tab with a surviving layout window. The tab itself may have closed.
fn restore(ed: &mut Editor, layout: &Layout) -> Option<usize> {
    let current = ed.frames.get(layout.frame)?.current;
    let tab = std::iter::once(layout.listing)
        .chain(layout.panes())
        .find_map(|view| ops::locate(ed, view).filter(|loc| loc.frame == layout.frame))?
        .tab;
    if tab == current {
        config::restore_current(ed, layout.frame, &layout.saved);
    } else {
        config::restore(ed, layout.frame, tab, &layout.saved);
    }
    Some(tab)
}

fn abandon(cx: &mut Cx<'_>, at: usize) {
    let Some(layout) = cx.editor().ext.get_mut::<Layouts>().map(|l| l.0.remove(at)) else {
        return;
    };
    for pane in layout.panes() {
        preview::detach(cx, pane);
        if is_window(cx.editor(), pane) {
            let _ = ops::delete(cx.editor(), pane);
        }
    }
    stop_listening(cx);
}

fn is_window(ed: &Editor, view: ViewId) -> bool {
    ops::locate(ed, view).is_some_and(|l| l.place == Place::Window)
}

fn follow(cx: &mut Cx<'_>, view: ViewId) {
    let ed = cx.editor();
    let Some(at) = layouts(ed).iter().position(|l| l.listing == view) else {
        return;
    };
    let Some(buf) = ed.views.get(view).map(|v| v.buffer) else {
        return;
    };
    ed.flush(buf);
    let Some(head) = ed.views.get(view).map(|v| v.sels.primary().head) else {
        return;
    };
    let Some(root) = buffer::state(ed, buf).map(|d| d.root.clone()) else {
        return;
    };
    let above = ned_platform::fs::ssh::parent(&root);
    let parent = parent_pane(cx, at, above.is_some());
    let ed = cx.editor();
    let Some(pane) = layouts(ed).get(at).map(|l| l.preview) else {
        return;
    };
    let target: Option<PathBuf> = entry_at(ed, buf, head)
        .map(|(_, tag)| collapse::deepest(ed, buf, &tag.entry).unwrap_or_else(|| tag.entry.path.clone()));
    if let Some(parent) = parent {
        let name: Option<Arc<str>> = root.file_name().map(|n| Arc::from(n.to_string_lossy().as_ref()));
        let focus = name.map_or(Focus::Start, Focus::Entry);
        preview::follow(cx, parent, above.as_deref(), focus);
    }
    preview::follow(cx, pane, target.as_deref(), Focus::Start);
}

fn parent_pane(cx: &mut Cx<'_>, at: usize, wanted: bool) -> Option<ViewId> {
    let (frame, listing, parent) = layouts(cx.editor())
        .get(at)
        .map(|l| (l.frame, l.listing, l.parent))?;
    match (parent, wanted) {
        (Some(pane), false) => {
            // Forgotten first: the deletion's `layout.changed` must not take the layout for a broken one.
            set_parent(cx.editor(), at, None);
            preview::detach(cx, pane);
            let _ = ops::delete(cx.editor(), pane);
            None
        }
        (None, true) => {
            let cols = width(cx, frame, listing);
            let pane = split_parent(cx, listing, cols).ok()?;
            make_pane(cx, pane);
            set_parent(cx.editor(), at, Some(pane));
            Some(pane)
        }
        (parent, _) => parent,
    }
}

fn set_parent(ed: &mut Editor, at: usize, parent: Option<ViewId>) {
    if let Some(layout) = ed.ext.get_mut::<Layouts>().and_then(|l| l.0.get_mut(at)) {
        layout.parent = parent;
    }
}

fn view_of(args: &[Value]) -> Option<ViewId> {
    match args.get(1) {
        Some(Value::Handle(Handle::View(view))) => Some(*view),
        _ => None,
    }
}

fn selection_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(view) = view_of(args)
        && layouts(cx.editor()).iter().any(|l| l.listing == view)
    {
        follow(cx, view);
    }
    Ok(Value::Nil)
}

/// A window can switch listings without moving point, so selection events alone miss visits.
fn visible_range(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(view) = view_of(args) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let Some(at) = layouts(ed).iter().position(|l| l.listing == view) else {
        return Ok(Value::Nil);
    };
    let listing = ed
        .views
        .get(view)
        .is_some_and(|v| buffer::state(ed, v.buffer).is_some());
    if listing {
        follow(cx, view);
    } else {
        end(cx, at, Ending::Kept);
    }
    Ok(Value::Nil)
}

fn layout_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    loop {
        let ed = cx.editor();
        let broken = layouts(ed).iter().enumerate().find_map(|(at, l)| {
            if !is_window(ed, l.listing) {
                Some((at, true))
            } else if l.panes().any(|pane| !is_window(ed, pane)) {
                Some((at, false))
            } else {
                None
            }
        });
        match broken {
            Some((at, true)) => end(cx, at, Ending::Deleted),
            Some((at, false)) => abandon(cx, at),
            None => return Ok(Value::Nil),
        }
    }
}

/// `window.quit` ends the layout even if the window still shows the listing.
struct QuitEnds;

impl PostInvocationHook for QuitEnds {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        let ed = cx.editor();
        let Some(at) = layouts(ed).iter().position(|l| l.listing == inv.view) else {
            return;
        };
        if ed.reg.commands.id(QUIT_COMMAND) != Some(inv.command) {
            return;
        }
        let ending = if is_window(ed, inv.view) {
            Ending::Kept
        } else {
            Ending::Deleted
        };
        end(cx, at, ending);
    }
}

/// Listen across buffer kinds because the listing window can switch to any buffer.
fn hear(
    reg: &mut Registrar<'_>,
    kind: EventKind,
    callback: fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>,
) {
    let owner = reg.unit();
    subscribe_with(
        reg,
        Subscription {
            id: SubId::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(callback)),
            owner,
        },
        SubOptions {
            kinds: Some(BufferKinds::all()),
            about: None,
        },
    );
}
