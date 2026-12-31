// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Without server state, every frame is an attached GUI frame.

use std::fmt;
use std::sync::Arc;

use ned_base::{BufferId, FrameId, ViewId};
use rustc_hash::FxHashMap;

use super::{Frontend, display_missing, persistent};
use crate::command::def::CmdError;
use crate::cx::Cx;
use crate::editor::{Editor, RouteChange};
use crate::runtime::waits;
use crate::view::frame::{own_class, own_font_size};
use crate::view::ops;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Display {
    /// Assume a display until told otherwise.
    #[default]
    Present,
    Missing(Arc<str>),
    Lost(Arc<str>),
}

#[derive(Debug, Default)]
pub(super) struct Server {
    parked: Option<FrameId>,
    /// Other restored layouts waiting for the parked workspace's first window.
    deferred: Vec<FrameId>,
    /// The attached frames in the order they had the focus, the most recent last.
    recent: Vec<FrameId>,
    pub(super) awaiting_first_window: bool,
    pub(super) daemon: bool,
    pub(super) secondary: bool,
    pub(super) display: Display,
    activation: FxHashMap<FrameId, Arc<str>>,
}

pub(super) fn state(ed: &Editor) -> Option<&Server> {
    ed.ext.get::<Server>()
}

pub(super) fn state_mut(ed: &mut Editor) -> &mut Server {
    ed.ext.get_or_default::<Server>()
}

pub fn frontend_of(ed: &Editor, frame: FrameId) -> Option<Frontend> {
    if !ed.frames.contains_key(frame) {
        return None;
    }
    match state(ed) {
        Some(server) if server.parked == Some(frame) || server.deferred.contains(&frame) => None,
        _ => Some(Frontend::Gui),
    }
}

pub fn attached(ed: &Editor) -> Vec<FrameId> {
    ed.frames
        .keys()
        .filter(|frame| frontend_of(ed, *frame).is_some())
        .collect()
}

/// API calls use the most recently focused attached frame, excluding hidden quick terminals.
pub fn current(ed: &Editor) -> Option<FrameId> {
    current_except(ed, None)
}

pub(super) fn current_except(ed: &Editor, except: Option<FrameId>) -> Option<FrameId> {
    current_matching(ed, |frame| {
        Some(frame) != except && !super::quick_hidden(ed, frame)
    })
}

/// A launcher targets an editor window even when a drop-down terminal had focus last.
pub fn main_frame(ed: &Editor) -> Option<FrameId> {
    current_matching(ed, |frame| {
        super::quick_frame(ed) != Some(frame)
            && own_class(ed, frame).is_none()
            && !super::terminal_pending(ed, frame)
    })
}

fn current_matching(ed: &Editor, accepts: impl Fn(FrameId) -> bool) -> Option<FrameId> {
    let shown = |frame| frontend_of(ed, frame).is_some() && accepts(frame);
    ed.frames
        .iter()
        .find(|(id, f)| f.focused && shown(*id))
        .map(|(id, _)| id)
        .or_else(|| state(ed)?.recent.iter().rev().copied().find(|f| shown(*f)))
        .or_else(|| ed.frames.keys().find(|f| shown(*f)))
}

pub fn client_frame(cx: &mut Cx<'_>) -> Result<FrameId, NoDisplay> {
    match main_frame(cx.editor()) {
        Some(frame) => Ok(frame),
        None => open_frame(cx, Frontend::Gui, None),
    }
}

/// Keep an ordinary terminal's selected window, but never replace a side panel.
pub fn client_window(ed: &Editor, frame: FrameId) -> Option<ViewId> {
    let tab = ed.frames.get(frame)?.tab()?;
    let view = tab.selected;
    if tab.is_side(view) || crate::view::side::side_of(ed, view).is_some() {
        crate::view::side::main_window(ed, view)
    } else {
        Some(view)
    }
}

pub fn raise_if_unfocused(ed: &mut Editor, frame: FrameId) {
    if frontend_of(ed, frame).is_some() && !ed.frames[frame].focused {
        super::raise(ed, frame);
    }
}

pub fn has_other_window(ed: &Editor, frame: FrameId) -> bool {
    let quick = super::quick_frame(ed);
    ed.frames
        .keys()
        .any(|id| id != frame && Some(id) != quick && frontend_of(ed, id).is_some())
}

pub fn attach(cx: &mut Cx<'_>, frame: FrameId, frontend: Frontend) -> bool {
    let ed = cx.editor();
    if frontend != Frontend::Gui || !ed.frames.contains_key(frame) {
        return false;
    }
    let server = state_mut(ed);
    server.deferred.retain(|id| *id != frame);
    if server.parked == Some(frame) {
        server.parked = None;
        for other in std::mem::take(&mut server.deferred) {
            super::opening(ed, other, false);
        }
    }
    windows_changed(ed, Some(frame));
    true
}

