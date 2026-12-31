// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Visiting a live buffer and returning to the edit that started the trip.

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, FrameId, ViewId, WireId};
use ned_core::command::def::{CmdResult, CommandDef, Handler};
use ned_core::command::invocation::Invocation;
use ned_core::option::{OptType, opt};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::session::restore;
use ned_core::space::{self, SpaceId};
use ned_core::view::history::SavedPlace;
use ned_core::view::{Dedication, DisplayParams, Fit, Tab, WINDOW_CLOSED, display_rule, ops, side, tab};
use ned_core::{Callback, CmdError, Cx, Editor, Value, server};

use crate::acp::permission;
use crate::git::Place;
use crate::hub;
use crate::notify::Decision;
use crate::session::{AgentSession, AgentState, Surface};

ned_core::declare_options! {
    /// Agent states to show as dots on the right of the mode line. An empty list hides the dots.
    pub AGENT_STATES: Vec<Arc<str>> = "modeline.agent_states",
        default state_names(), scopes GLOBAL, flags PERSIST,
        type OptType::List(Box::new(OptType::Enum(state_names().into()))),
        example vec![Arc::from("waiting"), Arc::from("error")];
}

fn state_names() -> Vec<Arc<str>> {
    ["working", "waiting", "error", "done"].map(Arc::from).to_vec()
}

type RequestKey = (Instant, u64);

fn key(s: &AgentSession) -> RequestKey {
    (s.since, s.id.to_wire())
}

struct LastWait(RequestKey);

#[derive(Clone, Copy)]
pub(crate) enum Jump {
    Waiting,
    Attention,
    Question(Option<Decision>),
}

pub(crate) fn waiting_buffer(ed: &Editor, s: &AgentSession) -> Option<BufferId> {
    if let Some(review) = hub::acp_ref(ed, s.id).and_then(|link| link.reviews.first())
        && permission::open(ed, s.id).is_none()
    {
        return Some(review.buffer);
    }
    s.attention_buffer(ed)
}

/// An unresolved wait stays in the keyboard queue whenever its window is no longer selected.
fn next(ed: &Editor, jump: Jump) -> Option<(&AgentSession, BufferId)> {
    let mut sessions = hub::each(ed).peekable();
    sessions.peek()?;
    let selected = hub::selected_buffer(ed);
    let enabled = match jump {
        Jump::Waiting | Jump::Question(_) => None,
        Jump::Attention => Some(opt(ed, AGENT_STATES, BufferId::default(), ViewId::default())),
    };
    let includes = |name| {
        enabled
            .as_ref()
            .is_none_or(|names| names.iter().any(|n| &**n == name))
    };
    let last = ed.ext.get::<LastWait>().map(|l| l.0);
    let mut best = None;
    let mut best_order = None;
    for s in sessions {
        let order = match s.state {
            AgentState::Blocked if includes("waiting") => {
                (0, last.is_some_and(|last| key(s) <= last), key(s))
            }
            AgentState::Error if enabled.is_some() && !s.seen && includes("error") => (1, false, key(s)),
            AgentState::Done if enabled.is_some() && !s.seen && includes("done") => (2, false, key(s)),
            _ => continue,
        };
        if best_order.is_none_or(|old| order < old)
            && let Some(b) = waiting_buffer(ed, s)
            && selected != Some(b)
            && ed.buffers.get(b).is_some()
        {
            best = Some((s, b));
            best_order = Some(order);
        }
    }
    best
}

/// A window that had focus before Live selected another one. Its siblings identify the
/// original tab even if earlier tabs move or the original window closes.
struct Focus {
    frame: FrameId,
    space: SpaceId,
    view: ViewId,
    siblings: Vec<ViewId>,
    popup: Option<DisplayParams>,
}

impl Focus {
    fn capture(ed: &Editor, view: ViewId) -> Option<Self> {
        let loc = ops::locate(ed, view)?;
        let tab = ed.frames.get(loc.frame)?.tabs.get(loc.tab)?;
        let popup = tab.side.filter(|s| s.view == view).map(|slot| DisplayParams {
            height: slot.fit.map_or(Fit::MaxRows(slot.rows), |fit| fit.fit),
            select: tab.selected == view,
            no_other_window: ed.views[view].skipped_by_other(),
            dedicated: ed.views[view].dedicated != Dedication::None,
        });
        Some(Self {
            frame: loc.frame,
            space: space::space_of(ed, loc.frame),
            view,
            siblings: tab.windows(),
            popup,
        })
    }

