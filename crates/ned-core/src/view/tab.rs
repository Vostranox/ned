// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each tab records its window layout once per command, before the first change.
//! A new change clears that tab's forward history.

use std::collections::HashSet;
use std::sync::Arc;

use ned_base::{BufferId, ErrorKind, FrameId, Kinded, ViewId};

use super::config::{self, WindowConfig};
use super::display_rule::SlotFit;
use super::ops::{self, Layouts};
use super::view::ViewRole;
use super::window::WindowTree;
use crate::editor::{Editor, RouteChange};
use crate::registry::{RegisterError, Registrar};

pub const HISTORY_LIMIT: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SideSlot {
    pub view: ViewId,
    /// Its requested height. Frame layout clips it to the available rows.
    pub rows: u16,
    /// `None` keeps the height restored from a window configuration.
    pub fit: Option<SlotFit>,
}

/// A tab keeps the unique key of its first view even after that window closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabId(ViewId);

impl TabId {
    /// Resolve the index again after a prompt, which may outlive the tab's windows.
    pub fn index(self, ed: &Editor, frame: FrameId) -> Result<usize, TabError> {
        ed.frames
            .get(frame)
            .and_then(|f| f.tabs.iter().position(|tab| tab.id == self))
            .ok_or(TabError::NoTab)
    }
}

#[derive(Clone, Debug)]
pub struct Tab {
    pub id: TabId,
    /// An unnamed tab follows its selected buffer's name.
    pub explicit_name: Option<Arc<str>>,
    pub root: WindowTree,
    /// The side slot below the windows, where popups show.
    pub side: Option<SideSlot>,
    pub top: Option<SideSlot>,
    pub selected: ViewId,
    /// Previous layouts, newest last, including the layout replaced by `git.quit`.
    pub history: Vec<WindowConfig>,
}

impl Tab {
    pub fn new(explicit_name: Option<Arc<str>>, view: ViewId) -> Tab {
        Tab {
            id: TabId(view),
            explicit_name,
            root: WindowTree::Leaf(view),
            side: None,
            top: None,
            selected: view,
            history: Vec::new(),
        }
    }

    /// The tab's windows in tree order, then the views of its top and its bottom side slot.
    pub fn windows(&self) -> Vec<ViewId> {
        let mut views = self.root.views();
        views.extend(self.slots().map(|s| s.view));
        views
    }

    pub fn shows(&self, view: ViewId) -> bool {
        self.root.contains(view) || self.is_side(view)
    }

    pub fn is_side(&self, view: ViewId) -> bool {
        self.slot_of(view).is_some()
    }

    pub fn slots(&self) -> impl Iterator<Item = SideSlot> {
        self.top.into_iter().chain(self.side)
    }

    /// Whether `view` is in the top side slot (`Some(true)`) or the bottom one (`Some(false)`).
    pub fn slot_of(&self, view: ViewId) -> Option<bool> {
        [(true, self.top), (false, self.side)]
            .into_iter()
            .find_map(|(top, slot)| slot.is_some_and(|s| s.view == view).then_some(top))
    }

    pub fn slot(&self, top: bool) -> Option<SideSlot> {
        if top { self.top } else { self.side }
    }