/// A native window can open behind another one. Only a headless editor picks the next focus itself.
fn windows_changed(ed: &mut Editor, headless_focus: Option<FrameId>) {
    ed.routing_changed(RouteChange::Window);
    crate::project::watch::windows_changed(ed);
    if !super::native_windows(ed)
        && let Some(frame) = headless_focus
    {
        state_mut(ed).awaiting_first_window = false;
        focus(ed, frame);
    } else {
        waits::frames_changed(ed);
    }
}

/// Callers must check whether closing the last frame should exit the editor.
pub fn detach(cx: &mut Cx<'_>, frame: FrameId) -> bool {
    if frontend_of(cx.editor(), frame).is_none() {
        return false;
    }
    park_or_delete(cx, frame);
    true
}

/// Park the last main frame even if a drop-down terminal remains.
/// A frame with its own class is parked only if it is the editor's last frame.
pub(super) fn park_or_delete(cx: &mut Cx<'_>, frame: FrameId) -> Closed {
    let ed = cx.editor();
    // An unfinished terminal has no layout to keep over the parked workspace.
    if super::terminal_pending(ed, frame) && ed.frames.len() > 1 {
        delete(cx, frame);
        return Closed::Deleted;
    }
    let last = if own_class(ed, frame).is_some() {
        ed.frames.keys().all(|f| f == frame)
    } else {
        !attached(ed)
            .into_iter()
            .any(|f| f != frame && own_class(ed, f).is_none())
    };
    if last {
        park(cx, frame);
        Closed::Parked
    } else {
        delete(cx, frame);
        Closed::Deleted
    }
}

/// A failed request must preserve any previously parked layout.
pub fn discard(cx: &mut Cx<'_>, frame: FrameId) {
    if cx.editor().frames.keys().any(|f| f != frame) {
        delete(cx, frame);
    } else {
        park(cx, frame);
    }
}

/// Parking replaces the primary layout. Deferred layouts wait for its next attachment.
pub fn park(cx: &mut Cx<'_>, frame: FrameId) -> bool {
    super::cancel_opening(cx.editor(), frame);
    let ed = cx.editor();
    let Some(f) = ed.frames.get_mut(frame) else {
        return false;
    };
    f.attachment = f.attachment.wrapping_add(1);
    f.focused = false;
    let server = state_mut(ed);
    let older = server.parked.replace(frame).filter(|older| *older != frame);
    server.recent.retain(|f| *f != frame);
    if let Some(older) = older {
        delete(cx, older);
    }
    let ed = cx.editor();
    let next = current(ed);
    windows_changed(ed, next);
    true
}

pub fn parked(ed: &Editor) -> Option<FrameId> {
    state(ed)?.parked.filter(|frame| ed.frames.contains_key(*frame))
}

pub fn focus_frame(ed: &mut Editor, frame: FrameId) -> bool {
    if frontend_of(ed, frame).is_none() {
        return false;
    }
    focus(ed, frame);
    true
}

pub(super) fn focus(ed: &mut Editor, frame: FrameId) {
    for (id, f) in ed.frames.iter_mut() {
        f.focused = id == frame;
    }
    let server = state_mut(ed);
    server.recent.retain(|f| *f != frame);
    server.recent.push(frame);
    ed.routing_changed(RouteChange::Focus);
    ops::focus_moved(ed, frame);
    waits::frames_changed(ed);
}

fn delete(cx: &mut Cx<'_>, frame: FrameId) {
    super::cancel_opening(cx.editor(), frame);
    let ed = cx.editor();
    // A launcher can park its parent outside the echo stack.
    let mut prompts: Vec<_> = ed
        .prompts
        .iter()
        .filter(|(id, _)| crate::prompt::buffer::frame_of(ed, *id) == Some(frame))
        .map(|(id, p)| (p.depth, id))
        .collect();
    prompts.sort_by_key(|&(depth, _)| std::cmp::Reverse(depth));
    for (_, prompt) in prompts {
        crate::prompt::buffer::close(cx, prompt, Some(Err(CmdError::Quit)));
    }
    let ed = cx.editor();
    crate::space::frame_closing(ed, frame);
    let Some(gone) = ed.frames.remove(frame) else {
        return;
    };
    let views: Vec<ViewId> = gone
        .tabs
        .iter()
        .flat_map(crate::view::tab::Tab::windows)
        .chain(gone.floats.iter().map(|float| float.view))
        .collect();
    for view in views {
        ops::close_view(ed, view);
    }
    ops::frame_deleted(ed, frame);
    let server = state_mut(ed);
    server.deferred.retain(|id| *id != frame);
    server.activation.remove(&frame);
    server.recent.retain(|f| *f != frame);
    if server.parked == Some(frame) {
        server.parked = None;
    }
    let next = current(ed).filter(|id| !ed.frames[*id].focused);
    windows_changed(ed, next);
}