    fn window_in_tab(&self, ed: &Editor) -> Option<ViewId> {
        let in_frame = |view| ops::locate(ed, view).is_some_and(|loc| loc.frame == self.frame);
        if in_frame(self.view) {
            return Some(self.view);
        }
        let sibling = self.siblings.iter().copied().find(|v| in_frame(*v))?;
        side::main_window(ed, sibling)
    }

    fn restore(&self, cx: &mut Cx<'_>, place: Option<&SavedPlace>) -> Option<ViewId> {
        let ed = cx.editor();
        let frame = if ed.frames.contains_key(self.frame) {
            self.frame
        } else if self.popup.is_some() {
            return None;
        } else {
            let view = side::main_window(ed, ops::selected(ed, ed.focused_frame()?)?)?;
            ops::select(ed, view).ok()?;
            return Some(view);
        };
        if space::space_of(ed, frame) != self.space && space::name(ed, self.space).is_some() {
            space::switch(ed, frame, self.space).ok()?;
        }
        let original = self.window_in_tab(ed);
        // The agents list can replace a popup. Reopen it in its original tab before
        // applying the saved selections.
        if let Some(params) = self.popup
            && original != Some(self.view)
            && place.is_some_and(|saved| ed.buffers.get(saved.buffer).is_some())
        {
            let buffer = place?.buffer;
            let index = ops::locate(ed, original?)?.tab;
            tab::select_tab(ed, frame, index).ok()?;
            return display_rule::show_slot(cx, frame, buffer, params, false);
        }
        let view = original.or_else(|| side::main_window(ed, ops::selected(ed, frame)?))?;
        ops::select(ed, view).ok()?;
        Some(view)
    }
}

pub(crate) struct ReturnPlace {
    focus: Focus,
    edit: SavedPlace,
}

impl ReturnPlace {
    /// A new agent can replace a Live preview or visit. Keep the edit that supplied the selection.
    pub(crate) fn for_send(ed: &mut Editor, view: ViewId, source: BufferId) -> Result<Rc<Self>, CmdError> {
        if let Some(trip) = trip_at(ed, view)
            && trip.origin.edit.buffer == source
        {
            return Ok(Rc::clone(&trip.origin));
        }
        Self::capture(ed, view)
    }

    pub(crate) fn capture(ed: &mut Editor, source: ViewId) -> Result<Rc<Self>, CmdError> {
        let mut place = Self::at_window(ed, source)?;
        // A composer takes over the popup before the visit begins. Back uses the
        // surviving window in that tab for the original selection.
        place.focus.popup = None;
        Ok(Rc::new(place))
    }

    fn at_window(ed: &mut Editor, source: ViewId) -> Result<Self, CmdError> {
        let view = side::kept(ed, source).unwrap_or(source);
        let focus = Focus::capture(ed, view).ok_or_else(|| CmdError::user(WINDOW_CLOSED))?;
        let edit = SavedPlace::capture(ed, view).ok_or_else(|| CmdError::user(WINDOW_CLOSED))?;
        Ok(Self { focus, edit })
    }
}

pub(crate) enum VisitFrom {
    Window(ViewId),
    Saved(Rc<ReturnPlace>),
}

impl VisitFrom {
    pub(crate) fn original_view(&self) -> ViewId {
        match self {
            Self::Window(view) => *view,
            Self::Saved(place) => place.focus.view,
        }
    }

    fn window(&self, ed: &Editor) -> Option<ViewId> {
        match self {
            Self::Window(view) => Some(*view),
            Self::Saved(place) => place.focus.window_in_tab(ed),
        }
    }
}

struct Preview {
    view: ViewId,
    buffer: BufferId,
    previous: SavedPlace,
    /// While another frame is being raised, both windows accept the same input.
    input_target: Option<ViewId>,
}

struct Trip {
    origin: Rc<ReturnPlace>,
    /// Windows Live changed away from the origin, including a visited tab's earlier selection.
    undo: Vec<(Focus, Option<SavedPlace>)>,
    preview: Option<Preview>,
    /// The last accepted visit. Its return position outlives a temporary preview.
    visited: Option<(ViewId, BufferId)>,
    /// A terminal may still have a selection from an earlier visit.
    on_arrival: Option<SavedPlace>,
}

fn trip_at(ed: &Editor, view: ViewId) -> Option<&Trip> {
    let trip = ed.ext.get::<Trip>()?;
    let buffer = ed.views.get(view)?.buffer;
    let preview = trip
        .preview
        .as_ref()
        .is_some_and(|p| (p.view, p.buffer) == (view, buffer));
    let visited = trip
        .visited
        .is_some_and(|(v, b)| v == view && restore::live(ed, b) == Some(buffer));
    (preview || visited).then_some(trip)
}

