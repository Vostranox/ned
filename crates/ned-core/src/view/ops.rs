// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Window operations shared by commands, display rules and Lua. Record the layout before the
//! first change and notify routing after changes. Left and right side windows are tree leaves,
//! but operations on main windows must preserve them and leave at least one main window.

use std::collections::HashMap;

use ned_base::{BufferId, ErrorKind, FrameId, Kinded, ViewId};
use ned_display::MetricsTable;

use super::config::WindowConfig;
use super::frame::metrics_of;
use super::history;
use super::side::{self, TabSides};
use super::tab::{self, SideSlot, Tab};
use super::view::{Dedication, View, ViewPosition, ViewRole};
use super::window::{Axis, CellRect, WindowTree, least};
use crate::buffer::BufferKind;
use crate::buffer::kind::Defaults;
use crate::command::def::CmdError;
use crate::command::invocation::Prefix;
use crate::cx::Cx;
use crate::editor::{Editor, RouteChange};
use crate::event::kinds::EventKind;
use crate::redisplay::frame_layout;
use crate::value::{Handle, Value};

/// Keep these states in `Frame::tabs` order.
#[derive(Clone, Debug, Default)]
pub(crate) struct TabState {
    /// The layout before the running command's first change, for the history.
    pub(crate) pending: Option<WindowConfig>,
    /// The layouts left by going back, newest last.
    pub(crate) forward: Vec<WindowConfig>,
    /// When the tab was last made current, on the selection counter.
    pub(crate) used: u64,
    pub(crate) last_popup: Option<(BufferId, Option<u16>)>,
    pub(crate) sides: TabSides,
    temporary: Option<TemporaryTab>,
}

#[derive(Clone, Copy, Debug)]
struct TemporaryTab {
    view: ViewId,
    buffer: BufferId,
    caller: ViewId,
}

#[derive(Debug, Default)]
pub(crate) struct Layouts {
    tick: u64,
    tabs: HashMap<FrameId, Vec<TabState>>,
}

pub(crate) fn frame_deleted(ed: &mut Editor, frame: FrameId) {
    if let Some(layouts) = ed.ext.get_mut::<Layouts>() {
        layouts.tabs.remove(&frame);
    }
}

impl Layouts {
    pub(crate) fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    pub(crate) fn tabs(&mut self, frame: FrameId, count: usize) -> &mut Vec<TabState> {
        let states = self.tabs.entry(frame).or_default();
        states.resize_with(count, TabState::default);
        states
    }

    /// `count` includes the inserted tab.
    pub(crate) fn tab_inserted(&mut self, frame: FrameId, at: usize, count: usize) {
        let states = self.tabs(frame, count.saturating_sub(1));
        states.insert(at.min(states.len()), TabState::default());
    }

    pub(crate) fn all_tabs(&mut self) -> impl Iterator<Item = (&FrameId, &mut Vec<TabState>)> {
        self.tabs.iter_mut()
    }

    pub(crate) fn tab(&mut self, frame: FrameId, at: usize, count: usize) -> Option<&mut TabState> {
        self.tabs(frame, count).get_mut(at)
    }

    pub(crate) fn state(&self, frame: FrameId, at: usize) -> Option<&TabState> {
        self.tabs.get(&frame)?.get(at)
    }