/// The window needs the requesting client's activation token to ask the compositor for focus.
pub fn set_activation_token(ed: &mut Editor, frame: FrameId, token: &str) {
    if !token.is_empty() {
        state_mut(ed).activation.insert(frame, Arc::from(token));
    }
}

pub fn take_activation_token(ed: &mut Editor, frame: FrameId) -> Option<Arc<str>> {
    state_mut(ed).activation.remove(&frame)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoDisplay(pub Arc<str>);

impl fmt::Display for NoDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "This server has no display ({}): server.restart opens its windows on one",
            self.0
        )
    }
}

impl std::error::Error for NoDisplay {}

/// A plain `ned -c` skips a parked frame with its own class, such as a drop-down terminal.
pub fn open_frame(
    cx: &mut Cx<'_>,
    frontend: Frontend,
    buffer: Option<BufferId>,
) -> Result<FrameId, NoDisplay> {
    shown_on(cx.editor(), frontend)?;
    let ed = cx.editor();
    if let Some(frame) = parked(ed).filter(|frame| own_class(ed, *frame).is_none()) {
        super::opening(ed, frame, true);
        attach(cx, frame, frontend);
        if let Some(buffer) = buffer {
            show_in(cx.editor(), frame, buffer);
        }
        return Ok(frame);
    }
    Ok(new_frame(cx, frontend, buffer))
}

/// A request with its own options or terminal must leave the parked frame alone.
pub fn open_new_frame(
    cx: &mut Cx<'_>,
    frontend: Frontend,
    buffer: Option<BufferId>,
) -> Result<FrameId, NoDisplay> {
    shown_on(cx.editor(), frontend)?;
    Ok(new_frame(cx, frontend, buffer))
}

fn shown_on(ed: &Editor, frontend: Frontend) -> Result<(), NoDisplay> {
    match display_missing(ed) {
        Some(reason) if frontend == Frontend::Gui => Err(NoDisplay(reason)),
        _ => Ok(()),
    }
}

fn new_frame(cx: &mut Cx<'_>, frontend: Frontend, buffer: Option<BufferId>) -> FrameId {
    let frame = create_frame(cx.editor(), buffer);
    super::opening(cx.editor(), frame, false);
    attach(cx, frame, frontend);
    frame
}

pub(crate) fn defer_frame(ed: &mut Editor) -> FrameId {
    let frame = create_frame(ed, None);
    state_mut(ed).deferred.push(frame);
    frame
}

fn create_frame(ed: &mut Editor, buffer: Option<BufferId>) -> FrameId {
    let model = current(ed).and_then(|f| ed.frames.get(f));
    let (size_px, scale) = model.map_or(((960, 800), 1.0), |f| (f.size_px, f.scale));
    // Inherit the display scale but use the global font size.
    let metrics = model
        .filter(|f| own_font_size(ed, f.id).is_none())
        .and_then(|f| f.metrics.clone());
    let shown = buffer
        .or_else(|| {
            let view = model?.tab()?.selected;
            ed.views.get(view).map(|v| v.buffer)
        })
        .unwrap_or_else(|| ops::fallback_or_scratch(ed, None));
    let frame = ed.create_frame(shown, size_px, scale);
    if let Some(f) = ed.frames.get_mut(frame) {
        f.focused = false;
        f.metrics = metrics;
    }
    frame
}

fn show_in(ed: &mut Editor, frame: FrameId, buffer: BufferId) {
    if let Some(view) = ed.frames.get(frame).and_then(|f| f.tab()).map(|t| t.selected) {
        ed.show_buffer(view, buffer);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closed {
    Deleted,
    Parked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseError {
    NotShown,
    Sole,
}

impl fmt::Display for CloseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CloseError::NotShown => "No such frame is shown",
            CloseError::Sole => "Attempt to delete the sole visible or iconified frame",
        })
    }
}

impl std::error::Error for CloseError {}

pub fn close_frame(cx: &mut Cx<'_>, frame: FrameId) -> Result<Closed, CloseError> {
    let ed = cx.editor();
    if frontend_of(ed, frame).is_none() {
        return Err(CloseError::NotShown);
    }
    if !has_other_window(ed, frame) && !persistent(ed) {
        return Err(CloseError::Sole);
    }
    Ok(park_or_delete(cx, frame))
}