/// The starter has already placed and focused the agent, possibly in a popup or a new tab.
pub(crate) fn remember_start(ed: &mut Editor, origin: Rc<ReturnPlace>) {
    let Some(view) = ed.focused_frame().and_then(|f| ed.focused_view(f)) else {
        return;
    };
    let mut trip = Trip::take_at(ed, origin.focus.view).unwrap_or_else(|| Trip::start(origin));
    let buffer = ed.views[view].buffer;
    trip.record_visit(ed, view, buffer);
    ed.ext.insert(trip);
}

pub(crate) fn origin_buffer(ed: &Editor, main: ViewId) -> Option<BufferId> {
    trip_at(ed, main).map(|trip| trip.origin.edit.buffer)
}

pub(crate) fn selection(
    ed: &mut Editor,
    panel: ViewId,
) -> Result<(ViewId, BufferId, std::ops::Range<usize>), CmdError> {
    let (view, buffer, region) = agent_selection(ed, panel)?;
    Ok((view, buffer, region.range))
}

/// A preview can hide the original selection. Read both corners and shape from the saved edit.
pub(crate) fn agent_selection(
    ed: &mut Editor,
    panel: ViewId,
) -> Result<(ViewId, BufferId, crate::context::Region), CmdError> {
    use crate::context::Region;
    let missing = || CmdError::user("Select text in an editor window first");
    let main = side::kept(ed, panel).unwrap_or(panel);
    if main != panel
        && let Some(buffer) = origin_buffer(ed, main)
    {
        if let Some((terminal, region)) = terminal_selection(ed, main) {
            return Ok((main, terminal, region));
        }
        ed.flush(buffer);
        let edit = &trip_at(ed, main).ok_or_else(missing)?.origin.edit;
        let saved = edit.selections(ed).ok_or_else(missing)?;
        let sels = ned_text::SelectionSet::from_snapshot(&saved);
        return Ok((main, buffer, Region::of(&sels, main).ok_or_else(missing)?));
    }
    let buffer = ned_core::view::flushed_buffer_of(ed, main)?;
    let sels = &ed.views[main].sels;
    Ok((main, buffer, Region::of(sels, main).ok_or_else(missing)?))
}

/// A new copy-mode selection belongs to the visit, even if Live now previews a recipient over it.
fn terminal_selection(ed: &mut Editor, main: ViewId) -> Option<(BufferId, crate::context::Region)> {
    let (view, visited) = trip_at(ed, main)?.visited?;
    let b = restore::live(ed, visited)?;
    if view != main || !ned_term::copy::in_copy_state(ed, b) {
        return None;
    }
    ed.flush(b);
    let trip = trip_at(ed, main)?;
    let selected = match &trip.preview {
        _ if ed.views[main].buffer == b => ed.views[main].sels.snapshot(),
        Some(p) if p.previous.buffer == b => p.previous.selections(ed)?,
        _ => return None,
    };
    if trip.on_arrival.as_ref().and_then(|p| p.selections(ed)).as_ref() == Some(&selected) {
        return None;
    }
    let sels = ned_text::SelectionSet::from_snapshot(&selected);
    Some((b, crate::context::Region::of(&sels, main)?))
}

fn showing(ed: &Editor, tab: &Tab, b: BufferId) -> Option<ViewId> {
    std::iter::once(tab.selected)
        .chain(tab.windows())
        .find(|v| ed.views.get(*v).is_some_and(|v| v.buffer == b))
}

fn destination(
    ed: &Editor,
    frame: FrameId,
    b: BufferId,
    within: Option<SpaceId>,
) -> Option<(FrameId, SpaceId, ViewId)> {
    let frames = std::iter::once(frame).chain(
        server::attached(ed)
            .into_iter()
            .filter(|f| *f != frame && !server::quick_hidden(ed, *f)),
    );
    for f in frames {
        if within.is_some_and(|space| space::space_of(ed, f) != space) {
            continue;
        }
        let layout = ed.frames.get(f)?;
        let mut tabs = layout.tab().into_iter().chain(
            layout
                .tabs
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != layout.current)
                .map(|(_, t)| t),
        );
        if let Some(v) = tabs.find_map(|tab| showing(ed, tab, b)) {
            return Some((f, space::space_of(ed, f), v));
        }
    }
    // A stored layout belongs to a space no frame currently shows.
    if within.is_some() {
        return None;
    }
    space::stored_window(ed, b).map(|(space, v)| (frame, space, v))
}