    pub(crate) fn used(&self, frame: FrameId, at: usize) -> u64 {
        self.state(frame, at).map_or(0, |s| s.used)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Place {
    Window,
    /// One of a tab's side slots, below or above its windows.
    Side,
    Float,
    Prompt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Location {
    pub frame: FrameId,
    /// The tab (the frame's current one for floats and prompts).
    pub tab: usize,
    pub place: Place,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum WindowError {
    #[error("no such window")]
    NoWindow,
    #[error("Attempt to delete the sole window")]
    SoleWindow,
    #[error("Window too small for splitting")]
    TooSmall,
    #[error("Cannot split a popup window")]
    Popup,
    #[error("Window is dedicated to its buffer")]
    Dedicated,
    #[error("No resizable window")]
    NotResizable,
    #[error("Cannot split a side window")]
    SideSplit,
    #[error("Cannot make a side window the only window")]
    SideAlone,
}

impl Kinded for WindowError {
    fn kind(&self) -> ErrorKind {
        match self {
            WindowError::NoWindow => ErrorKind::NotFound,
            _ => ErrorKind::Conflict,
        }
    }
}

impl From<WindowError> for CmdError {
    fn from(err: WindowError) -> Self {
        CmdError::user(err.to_string())
    }
}

/// Frames with a frontend, excluding the hidden quick terminal.
pub fn visible_frames(ed: &Editor) -> impl Iterator<Item = &super::Frame> {
    ed.frames.values().filter(move |f| {
        crate::server::frontend_of(ed, f.id).is_some() && !crate::server::quick_hidden(ed, f.id)
    })
}

/// The current tabs' windows and floats, with the focused frame's selected window first.
/// Background loaders use this order so a hidden tab never delays the selected split.
pub fn visible_windows(ed: &Editor) -> Vec<ViewId> {
    let selected = crate::server::current(ed).and_then(|frame| selected(ed, frame));
    let mut views: Vec<_> = selected.into_iter().collect();
    for frame in visible_frames(ed) {
        if let Some(tab) = frame.tab() {
            views.extend(tab.windows().into_iter().filter(|v| Some(*v) != selected));
        }
        views.extend(frame.floats.iter().map(|f| f.view));
    }
    views
}

pub fn visibly_showing(ed: &Editor, buffer: BufferId) -> bool {
    visible_windows(ed)
        .into_iter()
        .any(|id| ed.views.get(id).is_some_and(|v| v.buffer == buffer))
}

pub fn locate(ed: &Editor, view: ViewId) -> Option<Location> {
    for (id, frame) in ed.frames.iter() {
        for (i, tab) in frame.tabs.iter().enumerate() {
            let place = if tab.root.contains(view) {
                Place::Window
            } else if tab.is_side(view) {
                Place::Side
            } else {
                continue;
            };
            return Some(Location {
                frame: id,
                tab: i,
                place,
            });
        }
        if frame.floats.iter().any(|f| f.view == view) {
            return Some(Location {
                frame: id,
                tab: frame.current,
                place: Place::Float,
            });
        }
        if frame
            .echo
            .prompts
            .iter()
            .any(|p| ed.prompts.get(*p).is_some_and(|p| p.view == view))
        {
            return Some(Location {
                frame: id,
                tab: frame.current,
                place: Place::Prompt,
            });
        }
    }
    None
}

pub(crate) fn tab_at(ed: &Editor, loc: Location) -> Option<&Tab> {
    ed.frames.get(loc.frame)?.tabs.get(loc.tab)
}

fn tab_at_mut(ed: &mut Editor, loc: Location) -> Option<&mut Tab> {
    ed.frames.get_mut(loc.frame)?.tabs.get_mut(loc.tab)
}

pub fn selected(ed: &Editor, frame: FrameId) -> Option<ViewId> {
    ed.frames.get(frame)?.tab().map(|t| t.selected)
}

/// Switches tabs if necessary. A slot without room for a row yields focus to a visible window.
pub fn select(ed: &mut Editor, view: ViewId) -> Result<(), WindowError> {
    let loc = locate(ed, view)
        .filter(|l| matches!(l.place, Place::Window | Place::Side))
        .ok_or(WindowError::NoWindow)?;
    if ed.frames.get(loc.frame).is_some_and(|f| f.current != loc.tab) {
        let _ = tab::select_tab(ed, loc.frame, loc.tab);
    }
    let tab = tab_at_mut(ed, loc).ok_or(WindowError::NoWindow)?;
    let changed = tab.selected != view;
    tab.selected = view;
    note_selected(ed, view);
    if changed {
        ed.routing_changed(RouteChange::Focus);
        focus_moved(ed, loc.frame);
    }
    Ok(())
}

/// Deletion and display rules both use selection order to choose a window.
pub(crate) fn note_selected(ed: &mut Editor, view: ViewId) {
    let tick = ed.ext.get_or_default::<Layouts>().next_tick();
    if let Some(v) = ed.views.get_mut(view) {
        v.used = tick;
    }
}

pub(crate) fn focus_moved(ed: &mut Editor, frame: FrameId) {
    if ensure_slot_focus(ed, frame) {
        // Selecting the visible window already sent the focus event.
        return;
    }
    if let Some(view) = ed.focused_view(frame) {
        ed.queue_event(
            EventKind::FocusChanged,
            None,
            vec![Value::Handle(Handle::View(view))],
        );
    }
}

pub(crate) fn layout_changed(ed: &mut Editor, frame: FrameId) {
    ed.routing_changed(RouteChange::Window);
    ensure_slot_focus(ed, frame);
    ed.queue_event(
        EventKind::LayoutChanged,
        None,
        vec![Value::Handle(Handle::Frame(frame))],
    );
}

/// A resize and the next key can arrive in one batch. Move focus as soon as the selected
/// window loses its last cell. Returns whether focus moved.
pub(super) fn ensure_slot_focus(ed: &mut Editor, frame: FrameId) -> bool {
    slot_fallback(ed, frame).is_some_and(|next| select(ed, next).is_ok())
}

fn allocated_windows(ed: &Editor, frame: FrameId) -> Vec<ViewId> {
    let f = &ed.frames[frame];
    let Some(metrics) = f
        .metrics
        .clone()
        .or_else(|| ed.shared_metrics.as_ref().map(|m| m.load_full()))
    else {
        return Vec::new();
    };
    window_cells(ed, frame, f.current, &metrics)
        .into_iter()
        .filter(|(_, r)| r.rows > 0 && r.cols > 0)
        .map(|(view, _)| view)
        .collect()
}

/// A command can still target an unselected pane if it has room in the current tab.
pub fn is_shown(ed: &Editor, view: ViewId) -> bool {
    locate(ed, view).is_some_and(|loc| match loc.place {
        Place::Prompt | Place::Float => true,
        Place::Window | Place::Side => {
            ed.frames[loc.frame].current == loc.tab && allocated_windows(ed, loc.frame).contains(&view)
        }
    })
}

/// Prefer a visible main window. Even a tree leaf can have zero rows in a short frame.
fn slot_fallback(ed: &Editor, frame: FrameId) -> Option<ViewId> {
    let f = ed.frames.get(frame)?;
    let tab = f.tab()?;
    let allocated = allocated_windows(ed, frame);
    if allocated.contains(&tab.selected) {
        return None;
    }
    let visible = allocated.iter().copied();
    let main = |v: &View| !tab.is_side(v.id) && side::find(ed, frame, f.current, v.id).is_none();
    most_recent_view(ed, visible.clone(), main).or_else(|| most_recent_view(ed, visible, |_| true))
}

pub(crate) fn most_recent_view(
    ed: &Editor,
    windows: impl IntoIterator<Item = ViewId>,
    eligible: impl Fn(&View) -> bool,
) -> Option<ViewId> {
    windows
        .into_iter()
        .filter_map(|id| ed.views.get(id))
        .filter(|v| eligible(v))
        .max_by_key(|v| v.used)
        .map(|v| v.id)
}

/// Prefer main windows, then side windows, then side slots.
fn most_recent(ed: &Editor, loc: Location, tab: &Tab, except: Option<ViewId>) -> Option<ViewId> {
    let sides = side::windows(ed, loc.frame, loc.tab);
    let is_side = |v| sides.iter().any(|s| s.view == v);
    let tree = tab.root.views();
    let newest = |want_side: bool| {
        most_recent_view(ed, tree.iter().copied(), |v| {
            Some(v.id) != except && is_side(v.id) == want_side
        })
    };
    newest(false)
        .or_else(|| newest(true))
        .or_else(|| tab.slots().map(|s| s.view).find(|v| Some(*v) != except))
}

/// Prefer unselected full-width windows. Break ties in cyclic order from the selection.
pub fn least_recent(ed: &Editor, tab: &Tab, except: Option<ViewId>) -> Option<ViewId> {
    least_recent_matching(ed, tab, |v| Some(v) != except)
}

pub(super) fn least_recent_matching(
    ed: &Editor,
    tab: &Tab,
    eligible: impl Fn(ViewId) -> bool,
) -> Option<ViewId> {
    let used = |v: &ViewId| ed.views.get(*v).map_or(0, |v| v.used);
    let candidates: Vec<ViewId> = from_selected(tab)
        .into_iter()
        .filter(|v| eligible(*v))
        .filter(|v| {
            ed.views
                .get(*v)
                .is_some_and(|view| view.dedicated == Dedication::None && !view.skipped_by_other())
        })
        .collect();
    let preferred = |v: &ViewId| *v != tab.selected && tab.root.full_width(*v);
    candidates
        .iter()
        .copied()
        .filter(preferred)
        .min_by_key(used)
        .or_else(|| candidates.iter().copied().min_by_key(used))
}

pub(crate) fn from_selected(tab: &Tab) -> Vec<ViewId> {
    let mut views = tab.root.views();
    if let Some(at) = views.iter().position(|v| *v == tab.selected) {
        views.rotate_left(at);
    }
    views
}

/// Frame-specific metrics take precedence. Side slots come last, top before bottom.
pub fn window_cells(
    ed: &Editor,
    frame: FrameId,
    tab: usize,
    metrics: &MetricsTable,
) -> Vec<(ViewId, CellRect)> {
    let Some(f) = ed.frames.get(frame) else {
        return Vec::new();
    };
    let Some(t) = f.tabs.get(tab) else {
        return Vec::new();
    };
    let metrics = f.metrics.as_deref().unwrap_or(metrics);
    let areas = f.areas_of(Some(t), metrics);
    let mut cells = side::fitted(ed, frame, tab, t, areas.windows, metrics).layout(areas.windows);
    for w in side::windows(ed, frame, tab).iter().filter(|w| w.collapsed()) {
        if let Some((_, c)) = cells.iter_mut().find(|(v, _)| *v == w.view) {
            c.rows = c.rows.min(side::header_rows(ed, w.view, metrics));
        }
    }
    cells.extend(areas.top);
    cells.extend(areas.side);
    cells
}

pub fn cells_of(ed: &Editor, view: ViewId, metrics: &MetricsTable) -> Option<CellRect> {
    let loc = locate(ed, view)?;
    window_cells(ed, loc.frame, loc.tab, metrics)
        .into_iter()
        .find(|(v, _)| *v == view)
        .map(|(_, cells)| cells)
}

pub fn body_grid(ed: &Editor, view: ViewId, metrics: &MetricsTable) -> Option<(u32, u32)> {
    let frame = ed.frames.get(locate(ed, view)?.frame)?;
    let metrics = frame.metrics.as_deref().unwrap_or(metrics);
    let cells = cells_of(ed, view, metrics)?;
    let buffer = ed.views.get(view)?.buffer;
    let text = crate::face::scale::buffer_text_metrics(ed, buffer, metrics);
    // The PTY needs its starting width before the terminal has installed its view source.
    let insets = match ed.buffers.get(buffer)?.kind {
        BufferKind::Terminal(_) => [0, frame_layout::right_divider(cells, frame.cells(metrics).0)],
        _ => [frame_layout::fringe_of(frame); 2],
    };
    let mode_line = crate::redisplay::mode_line_rows(ed, view);
    Some(frame_layout::body_of(
        cells,
        metrics,
        text.as_ref().unwrap_or(metrics),
        insets,
        mode_line,
    ))
}

/// Text cell size in pixels after applying the buffer's text scale.
pub fn text_cell(ed: &Editor, view: ViewId, metrics: &MetricsTable) -> Option<(u16, u16)> {
    let frame = ed.frames.get(locate(ed, view)?.frame)?;
    let metrics = frame.metrics.as_deref().unwrap_or(metrics);
    let text = crate::face::scale::buffer_text_metrics(ed, ed.views.get(view)?.buffer, metrics);
    let text = text.as_ref().unwrap_or(metrics);
    Some((text.cell_w, text.cell_h))
}

/// A split command's prefix sizes the original window. `split` takes the new window's size.
pub fn split_after(cx: &mut Cx<'_>, view: ViewId, axis: Axis, prefix: Prefix) -> Result<ViewId, WindowError> {
    let size = match prefix {
        Prefix::None => None,
        other => u32::try_from(other.numeric()).ok().filter(|n| *n > 0),
    };
    let size = size.map(|stays| {
        let metrics = cx.services().metrics.load_full();
        let span = cells_of(cx.editor(), view, &metrics).map_or(0, |c| c.span(axis));
        span.saturating_sub(stays)
    });
    split(cx, view, axis, true, size)
}

/// `Vertical` stacks the windows. Request `size` in cells. The original selection stays put.
pub fn split(
    cx: &mut Cx<'_>,
    view: ViewId,
    axis: Axis,
    after: bool,
    size: Option<u32>,
) -> Result<ViewId, WindowError> {
    split_with(cx, view, axis, after, size, |ed| {
        clone_view(ed, view, ViewRole::Window)
    })
}

/// Restore the selections left by the last view of `buffer`.
pub fn split_showing(
    cx: &mut Cx<'_>,
    view: ViewId,
    axis: Axis,
    after: bool,
    size: Option<u32>,
    buffer: BufferId,
) -> Result<ViewId, WindowError> {
    if cx.editor().buffers.get(buffer).is_none() {
        return Err(WindowError::NoWindow);
    }
    split_with(cx, view, axis, after, size, |ed| {
        let new = open_view(ed, buffer, ViewRole::Window);
        if let Some(v) = ed.views.get_mut(new) {
            v.made_for = Some(buffer);
        }
        Some(new)
    })
}

pub fn splittable(ed: &Editor, view: ViewId, axis: Axis, metrics: &MetricsTable) -> bool {
    locate(ed, view)
        .is_some_and(|l| l.place == Place::Window && side::find(ed, l.frame, l.tab, view).is_none())
        && cells_of(ed, view, metrics).is_some_and(|cells| cells.span(axis) >= 2 * least(axis))
}

fn split_with(
    cx: &mut Cx<'_>,
    view: ViewId,
    axis: Axis,
    after: bool,
    size: Option<u32>,
    make: impl FnOnce(&mut Editor) -> Option<ViewId>,
) -> Result<ViewId, WindowError> {
    let loc = locate(cx.editor(), view).ok_or(WindowError::NoWindow)?;
    let metrics = metrics_of(cx, loc.frame);
    let ed = cx.editor();
    match loc.place {
        Place::Window if side::find(ed, loc.frame, loc.tab, view).is_some() => {
            return Err(WindowError::SideSplit);
        }
        Place::Window => {}
        Place::Side => return Err(WindowError::Popup),
        Place::Float | Place::Prompt => return Err(WindowError::NoWindow),
    }
    let cells = cells_of(ed, view, &metrics).ok_or(WindowError::NoWindow)?;
    let span = cells.span(axis);
    let least = least(axis);
    if span < 2 * least {
        return Err(WindowError::TooSmall);
    }
    let size = size.unwrap_or(span / 2).clamp(least, span - least);
    let share = size as f32 / span as f32;
    tab::before_change_at(ed, loc.frame, loc.tab);
    let new = make(ed).ok_or(WindowError::NoWindow)?;
    let tab = tab_at_mut(ed, loc).ok_or(WindowError::NoWindow)?;
    tab.root.split(view, new, axis, after, share);
    layout_changed(ed, loc.frame);
    Ok(new)
}

pub(crate) fn clone_view(ed: &mut Editor, view: ViewId, role: ViewRole) -> Option<ViewId> {
    let buffer = ed.views.get(view)?.buffer;
    let position = ViewPosition::capture(ed, view)?;
    let new = ed.create_view(buffer, role, 0);
    position.restore(&mut ed.views[new]);
    Some(new)
}

/// Copies the selections and viewport between two live views of the same buffer.
pub(crate) fn copy_position(ed: &mut Editor, from: ViewId, to: ViewId) {
    debug_assert_eq!(ed.views[from].buffer, ed.views[to].buffer);
    if let Some(position) = ViewPosition::capture(ed, from) {
        position.restore(&mut ed.views[to]);
    }
}

/// Keep the buffer alive. A tab cannot lose its last main window.
pub fn delete(ed: &mut Editor, view: ViewId) -> Result<(), WindowError> {
    let loc = locate(ed, view).ok_or(WindowError::NoWindow)?;
    match loc.place {
        Place::Side => {
            close_side(ed, loc, view);
            Ok(())
        }
        Place::Window if side::find(ed, loc.frame, loc.tab, view).is_some() => {
            side::close(ed, loc.frame, loc.tab, view);
            Ok(())
        }
        Place::Window => {
            if tab_at(ed, loc).is_some_and(|t| side::main_count(ed, loc.frame, loc.tab, t) == 1) {
                return Err(WindowError::SoleWindow);
            }
            tab::before_change_at(ed, loc.frame, loc.tab);
            let was_selected = tab_at(ed, loc).is_some_and(|t| t.selected == view);
            side::with_main(ed, loc.frame, loc.tab, |main| {
                main.remove(view);
            });
            close_view(ed, view);
            if was_selected {
                reselect(ed, loc, None);
            }
            layout_changed(ed, loc.frame);
            Ok(())
        }
        Place::Float | Place::Prompt => Err(WindowError::NoWindow),
    }
}

pub(crate) fn close_side(ed: &mut Editor, loc: Location, view: ViewId) {
    let Some(top) = tab_at(ed, loc).and_then(|t| t.slot_of(view)) else {
        return;
    };
    tab::before_change_at(ed, loc.frame, loc.tab);
    let Some(tab) = tab_at_mut(ed, loc) else {
        return;
    };
    let Some(slot) = tab.slot_mut(top).take() else {
        return;
    };
    let was_selected = tab.selected == slot.view;
    let count = ed.frames.get(loc.frame).map_or(0, |f| f.tabs.len());
    let buffer = ed.views.get(slot.view).map(|v| v.buffer);
    // The top slot is no popup: `popup.toggle` shows the bottom one's buffer again.
    if !top && let Some(state) = ed.ext.get_or_default::<Layouts>().tab(loc.frame, loc.tab, count) {
        state.last_popup = buffer.map(|b| (b, slot.fit.is_none().then_some(slot.rows)));
    }
    close_view(ed, slot.view);
    if was_selected {
        reselect(ed, loc, None);
    }
    layout_changed(ed, loc.frame);
}

pub(crate) fn reselect_in(ed: &mut Editor, frame: FrameId, index: usize) {
    let loc = Location {
        frame,
        tab: index,
        place: Place::Window,
    };
    reselect(ed, loc, None);
}

fn reselect(ed: &mut Editor, loc: Location, except: Option<ViewId>) {
    let Some(next) = tab_at(ed, loc).and_then(|t| most_recent(ed, loc, t, except)) else {
        return;
    };
    if let Some(tab) = tab_at_mut(ed, loc) {
        tab.selected = next;
    }
    note_selected(ed, next);
    ed.routing_changed(RouteChange::Focus);
    focus_moved(ed, loc.frame);
}

/// Keep side windows. From a side slot, move its buffer into the most recently used main
/// window before closing the other main windows and slots.
pub fn delete_others(ed: &mut Editor, view: ViewId) -> Result<(), WindowError> {
    let loc = locate(ed, view).ok_or(WindowError::NoWindow)?;
    let keep = match loc.place {
        Place::Window if side::find(ed, loc.frame, loc.tab, view).is_some() => {
            return Err(WindowError::SideAlone);
        }
        Place::Window => view,
        Place::Side => {
            let buffer = ed
                .views
                .get(view)
                .map(|v| v.buffer)
                .ok_or(WindowError::NoWindow)?;
            let main = tab_at(ed, loc)
                .and_then(|t| most_recent(ed, loc, t, Some(view)))
                .ok_or(WindowError::NoWindow)?;
            let position = ViewPosition::capture(ed, view).ok_or(WindowError::NoWindow)?;
            let main = show(ed, main, buffer)?;
            position.restore(&mut ed.views[main]);
            main
        }
        Place::Float | Place::Prompt => return Err(WindowError::NoWindow),
    };
    tab::before_change_at(ed, loc.frame, loc.tab);
    let sides = side::windows(ed, loc.frame, loc.tab).to_vec();
    let tab = tab_at_mut(ed, loc).ok_or(WindowError::NoWindow)?;
    let others: Vec<ViewId> = tab
        .windows()
        .into_iter()
        .filter(|v| *v != keep && !sides.iter().any(|s| s.view == *v))
        .collect();
    tab.root = super::window::WindowTree::Leaf(keep);
    tab.side = None;
    tab.top = None;
    let moved = tab.selected != keep;
    tab.selected = keep;
    if !sides.is_empty() {
        // The side windows go back around the window that stays.
        side::with_main(ed, loc.frame, loc.tab, |_| {});
    }
    for other in others {
        close_view(ed, other);
    }
    note_selected(ed, keep);
    if moved {
        ed.routing_changed(RouteChange::Focus);
        focus_moved(ed, loc.frame);
    }
    layout_changed(ed, loc.frame);
    Ok(())
}

/// Include the focused window even if skipped. Leaving a prompt keeps its session open.
pub fn other(ed: &mut Editor, frame: FrameId, count: i64) -> Option<ViewId> {
    let f = ed.frames.get(frame)?;
    let prompt = f
        .echo
        .prompts
        .last()
        .and_then(|p| ed.prompts.get(*p))
        .map(|p| p.view);
    let current = ed.focused_view(frame)?;
    let order: Vec<ViewId> = f
        .tab()?
        .windows()
        .into_iter()
        .filter(|v| *v == current || ed.views.get(*v).is_some_and(|view| !view.skipped_by_other()))
        .chain(prompt)
        .collect();
    let at = order.iter().position(|v| *v == current).unwrap_or(0);
    let len = i64::try_from(order.len()).ok()?;
    if len == 0 {
        return None;
    }
    // Reduced first, so no count overflows the sum.
    let index = (i64::try_from(at).ok()? + count.rem_euclid(len)).rem_euclid(len);
    let next = *order.get(usize::try_from(index).ok()?)?;
    let into_prompt = Some(next) == prompt;
    if !into_prompt {
        select(ed, next).ok()?;
    }
    let echo = &mut ed.frames.get_mut(frame)?.echo;
    let away = prompt.is_some() && !into_prompt;
    if echo.away != away {
        echo.away = away;
        ed.routing_changed(RouteChange::Focus);
        focus_moved(ed, frame);
    }
    ed.focused_view(frame)
}

pub fn balance(ed: &mut Editor, frame: FrameId) {
    change_main(ed, frame, WindowTree::balance);
}

pub fn rotate(ed: &mut Editor, frame: FrameId) {
    change_main(ed, frame, WindowTree::rotate);
}

fn common_main_tab(ed: &Editor, a: ViewId, b: ViewId) -> Result<Location, WindowError> {
    let loc = locate(ed, a)
        .filter(|l| l.place == Place::Window)
        .ok_or(WindowError::NoWindow)?;
    let is_side = |v| side::find(ed, loc.frame, loc.tab, v).is_some();
    if locate(ed, b) != Some(loc) || is_side(a) || is_side(b) {
        return Err(WindowError::NoWindow);
    }
    Ok(loc)
}

/// Selection moves with the buffer. Jump histories stay with the window positions.
pub fn swap(ed: &mut Editor, a: ViewId, b: ViewId) -> Result<(), WindowError> {
    let loc = common_main_tab(ed, a, b)?;
    tab::before_change_at(ed, loc.frame, loc.tab);
    let tab = tab_at_mut(ed, loc).ok_or(WindowError::NoWindow)?;
    if !tab.root.swap(a, b) {
        return Err(WindowError::NoWindow);
    }
    super::jumps::swapped(ed, a, b);
    layout_changed(ed, loc.frame);
    Ok(())
}

pub(crate) fn place_left_of(cx: &mut Cx<'_>, left: ViewId, right: ViewId) -> Result<(), WindowError> {
    if left == right {
        return Err(WindowError::NoWindow);
    }
    let loc = common_main_tab(cx.editor(), left, right)?;
    let metrics = metrics_of(cx, loc.frame);
    let ed = cx.editor();
    let cells = window_cells(ed, loc.frame, loc.tab, &metrics);
    let area = |v| cells.iter().find(|(id, _)| *id == v).map(|(_, area)| *area);
    let a = area(left).ok_or(WindowError::NoWindow)?;
    let b = area(right).ok_or(WindowError::NoWindow)?;
    if a.row == b.row && a.rows == b.rows {
        if a.col + a.cols == b.col {
            return Ok(());
        }
        if b.col + b.cols == a.col {
            // Unlike `swap`, each window keeps its own jump history, as when it is moved below.
            tab::before_change_at(ed, loc.frame, loc.tab);
            if !tab_at_mut(ed, loc)
                .ok_or(WindowError::NoWindow)?
                .root
                .swap(left, right)
            {
                return Err(WindowError::NoWindow);
            }
            layout_changed(ed, loc.frame);
            return Ok(());
        }
    }
    if b.cols < 2 * least(Axis::Horizontal) {
        return Err(WindowError::TooSmall);
    }
    tab::before_change_at(ed, loc.frame, loc.tab);
    side::with_main(ed, loc.frame, loc.tab, |tree| {
        tree.remove(left);
        tree.split(right, left, Axis::Horizontal, false, 0.5);
    });
    layout_changed(ed, loc.frame);
    Ok(())
}

pub fn widen(ed: &mut Editor, view: ViewId) {
    let Some(v) = ed.views.get_mut(view) else {
        return;
    };
    let (buffer, Some((start, end))) = (v.buffer, v.clip.take()) else {
        return;
    };
    ed.flush(buffer);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        let anchors = &mut b.derived().anchors;
        anchors.release(start);
        anchors.release(end);
    }
}

fn change_main(ed: &mut Editor, frame: FrameId, change: impl FnOnce(&mut WindowTree)) {
    let Some(index) = ed
        .frames
        .get(frame)
        .filter(|f| f.tab().is_some())
        .map(|f| f.current)
    else {
        return;
    };
    tab::before_change(ed, frame);
    side::with_main(ed, frame, index, change);
    layout_changed(ed, frame);
}

/// Keep the caller's whole layout intact when there is no room for a popup.
pub fn temporary_tab(ed: &mut Editor, frame: FrameId, buffer: BufferId) -> Option<ViewId> {
    let caller = selected(ed, frame)?;
    let index = tab::new_tab(ed, frame, None, buffer).ok()?;
    let view = selected(ed, frame)?;
    let count = ed.frames.get(frame)?.tabs.len();
    let state = ed.ext.get_or_default::<Layouts>().tab(frame, index, count)?;
    state.temporary = Some(TemporaryTab { view, buffer, caller });
    Some(view)
}

fn quit_temporary_tab(ed: &mut Editor, loc: Location, view: ViewId) -> bool {
    let Some(temp) = ed
        .ext
        .get::<Layouts>()
        .and_then(|layouts| layouts.state(loc.frame, loc.tab))
        .and_then(|state| state.temporary)
    else {
        return false;
    };
    // A named tab or one used for other windows or buffers now belongs to the user.
    if temp.view != view
        || !ed.views.get(view).is_some_and(|v| {
            v.buffer == temp.buffer && v.history.previous.is_empty() && v.history.next.is_empty()
        })
        || !tab_at(ed, loc).is_some_and(|tab| tab.explicit_name.is_none() && tab.windows() == [view])
    {
        return false;
    }
    let current = selected(ed, loc.frame) == Some(view);
    if tab::close_tab(ed, loc.frame, loc.tab).is_err() {
        return false;
    }
    if current && locate(ed, temp.caller).is_some_and(|at| at.frame == loc.frame) {
        let _ = select(ed, temp.caller);
    }
    true
}

#[derive(Default)]
struct PopupReturns(HashMap<ViewId, PopupReturn>);

struct PopupReturn {
    caller: ViewId,
    source: BufferId,
    displaced: BufferId,
}

/// A report can reuse a split. Keep its return path with the report so jumping
/// back and forward in that split doesn't replace it with the jump destination.
pub fn remember_popup_caller(ed: &mut Editor, view: ViewId, caller: ViewId) {
    if view != caller
        && let Some(window) = ed.views.get(view)
        && window.made_for != Some(window.buffer)
        && let Some(origin) = ed.views.get(caller)
        && origin.buffer != window.buffer
        && let Some(previous) = window.history.previous.last()
        && let Some(buffer) = ed.buffers.get_mut(window.buffer)
    {
        let returns = &mut buffer.ext.get_or_default::<PopupReturns>().0;
        returns.retain(|id, _| ed.views.contains_key(*id));
        let place = PopupReturn {
            caller,
            source: origin.buffer,
            displaced: previous.buffer,
        };
        returns.insert(view, place);
    }
}

fn popup_return(ed: &mut Editor, loc: Location, view: ViewId) -> Option<(ViewId, usize)> {
    let window = ed.views.get(view)?;
    let returns = ed.buffers.get_mut(window.buffer)?.ext.get_mut::<PopupReturns>()?;
    let popup = returns.0.remove(&view)?;
    let previous = &window.history.previous;
    // A different visit in either window supersedes the report's return path.
    let last = previous.last()?.buffer;
    if (last != popup.displaced && last != popup.source)
        || selected(ed, loc.frame) != Some(view)
        || !tab_at(ed, loc)?.shows(popup.caller)
        || ed.views.get(popup.caller)?.buffer != popup.source
        || ed.buffers.get(popup.displaced).is_none()
    {
        return None;
    }
    let index = previous
        .iter()
        .rposition(|entry| entry.buffer == popup.displaced)?;
    Some((popup.caller, index))
}

/// Keep the buffer alive. Close a window or temporary tab opened for this buffer.
pub fn quit(ed: &mut Editor, view: ViewId) -> Result<(), WindowError> {
    let loc = locate(ed, view).ok_or(WindowError::NoWindow)?;
    let buffer = ed.views.get(view).ok_or(WindowError::NoWindow)?.buffer;
    let mut returned_to_caller = false;
    if let Some((origin, place)) = ed.views[view].quit_to.take() {
        if origin == view {
            if place.restore(ed, view).is_ok() {
                return Ok(());
            }
        } else if selected(ed, loc.frame) == Some(view)
            && tab_at(ed, loc).is_some_and(|tab| tab.shows(origin))
            && ed.views.get(origin).is_some_and(|v| v.buffer == place.buffer)
        {
            // The caller stayed visible. Keep any movement there since the visit.
            select(ed, origin)?;
            returned_to_caller = true;
        }
    }
    match loc.place {
        Place::Side => {
            close_side(ed, loc, view);
            Ok(())
        }
        Place::Window if side::find(ed, loc.frame, loc.tab, view).is_some() => {
            side::quit(ed, loc.frame, loc.tab, view);
            Ok(())
        }
        Place::Window if quit_temporary_tab(ed, loc, view) => Ok(()),
        Place::Window => {
            if let Some((caller, index)) = popup_return(ed, loc, view) {
                select(ed, caller)?;
                let entry = ed.views[view].history.previous.remove(index);
                history::show_again(ed, view, &entry);
                return Ok(());
            }
            let alone = tab_at(ed, loc).is_none_or(|t| side::main_count(ed, loc.frame, loc.tab, t) == 1);
            let v = ed.views.get_mut(view).ok_or(WindowError::NoWindow)?;
            if v.made_for == Some(buffer) && !alone {
                return delete(ed, view);
            }
            if returned_to_caller && let Some(previous) = v.history.previous.pop() {
                // The displaced buffer may be hidden from normal buffer cycling.
                history::show_again(ed, view, &previous);
            } else {
                let _ = history::give_up(ed, view);
            }
            Ok(())
        }
        Place::Float | Place::Prompt => Err(WindowError::NoWindow),
    }
}

/// Unlike [`quit`], this can kill an eligible buffer unless `bury` is set. Keep panel
/// buffers for `window.side_toggle`.
pub fn quit_window(cx: &mut Cx<'_>, view: ViewId, bury: bool) -> Result<(), WindowError> {
    let buffer = cx
        .editor()
        .views
        .get(view)
        .map(|v| v.buffer)
        .ok_or(WindowError::NoWindow)?;
    let panel = side::side_of(cx.editor(), view).is_some();
    let kill = !bury && !panel && quit_kills(cx, buffer);
    quit(cx.editor(), view)?;
    let ed = cx.editor();
    // Exclude the quitting window. If it had no alternative, killing the buffer supplies one.
    let still_shown = ed.views.iter().any(|(id, v)| {
        id != view
            && v.buffer == buffer
            && locate(ed, id).is_some_and(|l| matches!(l.place, Place::Window | Place::Side))
    });
    if kill && !still_shown {
        ed.kill_buffer(buffer);
    }
    Ok(())
}

/// Quitting a hidden tool buffer must still protect unsaved files, list edits, drafts and running jobs.
pub fn quit_kills(cx: &mut Cx<'_>, buffer: BufferId) -> bool {
    let running = cx
        .services()
        .jobs
        .list()
        .iter()
        .any(|job| job.owner == ned_proc::Owner::Buffer(buffer));
    let ed = cx.editor();
    ed.flush(buffer);
    let Some(b) = ed.buffers.get(buffer) else {
        return false;
    };
    let kept_kind = matches!(
        b.kind,
        BufferKind::Scratch | BufferKind::Log | BufferKind::Prompt(_) | BufferKind::Terminal(_)
    );
    let unsaved = b.unsaved_file() || crate::list::editable::unwritten_text(b).is_some();
    let view = ed.view_showing(buffer).unwrap_or_default();
    let buried_modes = crate::option::opt(ed, QUIT_BURIES_MODES, buffer, view);
    let derives = |modes: &[std::sync::Arc<str>]| {
        modes.iter().any(|m| {
            crate::mode::named(ed, m)
                .is_some_and(|mode| crate::mode::def::derived_p(&ed.reg.modes, b.major, mode))
        })
    };
    !running
        && !kept_kind
        && !unsaved
        && !derives(&buried_modes)
        && super::history::hidden(ed, buffer, &Defaults::of(ed))
        && crate::session::recipe::agent_draft(ed, buffer).is_none()
}

crate::declare_options! {
    /// The modes whose buffers `\<list>\[window.quit]` buries though buffer cycling hides them: listings to come back to, as
    /// directories and git's status are. Adding `compile-output` keeps build output and the
    /// lists of `results`, which derives from it, for `\[locus.next]` after `\<list>\[window.quit]`.
    pub QUIT_BURIES_MODES: Vec<std::sync::Arc<str>> = "buffers.quit_buries_modes",
        default vec![
            std::sync::Arc::from("dir"),
            std::sync::Arc::from("git-status"),
        ],
        scopes GLOBAL,
        type crate::option::OptType::List(Box::new(crate::option::OptType::Mode));
}

pub(crate) fn install(
    reg: &mut crate::registry::Registrar<'_>,
) -> Result<(), crate::registry::RegisterError> {
    install_options(reg)
}

/// A collapsed side window prevents vertical resizing in its column.
pub fn resize(cx: &mut Cx<'_>, view: ViewId, axis: Axis, delta: i32) -> Result<(), WindowError> {
    let loc = locate(cx.editor(), view)
        .filter(|l| l.place == Place::Window)
        .ok_or(WindowError::NoWindow)?;
    let metrics = metrics_of(cx, loc.frame);
    let ed = cx.editor();
    let frame = ed.frames.get(loc.frame).ok_or(WindowError::NoWindow)?;
    let area = frame.areas_of(frame.tabs.get(loc.tab), &metrics).windows;
    let mut root = tab_at(ed, loc)
        .map(|t| side::fitted(ed, loc.frame, loc.tab, t, area, &metrics).into_owned())
        .ok_or(WindowError::NoWindow)?;
    if axis == Axis::Vertical
        && side::side_of(ed, view).is_some_and(|w| {
            side::windows(ed, loc.frame, loc.tab)
                .iter()
                .any(|s| s.side == w.side && s.collapsed())
        })
    {
        return Err(WindowError::NotResizable);
    }
    if !root.resize(view, axis, delta, area) {
        return Err(WindowError::NotResizable);
    }
    tab::before_change_at(ed, loc.frame, loc.tab);
    // Remember the new sizes so the next fit preserves the user's resize.
    match axis {
        Axis::Horizontal => side::note_widths(ed, loc.frame, loc.tab, &root, area),
        Axis::Vertical => side::note_rows(ed, loc.frame, loc.tab, view, &root, area),
    };
    if let Some(tab) = tab_at_mut(ed, loc) {
        tab.root = root;
    }
    layout_changed(ed, loc.frame);
    Ok(())
}

/// Use the returned view. A side window that keeps its buffer redirects to a selected main window.
pub fn show(ed: &mut Editor, view: ViewId, buffer: BufferId) -> Result<ViewId, WindowError> {
    if let Some(main) = side::rerouted(ed, view, buffer) {
        let shown = show(ed, main, buffer)?;
        select(ed, shown)?;
        return Ok(shown);
    }
    let v = ed.views.get(view).ok_or(WindowError::NoWindow)?;
    if ed.buffers.get(buffer).is_none() {
        return Err(WindowError::NoWindow);
    }
    if v.buffer == buffer {
        return Ok(view);
    }
    if v.dedicated == Dedication::Strong {
        return Err(WindowError::Dedicated);
    }
    if let Some(loc) = locate(ed, view).filter(|l| matches!(l.place, Place::Window | Place::Side)) {
        tab::before_change_at(ed, loc.frame, loc.tab);
    }
    super::history::record(ed, view);
    Ok(ed.show_buffer(view, buffer))
}

pub(crate) fn open_view(ed: &mut Editor, buffer: BufferId, role: ViewRole) -> ViewId {
    ed.flush(buffer);
    let sels = ed.buffers.get_mut(buffer).and_then(|b| b.last_sels.take());
    let view = ed.create_view(buffer, role, 0);
    if let (Some(sels), Some(v)) = (sels, ed.views.get_mut(view)) {
        v.sels = sels;
    }
    view
}

/// A buffer can release display-only state as soon as its last view leaves.
pub struct OnHidden(pub fn(&mut crate::Buffer));

pub(crate) fn left_buffer(ed: &mut Editor, buffer: BufferId) {
    if let Some(&OnHidden(hidden)) = ed.buffers.get(buffer).and_then(|b| b.ext.get::<OnHidden>())
        && ed.view_showing(buffer).is_none()
        && let Some(b) = ed.buffers.get_mut(buffer)
    {
        hidden(b);
    }
}

/// Save selections for the next view unless this was a preview.
pub fn close_view(ed: &mut Editor, view: ViewId) {
    let Some(buffer) = ed.views.get(view).map(|v| v.buffer) else {
        return;
    };
    ed.flush(buffer);
    if let Some(v) = ed.views.remove(view)
        && v.role != ViewRole::Preview
        && let Some(b) = ed.buffers.get_mut(buffer)
    {
        b.last_sels = Some(v.sels);
    }
    ed.view_closed(view);
    left_buffer(ed, buffer);
}

/// Call before removing the buffer. Prompts manage their own views.
pub fn buffer_killed(ed: &mut Editor, buffer: BufferId) {
    super::config::unzoom_buffer(ed, buffer);
    let showing: Vec<ViewId> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buffer)
        .map(|(id, _)| id)
        .collect();
    for view in showing {
        match locate(ed, view).map(|l| (l, l.place)) {
            Some((loc, Place::Window)) => replace_in_window(ed, loc, view, buffer),
            Some((loc, Place::Side)) => close_side(ed, loc, view),
            Some((_, Place::Float)) => {
                super::float::close(ed, view);
            }
            Some((_, Place::Prompt)) | None => {}
        }
    }
    for (_, v) in ed.views.iter_mut() {
        v.history.previous.retain(|e| e.buffer != buffer);
        v.history.next.retain(|e| e.buffer != buffer);
    }
}

fn replace_in_window(ed: &mut Editor, loc: Location, view: ViewId, buffer: BufferId) {
    let dedicated = ed
        .views
        .get(view)
        .is_some_and(|v| v.dedicated != Dedication::None);
    let alone = tab_at(ed, loc).is_none_or(|t| t.root.count() == 1);
    if dedicated && !alone && delete(ed, view).is_ok() {
        return;
    }
    let next = after_kill(ed, view, buffer);
    ed.show_buffer(view, next);
    if let Some(v) = ed.views.get_mut(view) {
        v.seen = None;
    }
}

/// If only hidden buffers remain, prefer this window's history over other windows' choices.
fn after_kill(ed: &mut Editor, view: ViewId, buffer: BufferId) -> BufferId {
    use super::history::{Leaving, hidden, skips_hidden};
    let skip = skips_hidden(ed, Leaving::GiveUp, buffer, view);
    let defaults = Defaults::of(ed);
    let frame = locate(ed, view).map(|loc| loc.frame);
    let allowed = frame.and_then(|frame| crate::space::filter(ed, frame));
    let alive = |ed: &Editor, b: BufferId| {
        b != buffer && ed.buffers.get(b).is_some() && allowed.is_none_or(|held| held.contains(&b))
    };
    let shown = |ed: &Editor, b: BufferId| alive(ed, b) && !(skip && hidden(ed, b, &defaults));
    let newest = |ed: &Editor, wanted: &dyn Fn(&Editor, BufferId) -> bool| {
        let v = ed.views.get(view)?;
        v.history
            .previous
            .iter()
            .rev()
            .map(|e| e.buffer)
            .find(|b| wanted(ed, *b))
    };
    let listed = |ed: &Editor| {
        ed.buffers
            .iter()
            .find(|(id, b)| !b.props.is_internal() && shown(ed, *id))
            .map(|(id, _)| id)
    };
    newest(ed, &shown)
        .or_else(|| listed(ed))
        .or_else(|| newest(ed, &alive))
        .or_else(|| {
            ed.buffers
                .iter()
                .find(|(b, entry)| !entry.props.is_internal() && alive(ed, *b))
                .map(|(b, _)| b)
        })
        .unwrap_or_else(|| empty_replacement(ed, Some(buffer)))
}

pub(crate) fn fallback_buffer(ed: &Editor, except: Option<BufferId>) -> Option<BufferId> {
    ed.buffers
        .iter()
        .find(|(id, b)| Some(*id) != except && !b.props.is_internal())
        .map(|(id, _)| id)
}

pub(crate) fn fallback_or_scratch(ed: &mut Editor, except: Option<BufferId>) -> BufferId {
    fallback_buffer(ed, except).unwrap_or_else(|| empty_replacement(ed, except))
}

/// A fresh document in the directory of the buffer leaving the window.
pub fn empty_replacement(ed: &mut Editor, leaving: Option<BufferId>) -> BufferId {
    let dir = leaving
        .and_then(|b| ed.buffers.get(b))
        .map(|b| b.dir.clone())
        .unwrap_or_default();
    let buffer = crate::files::context::empty_document(ed, dir);
    ed.queue_event(EventKind::BufferCreated, Some(buffer), Vec::new());
    buffer
}

/// Repair missing views before redisplay, then record the batch's buffer switches.
pub(crate) fn sweep(ed: &mut Editor) {
    let damaged: Vec<(FrameId, usize)> = ed
        .frames
        .iter()
        .flat_map(|(id, f)| {
            f.tabs
                .iter()
                .enumerate()
                .filter(|(_, t)| !intact(ed, t))
                .map(move |(i, _)| (id, i))
        })
        .collect();
    for (frame, index) in damaged {
        repair(ed, frame, index);
    }
    for (_, frame) in ed.frames.iter_mut() {
        let views = &ed.views;
        frame.floats.retain(|f| views.contains_key(f.view));
    }
    let switched = super::history::note_switches(ed);
    crate::prompt::messages::opened(ed, &switched);
}

fn intact(ed: &Editor, tab: &Tab) -> bool {
    let alive = |v: ViewId| ed.views.contains_key(v);
    alive(tab.selected) && tab.slots().all(|s| alive(s.view)) && tab.root.all(&mut |v| alive(v))
}

fn repair(ed: &mut Editor, frame: FrameId, index: usize) {
    let loc = Location {
        frame,
        tab: index,
        place: Place::Window,
    };
    let sides: Vec<ViewId> = side::windows(ed, frame, index).iter().map(|s| s.view).collect();
    side::forget_dead(ed, frame, index);
    let Some(tab) = tab_at(ed, loc) else {
        return;
    };
    let gone = |slot: Option<SideSlot>| slot.is_some_and(|s| !ed.views.contains_key(s.view));
    let (side_gone, top_gone) = (gone(tab.side), gone(tab.top));
    let views = tab.root.views();
    let dead: Vec<ViewId> = views
        .iter()
        .copied()
        .filter(|v| !ed.views.contains_key(*v))
        .collect();
    let mains = views.iter().filter(|v| !sides.contains(v)).count();
    let dead_mains = dead.iter().filter(|v| !sides.contains(v)).count();
    // A tab whose main windows are all gone gets a new one in the place of the first.
    let mut replacement = if dead_mains == mains {
        let buffer = fallback_or_scratch(ed, None);
        Some(ed.create_view(buffer, ViewRole::Window, 0))
    } else {
        None
    };
    let Some(tab) = tab_at_mut(ed, loc) else {
        return;
    };
    if side_gone {
        tab.side = None;
    }
    if top_gone {
        tab.top = None;
    }
    for view in &dead {
        let main = !sides.contains(view);
        match replacement.take_if(|_| main) {
            Some(new) => {
                tab.root.replace(*view, new);
            }
            None => {
                tab.root.remove(*view);
            }
        }
    }
    let selected_alive = ed
        .views
        .contains_key(tab_at(ed, loc).map_or_else(ViewId::default, |t| t.selected));
    if !selected_alive {
        reselect(ed, loc, None);
    }
    layout_changed(ed, frame);
}