    pub fn slot_mut(&mut self, top: bool) -> &mut Option<SideSlot> {
        if top { &mut self.top } else { &mut self.side }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TabError {
    #[error("no such tab")]
    NoTab,
    #[error("A tab named {0} already exists")]
    Taken(Arc<str>),
    #[error("A name cannot contain control characters")]
    Control,
    #[error("Attempt to delete the sole tab")]
    SoleTab,
    #[error("No more tab history")]
    NoHistory,
}

impl Kinded for TabError {
    fn kind(&self) -> ErrorKind {
        match self {
            TabError::NoTab | TabError::NoHistory => ErrorKind::NotFound,
            TabError::Control => ErrorKind::InvalidArgument,
            TabError::Taken(_) | TabError::SoleTab => ErrorKind::Conflict,
        }
    }
}

/// A missing buffer reports [`TabError::NoTab`].
pub fn new_tab(
    ed: &mut Editor,
    frame: FrameId,
    name: Option<&str>,
    buffer: BufferId,
) -> Result<usize, TabError> {
    let name = name
        .map(crate::prompt::clean_name)
        .transpose()
        .map_err(|_| TabError::Control)?;
    ed.buffers.get(buffer).ok_or(TabError::NoTab)?;
    let tabs = ed.frames.get(frame).ok_or(TabError::NoTab)?;
    let at = (tabs.current + 1).min(tabs.tabs.len());
    let view = ops::open_view(ed, buffer, ViewRole::Window);
    let f = ed.frames.get_mut(frame).ok_or(TabError::NoTab)?;
    f.tabs.insert(at, Tab::new(explicit(name), view));
    ed.ext
        .get_or_default::<Layouts>()
        .tab_inserted(frame, at, f.tabs.len());
    let _ = select_tab(ed, frame, at);
    ops::note_selected(ed, view);
    ops::layout_changed(ed, frame);
    Ok(at)
}

fn explicit(name: Option<&str>) -> Option<Arc<str>> {
    name.filter(|name| !name.is_empty()).map(Arc::from)
}

pub fn name(ed: &Editor, tab: &Tab) -> Arc<str> {
    tab.explicit_name.clone().unwrap_or_else(|| automatic(ed, tab))
}

fn automatic(ed: &Editor, tab: &Tab) -> Arc<str> {
    ed.views
        .get(tab.selected)
        .and_then(|view| ed.buffers.get(view.buffer))
        .map(|buffer| Arc::clone(buffer.name()))
        .unwrap_or_default()
}

pub fn tag(ed: &Editor, tab: &Tab) -> Option<Arc<str>> {
    if tab.explicit_name.is_some() {
        return None;
    }
    let buffer = ed.buffers.get(ed.views.get(tab.selected)?.buffer)?;
    buffer.props.tag(buffer.name()).map(Arc::from)
}

pub fn select_tab(ed: &mut Editor, frame: FrameId, index: usize) -> Result<(), TabError> {
    let f = ed.frames.get_mut(frame).ok_or(TabError::NoTab)?;
    if index >= f.tabs.len() {
        return Err(TabError::NoTab);
    }
    let (old, count) = (f.current, f.tabs.len());
    f.current = index;
    let layouts = ed.ext.get_or_default::<Layouts>();
    let tick = layouts.next_tick();
    if let Some(state) = layouts.tab(frame, index, count) {
        state.used = tick;
    }
    if old != index {
        ed.routing_changed(RouteChange::Focus);
        ops::focus_moved(ed, frame);
        ops::layout_changed(ed, frame);
    }
    Ok(())
}

/// Buffers stay open. Closing the current tab selects the most recently used remaining tab.
pub fn close_tab(ed: &mut Editor, frame: FrameId, index: usize) -> Result<(), TabError> {
    let f = ed.frames.get_mut(frame).ok_or(TabError::NoTab)?;
    if index >= f.tabs.len() {
        return Err(TabError::NoTab);
    }
    if f.tabs.len() == 1 {
        return Err(TabError::SoleTab);
    }
    let was_current = f.current == index;
    let tab = f.tabs.remove(index);
    if f.current > index {
        f.current -= 1;
    }
    let count = f.tabs.len();
    let layouts = ed.ext.get_or_default::<Layouts>();
    let states = layouts.tabs(frame, count + 1);
    states.remove(index);
    let recent = states
        .iter()
        .enumerate()
        .max_by_key(|(_, s)| s.used)
        .map_or(0, |(i, _)| i);
    for view in tab.windows() {
        ops::close_view(ed, view);
    }
    if was_current {
        if let Some(f) = ed.frames.get_mut(frame) {
            f.current = recent.min(count - 1);
        }
        ed.routing_changed(RouteChange::Focus);
        ops::focus_moved(ed, frame);
    }
    ops::layout_changed(ed, frame);
    Ok(())
}

pub fn close_other_tabs(ed: &mut Editor, frame: FrameId) {
    let Some(f) = ed.frames.get(frame) else {
        return;
    };
    let (current, count) = (f.current, f.tabs.len());
    for index in (0..count).rev().filter(|i| *i != current) {
        // Each index exists and a tab stays, so neither refusal can happen.
        let _ = close_tab(ed, frame, index);
    }
}

pub fn rename_title(ed: &Editor, frame: FrameId, index: usize, input: &str) -> Result<Arc<str>, TabError> {
    let text = crate::prompt::clean_name(input).map_err(|_| TabError::Control)?;
    let tabs = &ed.frames.get(frame).ok_or(TabError::NoTab)?.tabs;
    let tab = tabs.get(index).ok_or(TabError::NoTab)?;
    let Some(title) = explicit(Some(text)) else {
        return Ok(automatic(ed, tab));
    };
    if tabs
        .iter()
        .enumerate()
        .any(|(i, t)| i != index && name(ed, t) == title)
    {
        return Err(TabError::Taken(title));
    }
    Ok(title)
}

/// An empty name restores automatic naming.
pub fn rename_tab(ed: &mut Editor, frame: FrameId, index: usize, name: &str) -> Result<(), TabError> {
    rename_title(ed, frame, index, name)?;
    let tab = ed
        .frames
        .get_mut(frame)
        .and_then(|f| f.tabs.get_mut(index))
        .ok_or(TabError::NoTab)?;
    tab.explicit_name = explicit(Some(name.trim()));
    ops::layout_changed(ed, frame);
    Ok(())
}

/// Put the current tab last so `tab.switch` defaults to the most recent other tab.
pub fn by_recency(ed: &Editor, frame: FrameId) -> Vec<(usize, Arc<str>)> {
    let Some(f) = ed.frames.get(frame) else {
        return Vec::new();
    };
    let layouts = ed.ext.get::<Layouts>();
    let used = |i: usize| layouts.map_or(0, |l| l.used(frame, i));
    let mut order: Vec<usize> = (0..f.tabs.len()).collect();
    order.sort_by_key(|&i| (i == f.current, std::cmp::Reverse(used(i))));
    order
        .into_iter()
        .map(|i| (i, self::name(ed, &f.tabs[i])))
        .collect()
}

pub fn switch_choices(ed: &Editor, frame: FrameId) -> Vec<(usize, Arc<str>)> {
    let mut choices = by_recency(ed, frame);
    if choices.len() > 1 {
        choices.pop(); // by_recency puts the current tab last.
    }
    let names: HashSet<_> = choices.iter().map(|(_, name)| name.clone()).collect();
    let mut assigned = HashSet::new();
    for (_, name) in &mut choices {
        if !assigned.insert(name.clone()) {
            *name = crate::buffer::name::unique_name(name, |s| names.contains(s) || assigned.contains(s));
            assigned.insert(name.clone());
        }
    }
    choices
}

pub fn named(ed: &Editor, frame: FrameId, name: &str) -> Option<usize> {
    ed.frames
        .get(frame)?
        .tabs
        .iter()
        .position(|tab| *self::name(ed, tab) == *name)
}

pub fn before_change(ed: &mut Editor, frame: FrameId) {
    if let Some(index) = ed.frames.get(frame).map(|f| f.current) {
        before_change_at(ed, frame, index);
    }
}

pub(crate) fn before_change_at(ed: &mut Editor, frame: FrameId, index: usize) {
    let Some(count) = ed.frames.get(frame).map(|f| f.tabs.len()) else {
        return;
    };
    let pending = ed
        .ext
        .get_or_default::<Layouts>()
        .tab(frame, index, count)
        .is_some_and(|s| s.pending.is_some());
    if pending {
        return;
    }
    let Some(config) = ed
        .frames
        .get(frame)
        .and_then(|f| f.tabs.get(index))
        .map(|tab| WindowConfig::of_tab(ed, tab))
    else {
        return;
    };
    if let Some(state) = ed.ext.get_or_default::<Layouts>().tab(frame, index, count) {
        state.pending = Some(config);
    }
}

/// The post-command hook commits pending layouts even for tabs no longer selected.
pub(crate) fn commit_history(ed: &mut Editor) {
    let Some(layouts) = ed.ext.get_mut::<Layouts>() else {
        return;
    };
    let mut pending = Vec::new();
    for (frame, states) in layouts.all_tabs() {
        for (index, state) in states.iter_mut().enumerate() {
            if let Some(config) = state.pending.take() {
                pending.push((*frame, index, config));
            }
        }
    }
    for (frame, index, config) in pending {
        record_change(ed, frame, index, config);
    }
}

fn record_change(ed: &mut Editor, frame: FrameId, index: usize, mut config: WindowConfig) {
    ed.flush_all();
    let Some(tab) = ed.frames.get(frame).and_then(|f| f.tabs.get(index)) else {
        return;
    };
    let mut current = WindowConfig::of_tab(ed, tab);
    // A text revision alone isn't a layout change.
    for (old, new) in config.windows_mut().into_iter().zip(current.windows_mut()) {
        new.at = old.at;
    }
    if config == current {
        return;
    }
    let tabs = &mut ed.frames[frame].tabs;
    push_bounded(&mut tabs[index].history, config);
    if let Some(state) = ed.ext.get_or_default::<Layouts>().tab(frame, index, tabs.len()) {
        state.forward.clear();
    }
}

fn push_bounded(history: &mut Vec<WindowConfig>, config: WindowConfig) {
    history.push(config);
    if history.len() > HISTORY_LIMIT {
        history.remove(0);
    }
}

pub fn history_back(ed: &mut Editor, frame: FrameId) -> Result<(), TabError> {
    walk(ed, frame, true)
}

pub fn history_forward(ed: &mut Editor, frame: FrameId) -> Result<(), TabError> {
    walk(ed, frame, false)
}

fn walk(ed: &mut Editor, frame: FrameId, back: bool) -> Result<(), TabError> {
    let (index, count) = ed
        .frames
        .get(frame)
        .map(|f| (f.current, f.tabs.len()))
        .ok_or(TabError::NoTab)?;
    // Changes outside commands can still be pending when navigating history.
    let pending = ed
        .ext
        .get_or_default::<Layouts>()
        .tab(frame, index, count)
        .and_then(|s| s.pending.take());
    if let Some(config) = pending {
        record_change(ed, frame, index, config);
    }
    let tab = ed
        .frames
        .get(frame)
        .and_then(|f| f.tab())
        .ok_or(TabError::NoTab)?;
    let current = WindowConfig::of_tab(ed, tab);
    let target = if back {
        ed.frames
            .get_mut(frame)
            .and_then(|f| f.tab_mut())
            .and_then(|t| t.history.pop())
    } else {
        ed.ext
            .get_or_default::<Layouts>()
            .tab(frame, index, count)
            .and_then(|s| s.forward.pop())
    }
    .ok_or(TabError::NoHistory)?;
    if back {
        if let Some(state) = ed.ext.get_or_default::<Layouts>().tab(frame, index, count) {
            push_bounded(&mut state.forward, current);
            state.pending = None;
        }
    } else if let Some(t) = ed.frames.get_mut(frame).and_then(|f| f.tab_mut()) {
        push_bounded(&mut t.history, current);
    }
    config::restore(ed, frame, index, &target);
    Ok(())
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