fn local_window(ed: &Editor, source: ViewId) -> Result<ViewId, CmdError> {
    let view = if ed
        .views
        .get(source)
        .is_some_and(|v| v.role == ned_core::view::ViewRole::Window)
        && side::side_of(ed, source).is_none()
    {
        source
    } else {
        side::main_window(ed, source).ok_or_else(|| CmdError::user(WINDOW_CLOSED))?
    };
    if ed.views[view].dedicated == Dedication::Strong {
        return Err(ops::WindowError::Dedicated.into());
    }
    Ok(view)
}

/// The desktop may ignore a raise. Only the window that still has the user's attention
/// may take the visit instead, including when returning to a saved edit.
fn raise_for_visit(
    cx: &mut Cx<'_>,
    target: FrameId,
    source: Option<ViewId>,
    show: impl Fn(&mut Editor, ViewId) + 'static,
) {
    let due = cx.services().clock.now() + Duration::from_millis(300);
    let ed = cx.editor();
    server::raise(ed, target);
    let (Some(frame), Some(source)) = (ed.focused_frame(), source) else {
        return;
    };
    if frame == target || !ed.frames[frame].focused || ed.focused_view(frame) != Some(source) {
        return;
    }
    let Ok(view) = local_window(ed, source) else {
        return;
    };
    // The panel can keep focus while a script replaces the edit behind it.
    let previous = ed.views[view].buffer;
    let place = Place::now(ed);
    let input = ed.input_generation();
    let fire = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        let ed = cx.editor();
        if ed.input_generation() == input
            && ed.frames.get(frame).is_some_and(|f| f.focused)
            && place.undisturbed(ed)
            && local_window(ed, source).ok() == Some(view)
            && ed.views[view].buffer == previous
        {
            show(ed, view);
        }
        Ok(Value::Nil)
    }));
    ed.timers.add(due, None, fire);
}

impl Trip {
    fn take_at(ed: &mut Editor, source: ViewId) -> Option<Self> {
        let continuing = trip_at(ed, source).is_some();
        let mut trip = ed.ext.remove::<Self>()?;
        trip.clear_preview(ed);
        continuing.then_some(trip)
    }

    fn start(origin: Rc<ReturnPlace>) -> Self {
        Self {
            origin,
            undo: Vec::new(),
            preview: None,
            visited: None,
            on_arrival: None,
        }
    }

    fn record_visit(&mut self, ed: &mut Editor, view: ViewId, buffer: BufferId) {
        self.visited = Some((view, buffer));
        self.on_arrival = ned_term::copy::in_copy_state(ed, buffer)
            .then(|| SavedPlace::capture(ed, view))
            .flatten();
    }

    fn clear_preview(&mut self, ed: &mut Editor) {
        let Some(p) = self.preview.take() else { return };
        if ed.views.get(p.view).is_some_and(|v| v.buffer == p.buffer) {
            if let Some(target) = p.input_target
                && ed.focused_frame().and_then(|f| ed.focused_view(f)) == Some(target)
                && ed.views.get(target).is_some_and(|v| v.buffer == p.buffer)
            {
                ed.flush(p.buffer);
                ed.views[target].sels = ed.views[p.view].sels.clone();
            }
            if ed.buffers.get(p.previous.buffer).is_some() {
                let _ = p.previous.restore(ed, p.view);
            }
        }
        if ed
            .buffers
            .get(p.buffer)
            .is_some_and(|b| b.ext.get::<ned_core::term::ScreenPreview>().is_some())
        {
            ed.kill_buffer(p.buffer);
        }
    }

    fn remember(&mut self, ed: &mut Editor, view: ViewId, replace: bool) {
        if view == self.origin.focus.view {
            return;
        }
        if let Some((_, place)) = self.undo.iter_mut().find(|(f, _)| f.view == view) {
            if replace && place.is_none() {
                *place = SavedPlace::capture(ed, view);
            }
            return;
        }
        if let Some(focus) = Focus::capture(ed, view) {
            let place = if replace {
                SavedPlace::capture(ed, view)
            } else {
                None
            };
            self.undo.push((focus, place));
        }
    }

    fn show_here(&mut self, ed: &mut Editor, view: ViewId, buffer: BufferId) -> CmdResult {
        self.remember(ed, view, true);
        ops::show(ed, view, buffer)?;
        ops::select(ed, view)?;
        Ok(())
    }

