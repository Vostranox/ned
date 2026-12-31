// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A hidden layout keeps its views alive to preserve histories and selections.
//! Recreate views that were closed or are now shown in another frame.

use std::sync::Arc;

use ned_base::{BufferId, FrameId, ViewId};
use rustc_hash::FxHashSet;

use crate::editor::{Editor, RouteChange};
use crate::view::config::{self, LayoutRecord, WindowRecord};
use crate::view::ops::Layouts;
use crate::view::tab::{Tab, TabId};
use crate::view::view::ViewRole;
use crate::view::{WindowConfig, ops};

#[derive(Clone, Debug, PartialEq)]
pub struct TabLayout {
    /// A tab returning from a hidden space keeps its ID. New tabs and copies have none yet.
    pub id: Option<TabId>,
    /// The name `tab.rename` gave it; `None` follows its buffers.
    pub name: Option<Arc<str>>,
    /// When this tab was last current on the editor's selection counter.
    pub used: u64,
    pub config: WindowConfig,
    pub history: Vec<WindowConfig>,
    pub forward: Vec<WindowConfig>,
    pub last_popup: Option<(BufferId, Option<u16>)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub tabs: Vec<TabLayout>,
    pub current: usize,
}

impl Layout {
    pub fn of_frame(ed: &Editor, frame: FrameId) -> Option<Layout> {
        let f = ed.frames.get(frame)?;
        let states = ed.ext.get::<Layouts>();
        let tabs = f
            .tabs
            .iter()
            .enumerate()
            .map(|(at, tab)| {
                let state = states.and_then(|s| s.state(frame, at));
                TabLayout {
                    id: Some(tab.id),
                    name: tab.explicit_name.clone(),
                    used: state.map_or(0, |s| s.used),
                    config: WindowConfig::of_tab(ed, tab),
                    history: tab.history.clone(),
                    forward: state.map(|s| s.forward.clone()).unwrap_or_default(),
                    last_popup: state.and_then(|s| s.last_popup),
                }
            })
            .collect();
        Some(Layout {
            tabs,
            current: f.current,
        })
    }

    pub(super) fn of_buffer(ed: &mut Editor, buffer: BufferId) -> Layout {
        let view = ops::open_view(ed, buffer, ViewRole::Window);
        let config = WindowConfig::of_tab(ed, &Tab::new(None, view));
        Layout {
            tabs: vec![TabLayout {
                id: None,
                name: None,
                used: 0,
                config,
                history: Vec::new(),
                forward: Vec::new(),
                last_popup: None,
            }],
            current: 0,
        }
    }

    pub(crate) fn selected_buffer(&self, ed: &Editor) -> Option<BufferId> {
        let window = selected_window(&self.tabs.get(self.current)?.config)?;
        shown_buffer(ed, window)
    }

    pub(super) fn contains_view(&self, view: ViewId) -> bool {
        self.tabs.iter().any(|tab| {
            let mut found = false;
            for_each_window(&tab.config, &mut |w| found |= w.view == Some(view));
            found
        })
    }

    pub fn views(&self) -> Vec<ViewId> {
        let mut views = Vec::new();
        for tab in &self.tabs {
            for_each_window(&tab.config, &mut |w| views.extend(w.view));
        }
        views
    }
}

pub(super) fn shown_buffer(ed: &Editor, window: &WindowRecord) -> Option<BufferId> {
    window
        .view
        .and_then(|v| ed.views.get(v))
        .map(|v| v.buffer)
        .or_else(|| config::find_buffer(ed, window))
}

/// Removing a panel shifts later windows and both side slots down one index.
pub(super) fn remove_panel(
    ed: &Editor,
    config: &mut WindowConfig,
    buffer: BufferId,
    closed: &mut Vec<ViewId>,
) {
    if config.sides.is_empty() {
        return;
    }
    let mut at = config.buffers().len() - config.sides.len() - config.slots().count();
    config.sides.retain(|side| {
        if shown_buffer(ed, &side.window) != Some(buffer) {
            at += 1;
            return true;
        }
        closed.extend(side.window.view);
        if config.selected == at {
            config.selected = 0;
        } else if config.selected > at {
            config.selected -= 1;
        }
        false
    });
}

fn for_each_window(config: &WindowConfig, f: &mut impl FnMut(&WindowRecord)) {
    fn walk(node: &LayoutRecord, f: &mut impl FnMut(&WindowRecord)) {
        match node {
            LayoutRecord::Leaf(w) => f(w),
            LayoutRecord::Split { children, .. } => children.iter().for_each(|(c, _)| walk(c, f)),
        }
    }
    walk(&config.root, f);
    config.sides.iter().for_each(|s| f(&s.window));
    config.slots().for_each(|s| f(&s.window));
}

