// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Window layouts for tab history and sessions. Reusing a live view preserves its history,
//! flags and Lua handles. If the recorded buffer is gone, a reused view keeps its buffer
//! and a new view takes the selected window's buffer.

use std::collections::HashMap;
use std::path::PathBuf;

use ned_base::{AnchorId, BufferId, ColumnUnit, FrameId, Pos, Version, ViewId};
use ned_layout::Top;
use ned_text::{Assoc, ChangeSet, RegionState, Selection, SelectionSet, Text};
use serde::{Deserialize, Serialize};

use super::side::{self, SidePlace};
use super::tab::{SideSlot, Tab};
use super::view::{View, ViewRole};
use super::window::{Axis, WindowTree};
use crate::buffer::{Buffer, name::file_path};
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

/// A buffer extension naming the anchor just after a variable-length output header.
#[derive(Clone, Copy, Debug)]
pub struct OutputStart(pub AnchorId);

/// A zoom belongs to the displayed buffer and its window. The same buffer
/// can be zoomed in several tabs, each with a different layout.
#[derive(Default)]
struct Zoomed(HashMap<ViewId, WindowConfig>);

pub fn remember_zoom(ed: &mut Editor, view: ViewId, layout: WindowConfig) {
    let Some(window) = ed.views.get(view) else { return };
    if let Some(buffer) = ed.buffers.get_mut(window.buffer) {
        let saved = &mut buffer.ext.get_or_default::<Zoomed>().0;
        saved.retain(|v, _| ed.views.get(*v).is_some_and(|w| w.buffer == window.buffer));
        saved.insert(view, layout);
    }
}

pub fn unzoom(ed: &mut Editor, view: ViewId) -> bool {
    let Some(mut layout) = ed
        .views
        .get(view)
        .and_then(|v| ed.buffers.get_mut(v.buffer))
        .and_then(|b| b.ext.get_mut::<Zoomed>())
        .and_then(|z| z.0.remove(&view))
    else {
        return false;
    };
    let Some(at) = super::ops::locate(ed, view) else {
        return false;
    };
    ed.flush_all();
    let Some(frame) = ed.frames.get(at.frame) else {
        return false;
    };
    let tab = &frame.tabs[at.tab];
    if side::main_count(ed, at.frame, at.tab, tab) + tab.slots().count() != 1 {
        // Keep the layout the user made during the zoom.
        return false;
    }
    // delete_others leaves side panels live. Keep their current views, positions
    // and preferences. A selected popup is indexed after all the side panels.
    let current = WindowConfig::of_tab(ed, tab);
    if layout.selected >= layout.buffers().len() - layout.slots().count() {
        layout.selected = layout.selected - layout.sides.len() + current.sides.len();
    }
    layout.sides = current.sides;
    layout.side_preferences = current.side_preferences;
    if at.tab == frame.current {
        restore_current(ed, at.frame, &layout)
    } else {
        restore(ed, at.frame, at.tab, &layout)
    }
}