    fn enter(
        &mut self,
        ed: &mut Editor,
        frame: FrameId,
        source: ViewId,
        buffer: BufferId,
        within: Option<SpaceId>,
    ) -> Result<(FrameId, ViewId), CmdError> {
        let Some((target_frame, target_space, target)) = destination(ed, frame, buffer, within) else {
            let view = local_window(ed, source)?;
            self.show_here(ed, view, buffer)?;
            return Ok((frame, view));
        };

        let previous_space = space::space_of(ed, target_frame);
        if previous_space != target_space {
            if let Some(selected) = ops::selected(ed, target_frame) {
                self.remember(ed, selected, false);
            }
            space::switch(ed, target_frame, target_space)?;
        }
        if let Some(selected) = ops::selected(ed, target_frame) {
            self.remember(ed, selected, false);
        }
        let Some(loc) = ops::locate(ed, target).filter(|loc| loc.frame == target_frame) else {
            space::switch(ed, target_frame, previous_space)?;
            return Err(CmdError::user(WINDOW_CLOSED));
        };
        let selected = ed.frames[target_frame].tabs[loc.tab].selected;
        if selected != target {
            self.remember(ed, selected, false);
        }
        ops::select(ed, target)?;
        Ok((target_frame, target))
    }
}

pub(crate) fn visit(cx: &mut Cx<'_>, frame: FrameId, b: BufferId) -> CmdResult {
    visit_in(cx, frame, b, None)
}

/// A space-local picker can share a buffer without sharing its window in another space.
pub(crate) fn visit_in(cx: &mut Cx<'_>, frame: FrameId, b: BufferId, within: Option<SpaceId>) -> CmdResult {
    let ed = cx.editor();
    let b = restore::live(ed, b).ok_or_else(|| CmdError::user("The live buffer was closed"))?;
    let source = ops::selected(ed, frame).ok_or_else(|| CmdError::user(WINDOW_CLOSED))?;
    let target = hub::for_buffer(ed, b)
        .and_then(|s| s.attention_buffer(ed))
        .unwrap_or(b);
    let view = visit_from(cx, VisitFrom::Window(source), target, within)?;
    if let Some(id) = hub::session_in(cx.editor(), target) {
        permission::reveal(cx, view, id);
    }
    Ok(())
}

/// Use the sending window even if another frame gained focus during delivery.
pub(crate) fn visit_from(
    cx: &mut Cx<'_>,
    from: VisitFrom,
    buffer: BufferId,
    within: Option<SpaceId>,
) -> Result<ViewId, CmdError> {
    visit_with(cx, from, buffer, within, |cx, trip, frame, source, within| {
        let (target_frame, target) = trip.enter(cx.editor(), frame, source, buffer, within)?;
        if target_frame != frame {
            raise_for_visit(cx, target_frame, Some(source), move |ed, view| {
                let Some(mut trip) = ed.ext.remove::<Trip>() else {
                    return;
                };
                if trip.visited == Some((target, buffer))
                    && trip.preview.is_none()
                    && ed.buffers.get(buffer).is_some()
                    && trip.show_here(ed, view, buffer).is_ok()
                {
                    trip.record_visit(ed, view, buffer);
                }
                ed.ext.insert(trip);
            });
        }
        Ok(target)
    })
}

/// The next key can arrive before the desktop honours a raise, or it may ignore the raise.
/// Position both windows in the same update for drafts and permission choices.
pub(crate) fn visit_draft(
    cx: &mut Cx<'_>,
    from: VisitFrom,
    buffer: BufferId,
) -> Result<impl Iterator<Item = ViewId> + use<>, CmdError> {
    let mut local = None;
    let target = visit_with(cx, from, buffer, None, |cx, trip, frame, source, within| {
        let ed = cx.editor();
        let (other, target) = trip.enter(ed, frame, source, buffer, within)?;
        if other != frame {
            if ed.focused_frame() == Some(frame) && ed.focused_view(frame) == Some(source) {
                let view = local_window(ed, source)?;
                let previous = SavedPlace::capture(ed, view).ok_or_else(|| CmdError::user(WINDOW_CLOSED))?;
                ops::show(ed, view, buffer)?;
                ops::select(ed, view)?;
                trip.preview = Some(Preview {
                    view,
                    buffer,
                    previous,
                    input_target: Some(target),
                });
                local = Some(view);
            }
            server::raise(ed, other);
        }
        Ok(target)
    })?;
    Ok(std::iter::once(target).chain(local))
}