/// Window order must match `WindowConfig::selected`.
/// The top slot keeps its index even when the bottom slot is empty.
fn selected_window(config: &WindowConfig) -> Option<&WindowRecord> {
    fn leaves<'a>(node: &'a LayoutRecord, out: &mut Vec<&'a WindowRecord>) {
        match node {
            LayoutRecord::Leaf(w) => out.push(w),
            LayoutRecord::Split { children, .. } => children.iter().for_each(|(c, _)| leaves(c, out)),
        }
    }
    let mut windows = Vec::new();
    leaves(&config.root, &mut windows);
    windows.extend(config.sides.iter().map(|s| &s.window));
    match config.selected.checked_sub(windows.len()) {
        None => windows.get(config.selected).copied(),
        Some(0) => config.side.as_ref().map(|s| &s.window),
        Some(1) => config.top.as_ref().map(|s| &s.window),
        Some(_) => None,
    }
}

/// Hidden views track edits such as terminal output. Recorded offsets stay fixed.
/// Take positions only from hidden views. A visible view belongs to another frame.
pub(crate) fn refreshed(ed: &Editor, layout: &Layout) -> Layout {
    let mut layout = layout.clone();
    for tab in &mut layout.tabs {
        for w in tab.config.windows_mut() {
            let Some(v) = w.view.and_then(|view| ed.views.get(view)) else {
                if w.restored.is_some()
                    && let Some(buffer) = config::find_buffer(ed, w).and_then(|b| ed.buffers.get(b))
                {
                    w.name_buffer(buffer);
                }
                continue;
            };
            if ops::locate(ed, v.id).is_none() {
                // The live view has already followed edits. Record its revision with its positions.
                if let Some(current) = config::record_window(ed, v) {
                    *w = current;
                }
            } else if let Some(buffer) = ed.buffers.get(v.buffer) {
                w.name_buffer(buffer);
            }
        }
    }
    layout
}

/// If all buffers survive, restore over the first one to avoid recreating `scratch`.
pub(crate) fn every_buffer(ed: &Editor, layout: &Layout) -> Option<BufferId> {
    let mut first = None;
    let mut all = true;
    for tab in &layout.tabs {
        for_each_window(&tab.config, &mut |w| match config::find_buffer(ed, w) {
            Some(b) => {
                first.get_or_insert(b);
            }
            None => all = false,
        });
    }
    first.filter(|_| all)
}

/// The returned views stay alive until the caller records or releases them.
pub(crate) fn lay_out(
    ed: &mut Editor,
    frame: FrameId,
    layout: Option<&Layout>,
    default: BufferId,
) -> Vec<ViewId> {
    let Some(f) = ed.frames.get_mut(frame) else {
        return Vec::new();
    };
    let left: Vec<ViewId> = std::mem::take(&mut f.tabs)
        .iter()
        .flat_map(Tab::windows)
        .collect();
    // Recency, side windows and pending history belong to the tabs that just left.
    ops::frame_deleted(ed, frame);
    let tabs = layout.map_or(&[][..], |l| &l.tabs);
    for (index, recorded) in tabs.iter().enumerate() {
        // `config::restore` closes the temporary window unless the layout keeps it.
        push_tab(ed, frame, default, Some(recorded));
        config::restore(ed, frame, index, &recorded.config);
    }
    if tabs.is_empty() {
        push_tab(ed, frame, default, None);
    }
    put_tab_states(ed, frame, tabs);
    let Some(f) = ed.frames.get_mut(frame) else {
        return left;
    };
    let current = layout
        .map_or(0, |l| l.current)
        .min(f.tabs.len().saturating_sub(1));
    f.current = current;
    let selected = f.tab().map(|t| t.selected);
    // With `f.current` already set, `select_tab` only notes the tab's use. Focus and layout still
    // need updating even when the new tab has the same index as the old one.
    let _ = crate::view::tab::select_tab(ed, frame, current);
    if let Some(view) = selected {
        ops::note_selected(ed, view);
    }
    ed.routing_changed(RouteChange::Focus);
    ops::focus_moved(ed, frame);
    ops::layout_changed(ed, frame);
    left
}

fn put_tab_states(ed: &mut Editor, frame: FrameId, tabs: &[TabLayout]) {
    let count = ed.frames.get(frame).map_or(0, |f| f.tabs.len());
    let states = ed.ext.get_or_default::<Layouts>();
    for (at, recorded) in tabs.iter().enumerate() {
        if let Some(state) = states.tab(frame, at, count) {
            state.forward.clone_from(&recorded.forward);
            state.used = recorded.used;
            state.last_popup = recorded.last_popup;
        }
    }
}

fn push_tab(ed: &mut Editor, frame: FrameId, buffer: BufferId, recorded: Option<&TabLayout>) {
    let view = ops::open_view(ed, buffer, ViewRole::Window);
    match ed.frames.get_mut(frame) {
        Some(f) => {
            let mut tab = Tab::new(recorded.and_then(|t| t.name.clone()), view);
            if let Some(recorded) = recorded {
                tab.id = recorded.id.unwrap_or(tab.id);
                tab.history.clone_from(&recorded.history);
            }
            f.tabs.push(tab);
        }
        None => ops::close_view(ed, view),
    }
}

pub(crate) fn release(ed: &mut Editor, candidates: &[ViewId], kept: &FxHashSet<ViewId>) {
    for &view in candidates {
        if ed.views.contains_key(view) && !kept.contains(&view) && ops::locate(ed, view).is_none() {
            ops::close_view(ed, view);
        }
    }
}