/// Restore before window cleanup can replace the buffer or close its popup.
pub(super) fn unzoom_buffer(ed: &mut Editor, buffer: BufferId) {
    if let Some(saved) = ed.buffers.get(buffer).and_then(|b| b.ext.get::<Zoomed>()) {
        let views: Vec<_> = saved.0.keys().copied().collect();
        for view in views {
            if ed.views.get(view).is_some_and(|v| v.buffer == buffer) {
                unzoom(ed, view);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowRecord {
    pub buffer: String,
    pub file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_dir: Option<PathBuf>,
    pub top_line: u32,
    /// The selections as (head, mark) byte offsets, the primary first.
    pub selections: Vec<(usize, Option<usize>)>,
    /// Marks only make sense in the text they came from or a known revision of it.
    #[serde(skip)]
    pub(crate) at: Option<(BufferId, Version)>,
    #[serde(skip)]
    pub region: RegionState,
    #[serde(skip)]
    pub rectangle: bool,
    #[serde(skip)]
    pub view: Option<ViewId>,
    /// The live buffer recorded here or supplied by a session restore. It can outlive its view.
    #[serde(skip)]
    pub restored: Option<BufferId>,
    /// Resume following output only if the same live buffer comes back.
    #[serde(skip)]
    pub following: Option<BufferId>,
    /// The output's buffer, start anchor and position when the layout was recorded.
    #[serde(skip)]
    pub output_start: Option<(BufferId, AnchorId, Pos)>,
}

impl WindowRecord {
    /// A deferred file keeps its path too, in case it is closed and visited again.
    pub(crate) fn name_buffer(&mut self, buffer: &Buffer) {
        self.restored = Some(buffer.id);
        self.buffer = buffer.name().to_string();
        self.file = file_path(buffer).map(PathBuf::from);
    }

    fn clear_marks(&mut self) {
        for (_, mark) in &mut self.selections {
            *mark = None;
        }
        self.region = RegionState::Inactive;
        self.rectangle = false;
    }

    fn map_selections(&mut self, step: &ChangeSet, gravity: Assoc) {
        let mut changed = false;
        for (head, mark) in &mut self.selections {
            let Some(end) = mark.filter(|_| self.region.is_active()) else {
                *head = step.map(*head, gravity);
                *mark = mark.map(|p| step.map(p, Assoc::Before));
                continue;
            };
            if *head == end {
                *head = step.map(*head, gravity);
                *mark = Some(*head);
                continue;
            }
            // Keep insertions at either edge outside the selection. An edit
            // inside any selected range makes the next cut ambiguous.
            let (lo, hi) = ((*head).min(end), (*head).max(end));
            let edits = step.edits();
            let i = edits.partition_point(|e| e.at.end <= lo);
            changed |= edits.get(i).is_some_and(|e| e.at.start < hi);
            let start = step.map(lo, Assoc::After);
            let stop = step.map(hi, Assoc::Before);
            (*head, *mark) = if *head == lo {
                (start, Some(stop))
            } else {
                (stop, Some(start))
            };
        }
        if changed {
            self.clear_marks();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum LayoutRecord {
    Leaf(WindowRecord),
    /// `horizontal` puts children side by side.
    Split {
        horizontal: bool,
        children: Vec<(LayoutRecord, f32)>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SideRecord {
    pub window: WindowRecord,
    pub rows: u16,
    pub no_other_window: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SideWindowRecord {
    pub window: WindowRecord,
    pub place: SidePlace,
    pub no_other_window: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowConfig {
    pub root: LayoutRecord,
    /// The selected window's index: the main windows in tree order, then the side windows; one past the
    /// last of them names the bottom side slot, two past it the top one.
    pub selected: usize,
    #[serde(default)]
    pub side: Option<SideRecord>,
    #[serde(default)]
    pub top: Option<SideRecord>,
    /// The left and right side windows, in the order they opened.
    #[serde(default)]
    pub sides: Vec<SideWindowRecord>,
    /// Column widths and the geometry of sections closed in this tab.
    #[serde(default, skip_serializing_if = "side::SidePreferences::is_empty")]
    pub side_preferences: side::SidePreferences,
}

impl WindowConfig {
    pub fn of_tab(ed: &Editor, tab: &Tab) -> WindowConfig {
        let (sides, side_preferences) = side_windows_of(ed, tab);
        let main = side::main_tree(&tab.root, &sides);
        let mut order = main.views();
        order.extend(sides.iter().map(|s| s.view));
        let selected = order
            .iter()
            .position(|v| *v == tab.selected)
            .or_else(|| {
                let top = tab.slot_of(tab.selected)?;
                Some(order.len() + usize::from(top))
            })
            .unwrap_or(0);
        let slot = |slot: Option<SideSlot>| {
            let slot = slot?;
            let view = ed.views.get(slot.view)?;
            Some(SideRecord {
                window: record_window(ed, view)?,
                rows: slot.rows,
                no_other_window: view.skipped_by_other(),
            })
        };
        let (side, top) = (slot(tab.side), slot(tab.top));
        let sides = sides
            .iter()
            .filter_map(|s| {
                let view = ed.views.get(s.view)?;
                Some(SideWindowRecord {
                    window: record_window(ed, view)?,
                    place: SidePlace::from(s),
                    no_other_window: view.no_other_window,
                })
            })
            .collect();
        WindowConfig {
            root: record_tree(ed, &main),
            selected,
            side,
            top,
            sides,
            side_preferences,
        }
    }

    /// Main windows in tree order, then side windows, bottom slot and top slot.
    pub fn buffers(&self) -> Vec<&str> {
        let mut out = Vec::new();
        names(&self.root, &mut out);
        out.extend(self.sides.iter().map(|s| s.window.buffer.as_str()));
        out.extend(self.slots().map(|s| s.window.buffer.as_str()));
        out
    }

    pub fn slots(&self) -> impl Iterator<Item = &SideRecord> {
        self.side.iter().chain(&self.top)
    }

    /// Every recorded window, in the order of [`WindowConfig::buffers`].
    pub fn windows_mut(&mut self) -> Vec<&mut WindowRecord> {
        fn leaves<'a>(node: &'a mut LayoutRecord, out: &mut Vec<&'a mut WindowRecord>) {
            match node {
                LayoutRecord::Leaf(w) => out.push(w),
                LayoutRecord::Split { children, .. } => children.iter_mut().for_each(|(c, _)| leaves(c, out)),
            }
        }
        let mut out = Vec::new();
        leaves(&mut self.root, &mut out);
        out.extend(self.sides.iter_mut().map(|s| &mut s.window));
        out.extend(self.side.iter_mut().chain(&mut self.top).map(|s| &mut s.window));
        out
    }
}

fn side_windows_of(ed: &Editor, tab: &Tab) -> (Vec<side::SideWindow>, side::SidePreferences) {
    ed.frames
        .iter()
        .find_map(|(id, f)| {
            let index = f.tabs.iter().position(|t| std::ptr::eq(t, tab))?;
            let state = ed.ext.get::<super::ops::Layouts>()?.state(id, index)?;
            Some((
                side::windows(ed, id, index).to_vec(),
                state.sides.preferences.recorded(ed),
            ))
        })
        .unwrap_or_default()
}

fn names<'a>(node: &'a LayoutRecord, out: &mut Vec<&'a str>) {
    match node {
        LayoutRecord::Leaf(w) => out.push(&w.buffer),
        LayoutRecord::Split { children, .. } => children.iter().for_each(|(c, _)| names(c, out)),
    }
}

fn record_tree(ed: &Editor, tree: &WindowTree) -> LayoutRecord {
    match tree {
        WindowTree::Leaf(v) => {
            let window = ed.views.get(*v).and_then(|view| record_window(ed, view));
            LayoutRecord::Leaf(window.unwrap_or_else(empty_record))
        }
        WindowTree::Split { axis, children } => LayoutRecord::Split {
            horizontal: *axis == Axis::Horizontal,
            children: children
                .iter()
                .map(|(c, share)| (record_tree(ed, c), *share))
                .collect(),
        },
    }
}

pub fn record_window(ed: &Editor, view: &View) -> Option<WindowRecord> {
    let buffer = ed.buffers.get(view.buffer)?;
    if let Some(saved) = crate::session::restore::pending_position(ed, view.buffer, view.id) {
        let mut window = saved.clone();
        window.view = Some(view.id);
        window.name_buffer(buffer);
        return Some(window);
    }
    let head = view.sels.primary().head;
    // Messages follows from either end of the newest entry and lands on its first line.
    let follows = view
        .output_following()
        .unwrap_or(buffer.output_point == Some(head))
        || (ed.messages.buffer == Some(view.buffer) && head == buffer.text().len());
    let primary = view.sels.primary_index();
    let mut selections: Vec<(usize, Option<usize>)> = Vec::with_capacity(view.sels.len());
    selections.extend(view.sels.get(primary).map(|s| (s.head, s.mark)));
    selections.extend(
        view.sels
            .as_slice()
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != primary)
            .map(|(_, s)| (s.head, s.mark)),
    );
    let mut window = WindowRecord {
        buffer: buffer.name().to_string(),
        file: file_path(buffer).map(PathBuf::from),
        inherited_dir: view.inherited_dir.clone(),
        top_line: view.layout.top().block,
        at: Some((view.buffer, buffer.version())),
        selections,
        region: view.sels.region,
        rectangle: view.sels.rect,
        view: Some(view.id),
        restored: Some(view.buffer),
        output_start: buffer.ext.get::<OutputStart>().and_then(|&OutputStart(anchor)| {
            buffer
                .anchors()
                .pos(anchor)
                .map(|start| (view.buffer, anchor, start))
        }),
        following: (follows && view.sels.len() == 1 && !view.sels.region.is_active()).then_some(view.buffer),
    };
    crate::session::restore::record_tail(buffer, view, &mut window);
    Some(window)
}

struct Restore {
    frame: FrameId,
    tab: usize,
    default: BufferId,
    windows: Vec<ViewId>,
    kept: Vec<ViewId>,
}

/// Returns false if the frame, tab or selected view is missing.
pub fn restore(ed: &mut Editor, frame: FrameId, tab: usize, config: &WindowConfig) -> bool {
    let Some(current) = ed
        .frames
        .get(frame)
        .and_then(|f| f.tabs.get(tab))
        .and_then(|t| ed.views.get(t.selected))
        .map(|v| v.buffer)
    else {
        return false;
    };
    let mut r = Restore {
        frame,
        tab,
        default: current,
        windows: Vec::new(),
        kept: Vec::new(),
    };
    let main = build_tree(ed, &config.root, &mut r);
    let placed: Vec<(ViewId, SidePlace)> = config
        .sides
        .iter()
        .map(|s| {
            let view = place_window(ed, &s.window, ViewRole::Window, &mut r);
            if let Some(v) = ed.views.get_mut(view) {
                v.no_other_window = s.no_other_window;
            }
            r.windows.push(view);
            (view, s.place.clone())
        })
        .collect();
    let root = side::restore(ed, frame, tab, main, &placed, &config.side_preferences);
    let mut slot = |record: &Option<SideRecord>| {
        let s = record.as_ref()?;
        let role = ViewRole::Popup {
            no_other_window: s.no_other_window,
        };
        let view = place_window(ed, &s.window, role, &mut r);
        Some(SideSlot {
            view,
            rows: s.rows,
            fit: None,
        })
    };
    let (side, top) = (slot(&config.side), slot(&config.top));
    let past = config.selected.checked_sub(r.windows.len());
    let selected = r
        .windows
        .get(config.selected)
        .copied()
        .or_else(|| match past {
            Some(0) => side.map(|s| s.view),
            Some(1) => top.map(|s| s.view),
            _ => None,
        })
        .unwrap_or_else(|| root.first());
    let Some(t) = ed.frames.get_mut(frame).and_then(|f| f.tabs.get_mut(tab)) else {
        return false;
    };
    let old = std::mem::replace(&mut t.root, root);
    let old_slots = [
        std::mem::replace(&mut t.side, side),
        std::mem::replace(&mut t.top, top),
    ];
    t.selected = selected;
    // The tab's side windows were leaves of the old tree.
    let old_views = old
        .views()
        .into_iter()
        .chain(old_slots.into_iter().flatten().map(|s| s.view));
    for view in old_views {
        if !r.kept.contains(&view) {
            super::ops::close_view(ed, view);
        }
    }
    super::ops::note_selected(ed, selected);
    super::ops::layout_changed(ed, frame);
    true
}

/// Adds the replaced layout to the tab's history.
pub fn restore_current(ed: &mut Editor, frame: FrameId, config: &WindowConfig) -> bool {
    let Some(index) = ed.frames.get(frame).map(|f| f.current) else {
        return false;
    };
    super::tab::before_change(ed, frame);
    restore(ed, frame, index, config)
}

fn build_tree(ed: &mut Editor, node: &LayoutRecord, r: &mut Restore) -> WindowTree {
    match node {
        LayoutRecord::Leaf(window) => {
            let view = place_window(ed, window, ViewRole::Window, r);
            r.windows.push(view);
            WindowTree::Leaf(view)
        }
        LayoutRecord::Split { horizontal, children } => {
            // In a hand-written record, a nonpositive or nonfinite share counts as an equal part.
            let equal = 1.0 / children.len().max(1) as f32;
            let mut built: Vec<(WindowTree, f32)> = children
                .iter()
                .map(|(c, share)| {
                    let share = if share.is_finite() && *share > 0.0 {
                        *share
                    } else {
                        equal
                    };
                    (build_tree(ed, c, r), share)
                })
                .collect();
            if built.len() < 2 {
                // A record written by hand may hold a split of one window (it is that window) or of none.
                return match built.pop() {
                    Some((only, _)) => only,
                    None => {
                        let view = place_window(ed, &empty_record(), ViewRole::Window, r);
                        r.windows.push(view);
                        WindowTree::Leaf(view)
                    }
                };
            }
            let axis = if *horizontal {
                Axis::Horizontal
            } else {
                Axis::Vertical
            };
            WindowTree::Split {
                axis,
                children: built,
            }
        }
    }
}

pub(crate) fn empty_record() -> WindowRecord {
    WindowRecord {
        buffer: String::new(),
        file: None,
        inherited_dir: None,
        top_line: 0,
        at: None,
        selections: Vec::new(),
        region: RegionState::Inactive,
        rectangle: false,
        view: None,
        restored: None,
        following: None,
        output_start: None,
    }
}

fn place_window(ed: &mut Editor, window: &WindowRecord, role: ViewRole, r: &mut Restore) -> ViewId {
    match window.view.filter(|v| reusable(ed, *v, role, r)) {
        Some(view) => {
            reuse_window(ed, view, window, role);
            r.kept.push(view);
            view
        }
        None => build_window(ed, window, r.default, role),
    }
}

/// A detached view may still belong to another space.
fn reusable(ed: &Editor, view: ViewId, role: ViewRole, r: &Restore) -> bool {
    let same_role = ed.views.get(view).is_some_and(|v| {
        matches!(
            (v.role, role),
            (ViewRole::Window, ViewRole::Window) | (ViewRole::Popup { .. }, ViewRole::Popup { .. })
        )
    });
    if !same_role || r.kept.contains(&view) {
        return false;
    }
    match super::ops::locate(ed, view) {
        Some(at) => (at.frame, at.tab) == (r.frame, r.tab),
        None => !crate::space::keeps_view(ed, view),
    }
}

fn reuse_window(ed: &mut Editor, view: ViewId, window: &WindowRecord, role: ViewRole) {
    let Some(buffer) = find_buffer(ed, window) else {
        if let Some(v) = ed.views.get_mut(view) {
            v.role = role;
        }
        return;
    };
    ed.show_buffer(view, buffer);
    restore_position(ed, view, window, role);
}

fn build_window(ed: &mut Editor, window: &WindowRecord, default: BufferId, role: ViewRole) -> ViewId {
    let Some(buffer) = find_buffer(ed, window) else {
        return ed.create_view(default, role, 0);
    };
    let view = ed.create_view(buffer, role, 0);
    restore_position(ed, view, window, role);
    view
}

/// A saved reader returns to its recorded text. A follower returns to the current output.
pub(crate) fn restore_position(ed: &mut Editor, view: ViewId, record: &WindowRecord, role: ViewRole) {
    let Ok(id) = super::flushed_buffer_of(ed, view) else {
        return;
    };
    let Some(buffer) = ed.buffers.get(id) else { return };
    let mut window = crate::session::restore::initial_position(buffer, record);
    if window.at != Some((id, buffer.version())) {
        let changes = window
            .at
            .filter(|(source, _)| *source == id && (buffer.file.is_some() || buffer.user_scratch()))
            .and_then(|(_, version)| buffer.changes().steps_since(version));
        let window = window.to_mut();
        if let Some(changes) = changes {
            let gravity = ed.views[view].head_gravity;
            for step in changes {
                window.map_selections(step, gravity);
            }
        } else {
            // Only the primary position is safe to use as a navigation hint.
            window.selections.truncate(1);
            window.clear_marks();
        }
    }
    let text = buffer.text();
    // Output is appended after a header whose length can change. The same anchor
    // follows that header until the producer starts a new run.
    let header_end = window
        .output_start
        .filter(|(owner, _, _)| *owner == id)
        .and_then(|(_, anchor, old)| {
            let new = buffer.anchors().pos(anchor)?;
            if new == old {
                return None;
            }
            // The header's trailing line breaks move with the output. Keep positions on
            // those lines and clamp positions in deleted text to the end of the header.
            let breaks = text
                .rope()
                .bytes_at(new)
                .reversed()
                .take_while(|&b| b == b'\n')
                .count();
            Some((old.saturating_sub(breaks), new - breaks))
        });
    let mut sels = selections(&window.selections, |p| {
        let pos = match header_end {
            Some((old, new)) if p >= old => new + (p - old),
            Some((_, new)) => p.min(new),
            None => p,
        };
        clamp(text, pos)
    });
    let following = window.following == Some(id);
    if following && let Some(head) = buffer.output_point {
        sels.set(
            0,
            Selection {
                head,
                ..*sels.primary()
            },
        );
    }
    let v = &mut ed.views[view];
    if window.inherited_dir.is_some()
        && (crate::session::restore::inherits_directory(buffer)
            || crate::session::restore::is_placeholder(buffer))
    {
        v.inherited_dir.clone_from(&window.inherited_dir);
    }
    v.role = role;
    sels.set_region(window.region);
    sels.set_rect(window.rectangle);
    v.sels = sels;
    v.set_output_following((following || buffer.output_point.is_some()).then_some(following));
    v.layout.set_top(Top::at(window.top_line.min(text.line_count())));
    crate::session::restore::remember_position(ed, id, view, record);
}

/// A live buffer follows renames. A file can reopen under another name.
pub(crate) fn find_buffer(ed: &Editor, window: &WindowRecord) -> Option<BufferId> {
    if let Some(id) = window.restored.and_then(|b| crate::session::restore::live(ed, b)) {
        return Some(id);
    }
    match &window.file {
        Some(path) => ed.buffers.visiting(path),
        None if window.restored.is_none() => ed.buffers.by_name(&window.buffer),
        None => None,
    }
}

fn selections(recorded: &[(Pos, Option<Pos>)], at: impl Fn(Pos) -> Pos) -> SelectionSet {
    let mut iter = recorded.iter();
    let Some(&(head, mark)) = iter.next() else {
        return SelectionSet::new(0);
    };
    let mut sels = SelectionSet::new(at(head));
    sels.set(
        0,
        Selection {
            mark: mark.map(&at),
            ..*sels.primary()
        },
    );
    // `add` preserves the primary even when it inserts a selection before it.
    for &(head, mark) in iter {
        sels.add(Selection {
            mark: mark.map(&at),
            ..Selection::at(at(head))
        });
    }
    sels
}

/// Clamp to a character boundary at or before `p`.
pub(crate) fn clamp(text: &Text, p: Pos) -> Pos {
    let p = p.min(text.len());
    let line = text.line_of(p);
    let start = text.line_range(line).start;
    text.from_line_col(
        line,
        u32::try_from(p - start).unwrap_or(u32::MAX),
        ColumnUnit::Byte,
    )
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_are_clamped_to_the_text_and_its_characters() {
        let text = Text::from("aé\nb");
        assert_eq!(clamp(&text, 2), 1, "inside é");
        assert_eq!(clamp(&text, 3), 3);
        assert_eq!(clamp(&text, 99), 5, "the end");
        let sels = selections(&[(4, Some(99)), (0, None)], |p| clamp(&text, p));
        assert_eq!(sels.len(), 2);
        assert_eq!(sels.primary().head, 4);
        assert_eq!(sels.primary().mark, Some(5));
    }
}