pub(crate) fn visit_popup(
    cx: &mut Cx<'_>,
    frame: FrameId,
    buffer: BufferId,
    params: DisplayParams,
) -> Result<ViewId, CmdError> {
    let ed = cx.editor();
    let source = ops::selected(ed, frame).ok_or_else(|| CmdError::user(WINDOW_CLOSED))?;
    let within = ed.focused_frame().map(|f| space::space_of(ed, f));
    visit_with(
        cx,
        VisitFrom::Window(source),
        buffer,
        within,
        |cx, trip, _, _, _| {
            let ed = cx.editor();
            let displaced = side::window_on(ed, side::Side::Bottom)
                .filter(|&v| v != trip.origin.focus.view && ed.views[v].buffer != buffer)
                .and_then(|v| Some((Focus::capture(ed, v)?, SavedPlace::capture(ed, v)?)));
            let view = ned_core::view::display_buffer(
                cx,
                buffer,
                ned_core::view::DisplayAction::BottomPopup,
                params,
            )
            .ok_or_else(|| CmdError::user("No window to show the agents in"))?;
            if let Some((focus, place)) = displaced
                && !cx.editor().views.contains_key(focus.view)
            {
                trip.undo.push((focus, Some(place)));
            }
            Ok(view)
        },
    )
}

fn visit_with(
    cx: &mut Cx<'_>,
    from: VisitFrom,
    b: BufferId,
    within: Option<SpaceId>,
    display: impl FnOnce(&mut Cx<'_>, &mut Trip, FrameId, ViewId, Option<SpaceId>) -> Result<ViewId, CmdError>,
) -> Result<ViewId, CmdError> {
    let ed = cx.editor();
    if ed.buffers.get(b).is_none() {
        return Err(CmdError::user("The live buffer was closed"));
    }
    let source = from.window(ed).ok_or_else(|| CmdError::user(WINDOW_CLOSED))?;
    let frame = ed
        .frame_showing(source)
        .ok_or_else(|| CmdError::user(WINDOW_CLOSED))?;
    ned_core::view::flushed_buffer_of(ed, source)?;
    let origin = from.original_view();
    let continuing = trip_at(ed, side::kept(ed, origin).unwrap_or(origin)).is_some();
    let mut stored = ed.ext.remove::<Trip>();
    if let Some(trip) = &mut stored {
        trip.clear_preview(ed);
    }
    // A visit from another edit starts its own trip, but the stored one stays until the visit succeeds.
    let (mut trip, previous) = match (continuing, stored) {
        (true, Some(trip)) => (trip, None),
        (_, previous) => {
            let origin = match from {
                VisitFrom::Window(_) => ReturnPlace::at_window(ed, source).map(Rc::new),
                VisitFrom::Saved(place) => Ok(place),
            };
            match origin {
                Ok(origin) => (Trip::start(origin), previous),
                Err(err) => {
                    if let Some(previous) = previous {
                        ed.ext.insert(previous);
                    }
                    return Err(err);
                }
            }
        }
    };
    let view = match display(cx, &mut trip, frame, source, within) {
        Ok(v) => v,
        Err(err) => {
            if let Some(kept) = previous.or(continuing.then_some(trip)) {
                cx.editor().ext.insert(kept);
            }
            return Err(err);
        }
    };
    let ed = cx.editor();
    trip.record_visit(ed, view, b);
    ed.ext.insert(trip);
    if let Some(id) = hub::session_in(ed, b) {
        hub::mark_seen(cx, id);
    }
    Ok(view)
}

/// Keep keyboard focus in the panel and preserve the return position across previews.
pub(crate) fn preview(ed: &mut Editor, frame: FrameId, buffer: BufferId) -> CmdResult {
    let panel = side::Section::Live
        .window(ed)
        .ok_or_else(|| CmdError::user("Live is closed"))?;
    let main = side::main_window(ed, panel).ok_or_else(|| CmdError::user(WINDOW_CLOSED))?;
    if let Some(p) = ed.ext.get::<Trip>().and_then(|trip| trip.preview.as_ref())
        && p.view == main
        && ed.views.get(main).is_some_and(|v| v.buffer == p.buffer)
        && (p.buffer == buffer || ned_core::term::ScreenPreview::target(ed, main) == Some(buffer))
    {
        return Ok(());
    }
    let mut trip = match Trip::take_at(ed, main) {
        Some(t) => t,
        None => Trip::start(Rc::new(ReturnPlace::at_window(ed, main)?)),
    };
    // Following a saved row clears the previous preview. Showing it would start its recipe.
    let shown = ed
        .frames
        .get(frame)
        .and_then(|f| f.tab())
        .and_then(|t| showing(ed, t, buffer));
    if shown.is_none() && !ed.buffers.get(buffer).is_some_and(restore::is_placeholder) {
        let previous = SavedPlace::capture(ed, main).ok_or_else(|| CmdError::user(WINDOW_CLOSED))?;
        let shown = if ed
            .buffers
            .get(buffer)
            .is_some_and(|b| b.ext.get::<ned_core::term::TermViewSource>().is_some())
        {
            use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
            // The preview mirrors the terminal without resizing its grid to the preview window.
            let proxy = ed.create_buffer(
                BufferSpec::new("Live preview", BufferKind::Special)
                    .internal("live-preview")
                    .with_flags(BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS),
            );
            if let Some(b) = ed.buffers.get_mut(proxy) {
                b.ext.insert(ned_core::term::ScreenPreview(buffer));
            }
            proxy
        } else {
            buffer
        };
        if let Err(error) = ops::show(ed, main, shown) {
            if shown != buffer {
                ed.kill_buffer(shown);
            }
            ed.ext.insert(trip);
            return Err(error.into());
        }
        trip.preview = Some(Preview {
            view: main,
            buffer: shown,
            previous,
            input_target: None,
        });
    }
    ed.ext.insert(trip);
    ops::select(ed, panel)?;
    Ok(())
}

/// A preview belongs to the Live window in its tab. Closing either panel or
/// selecting an editor window can leave that preview behind.
pub(crate) fn dismiss_unfocused_preview(ed: &mut Editor) {
    let Some(preview) = ed.ext.get::<Trip>().and_then(|t| t.preview.as_ref()) else {
        return;
    };
    if preview.input_target.is_some() {
        if ed.focused_frame().and_then(|f| ops::selected(ed, f)) == Some(preview.view) {
            return;
        }
    } else if let Some(loc) = ops::locate(ed, preview.view)
        && let Some(tab) = ed.frames.get(loc.frame).and_then(|f| f.tabs.get(loc.tab))
        && side::side_of(ed, tab.selected)
            .is_some_and(|s| s.section.is_some_and(|s| s.kind == side::Section::Live))
    {
        return;
    }
    if let Some(mut trip) = ed.ext.remove::<Trip>() {
        trip.clear_preview(ed);
        if trip.visited.is_some() {
            ed.ext.insert(trip);
        }
    }
}

pub(crate) fn jump(cx: &mut Cx<'_>, inv: &Invocation, jump: Jump) -> CmdResult {
    let ed = cx.editor();
    let Some((s, b)) = next(ed, jump) else {
        ed.message(match jump {
            Jump::Waiting | Jump::Question(_) => "No waiting agents",
            Jump::Attention => "No agent needs attention",
        });
        return Ok(());
    };
    let id = s.id;
    let terminal = matches!(s.surface, Surface::Terminal(_));
    let last = (s.state == AgentState::Blocked).then(|| LastWait(key(s)));
    if let Jump::Question(decision) = jump {
        if let Some(q) = permission::open(ed, id) {
            let index = decision.map_or(Some(0), |d| q.first(d));
            permission::go_to_question(cx, inv, id, b, index)?;
        } else {
            // Only an explicit visit may hand subsequent keystrokes to a terminal.
            crate::notify::answer_here(cx, inv, id, decision)?;
        }
    } else {
        visit(cx, inv.frame, b)?;
        if terminal
            && last.is_some()
            && ned_term::manager::state(cx.editor(), b) == Some(ned_display::TermState::Copy)
        {
            ned_term::manager::set_state(cx, b, ned_display::TermState::Char)?;
        }
    }
    if let Some(last) = last {
        cx.editor().ext.insert(last);
    }
    Ok(())
}

fn back(cx: &mut Cx<'_>) -> CmdResult {
    let ed = cx.editor();
    let Some(mut trip) = ed.ext.remove::<Trip>() else {
        if let Some(panel) = side::Section::Live.window(ed)
            && ed.focused_frame().and_then(|f| ops::selected(ed, f)) == Some(panel)
            && let Some(main) = side::main_window(ed, panel)
        {
            ops::select(ed, main)?;
        } else {
            ed.message("No Live visit to return from");
        }
        return Ok(());
    };
    trip.clear_preview(ed);
    for (focus, place) in trip.undo.into_iter().rev() {
        let ed = cx.editor();
        let displaced = focus.popup.is_some() && place.is_some();
        if !ed.frames.contains_key(focus.frame) || (!ed.views.contains_key(focus.view) && !displaced) {
            continue;
        }
        if let Some(view) = focus.restore(cx, place.as_ref())
            && (view == focus.view || displaced)
            && let Some(place) = place
        {
            let _ = place.restore(cx.editor(), view);
        }
    }
    let v = trip
        .origin
        .focus
        .restore(cx, Some(&trip.origin.edit))
        .ok_or_else(|| CmdError::user(WINDOW_CLOSED))?;
    let ed = cx.editor();
    if let Some(loc) = ops::locate(ed, v)
        && ed.focused_frame() != Some(loc.frame)
    {
        let source = ned_core::list::target::selected_window(ed);
        let origin = Rc::clone(&trip.origin);
        raise_for_visit(cx, loc.frame, source, move |ed, view| {
            if ed.ext.get::<Trip>().is_none() && origin.edit.restore(ed, view).is_ok() {
                let _ = ops::select(ed, view);
            }
        });
    }
    let ed = cx.editor();
    if ed.buffers.get(trip.origin.edit.buffer).is_none() {
        ed.message("The original buffer was closed");
    } else {
        trip.origin.edit.restore(ed, v)?;
    }
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::anywhere(
        "agents.next_waiting",
        "Visit the next waiting agent across spaces and tabs.",
        Handler::Sync(|cx, inv, _| jump(cx, inv, Jump::Waiting)),
    ))?;
    reg.command(CommandDef::anywhere(
        "agents.next_attention",
        "Visit the next waiting agent, unseen error or unseen completion enabled by modeline.agent_states.",
        Handler::Sync(|cx, inv, _| jump(cx, inv, Jump::Attention)),
    ))?;
    reg.command(CommandDef::anywhere(
        "live.back",
        "Return to the window, selections and scroll position where the Live visit began.",
        Handler::Sync(|cx, _, _| back(cx)),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_app::headless::Harness;
    use ned_display::{InputEvent, UiMsg};

    use super::*;

    /// A command terminal stays in Live even with the harness's inert job service.
    fn visit_other_frame(h: &mut Harness) -> (ViewId, BufferId, FrameId, BufferId) {
        let dir = h.fixture().dir().to_path_buf();
        let (edit, original, other, terminal) = h.update(|cx| {
            let ed = cx.editor();
            let here = ed.focused_frame().expect("first frame");
            let edit = ops::selected(ed, here).expect("edit window");
            let original = ed.views[edit].buffer;
            let starter = ed.reg.hooks.term_starter.clone().expect("terminal starter");
            let other = server::open_new_frame(cx, server::Frontend::Gui, None).expect("second frame");
            let window = ops::selected(cx.editor(), other).expect("terminal window");
            let terminal = starter
                .start(cx, &["cat".into()], &dir, window)
                .expect("terminal");
            assert!(server::focus_frame(cx.editor(), here));
            (edit, original, other, terminal)
        });
        h.keys("M-x live.side RET").settle();
        h.keys("RET");
        h.update(|cx| {
            let ed = cx.editor();
            assert_eq!(ed.frames[other].raise, 1);
            assert_eq!(ed.views[edit].buffer, original);
        });
        (edit, original, other, terminal)
    }

    #[test]
    fn live_visits_here_and_back_restores_the_edit_when_the_raise_is_ignored() {
        let mut h = Harness::new(Default::default()).expect("editor");
        let (edit, original, other, terminal) = visit_other_frame(&mut h);
        h.advance(Duration::from_millis(300));
        h.update(|cx| {
            let ed = cx.editor();
            assert_eq!(ned_core::list::target::selected_window(ed), Some(edit));
            assert_eq!(ed.views[edit].buffer, terminal);
            let window = ops::selected(ed, other).expect("other window");
            assert_eq!(ed.views[window].buffer, terminal);
        });
        h.keys("M-x live.back RET").settle();
        assert_eq!(h.update(|cx| cx.editor().views[edit].buffer), original);
    }

    #[test]
    fn live_leaves_the_edit_alone_when_the_other_frame_takes_focus() {
        let mut h = Harness::new(Default::default()).expect("editor");
        let (edit, original, other, _) = visit_other_frame(&mut h);
        h.advance(Duration::from_millis(100));
        h.send(UiMsg::Input(InputEvent::Focus {
            frame: other,
            focused: true,
        }));
        h.advance(Duration::from_millis(300));
        h.update(|cx| {
            let ed = cx.editor();
            assert_eq!(ed.focused_frame(), Some(other));
            assert_eq!(ed.views[edit].buffer, original);
        });
    }
}
