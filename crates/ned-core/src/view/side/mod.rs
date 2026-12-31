// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Left and right panels occupy the outer columns of the tab's window tree. Top and bottom use slots.
//! Main windows absorb frame resizes so the side columns keep their widths.
//! Every change of the windows records `Editor::routing_changed` and queues `layout.changed`.

mod section;
pub mod style;
pub(crate) use section::header_rows;
pub use section::{
    FONT_FAMILY, FONT_SCALE, POSITION, Position, Section, SectionState, SideFamily, SidePreferences, WIDTH,
    apply_font, collapse, font, next, placement, prose, reposition, sized,
};

pub(crate) fn install(
    reg: &mut crate::registry::Registrar<'_>,
) -> Result<(), crate::registry::RegisterError> {
    section::install(reg)?;
    style::install(reg)
}

use std::borrow::Cow;

use ned_base::{BufferId, FrameId, ViewId};
use ned_display::{Advance, MetricsTable};
use serde::{Deserialize, Serialize};

use super::display_rule::{self, DisplayParams, Fit};
use super::frame::metrics_of;
use super::ops::{self, Layouts};
use super::tab::{self, Tab};
use super::view::{Dedication, ViewRole};
use super::window::{Axis, CellRect, MIN_COLS, WindowTree};
use crate::cx::Cx;
use crate::editor::Editor;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
    Bottom,
    Top,
}

impl Side {
    pub fn name(self) -> &'static str {
        match self {
            Side::Left => "left",
            Side::Right => "right",
            Side::Bottom => "bottom",
            Side::Top => "top",
        }
    }

    pub fn slot_top(self) -> Option<bool> {
        match self {
            Side::Bottom => Some(false),
            Side::Top => Some(true),
            Side::Left | Side::Right => None,
        }
    }

    pub fn named(name: &str) -> Option<Side> {
        match name {
            "left" => Some(Side::Left),
            "right" => Some(Side::Right),
            "bottom" => Some(Side::Bottom),
            "top" => Some(Side::Top),
            _ => None,
        }
    }
}

pub const DEFAULT_COLS: u16 = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SideWindow {
    pub view: ViewId,
    pub side: Side,
    /// Its place among the windows of its side, the lowest at the top.
    pub slot: i32,
    /// The widest window sets the column width.
    pub cols: u16,
    /// After a drag, row counts set the proportions. `None` gets the average share.
    pub rows: Option<u16>,
    pub section: Option<SectionState>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SideSpec {
    /// Resolves a saved window after a restart. Within a session the handle follows renames.
    name: String,
    #[serde(skip)]
    buffer: Option<BufferId>,
    side: Side,
    slot: i32,
    cols: u16,
    rows: Option<u16>,
    section: Option<SectionState>,
    no_other_window: bool,
    dedicated: Dedication,
}

impl SideSpec {
    fn resolve(&self, ed: &Editor) -> Option<BufferId> {
        match self.buffer {
            Some(id) => crate::session::restore::live(ed, id),
            None => ed.buffers.by_name(&self.name),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TabSides {
    /// Opening order breaks ties within a slot.
    windows: Vec<SideWindow>,
    pub(crate) preferences: SidePreferences,
    /// Use the last fitted width when cell metrics are unavailable.
    frame_cols: u32,
    fit: Option<FitKey>,
}

#[derive(Clone, Debug, PartialEq)]
struct FitKey {
    area: CellRect,
    root: WindowTree,
    headers: FoldedHeaders,
    windows: Vec<SideWindow>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Toggled {
    Hidden(usize),
    Shown(usize),
}

pub fn windows(ed: &Editor, frame: FrameId, index: usize) -> &[SideWindow] {
    ed.ext
        .get::<Layouts>()
        .and_then(|layouts| layouts.state(frame, index))
        .map_or(&[], |state| state.sides.windows.as_slice())
}

fn sides_mut(ed: &mut Editor, frame: FrameId, index: usize) -> Option<&mut TabSides> {
    let count = ed.frames.get(frame)?.tabs.len();
    ed.ext
        .get_or_default::<Layouts>()
        .tab(frame, index, count)
        .map(|state| &mut state.sides)
}

pub fn side_of(ed: &Editor, view: ViewId) -> Option<SideWindow> {
    let loc = ops::locate(ed, view)?;
    find(ed, loc.frame, loc.tab, view)
}

/// Closing a selected panel returns focus to the last main window, even if another panel remains.
pub fn panel_selected(ed: &Editor, view: ViewId) -> bool {
    ops::locate(ed, view)
        .and_then(|loc| ops::selected(ed, loc.frame))
        .and_then(|selected| side_of(ed, selected))
        .is_some_and(|w| w.section.is_some())
}

/// Reserve this side window for marked buffers in the same section. Other buffers go to the main window.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeepsWindow;

/// The most recently used main window in `view`'s tab.
pub fn main_window(ed: &Editor, view: ViewId) -> Option<ViewId> {
    let loc = ops::locate(ed, view)?;
    let tab = ops::tab_at(ed, loc)?;
    let sides = windows(ed, loc.frame, loc.tab);
    tab.root
        .views()
        .into_iter()
        .filter(|v| !sides.iter().any(|s| s.view == *v))
        .max_by_key(|v| ed.views.get(*v).map_or(0, |v| v.used))
}

/// Two marked buffers without sections can share a side window.
pub fn rerouted(ed: &Editor, view: ViewId, buffer: BufferId) -> Option<ViewId> {
    let shown = ed.views.get(view)?.buffer;
    if shown == buffer || (keeps(ed, buffer) && Section::of(ed, shown) == Section::of(ed, buffer)) {
        return None;
    }
    kept(ed, view)
}

/// Returns the main window if `view` is reserved by [`KeepsWindow`].
pub fn kept(ed: &Editor, view: ViewId) -> Option<ViewId> {
    if !keeps(ed, ed.views.get(view)?.buffer) {
        return None;
    }
    side_of(ed, view)?;
    main_window(ed, view)
}

pub(crate) fn keeps(ed: &Editor, buffer: BufferId) -> bool {
    ed.buffers
        .get(buffer)
        .is_some_and(|b| b.ext.get::<KeepsWindow>().is_some())
}

pub(crate) fn find(ed: &Editor, frame: FrameId, index: usize, view: ViewId) -> Option<SideWindow> {
    windows(ed, frame, index).iter().find(|s| s.view == view).copied()
}

pub fn window_on(ed: &Editor, side: Side) -> Option<ViewId> {
    let frame = ed.focused_frame()?;
    let f = ed.frames.get(frame)?;
    if let Some(top) = side.slot_top() {
        return f.tab()?.slot(top).map(|slot| slot.view);
    }
    windows(ed, frame, f.current)
        .iter()
        .filter(|s| s.side == side)
        .min_by_key(|s| s.slot)
        .map(|s| s.view)
}

pub fn main_count(ed: &Editor, frame: FrameId, index: usize, tab: &Tab) -> usize {
    tab.root.count().saturating_sub(windows(ed, frame, index).len())
}

/// Drop outer side columns without redistributing their shares so the main windows keep their proportions.
pub(crate) fn main_tree(root: &WindowTree, sides: &[SideWindow]) -> WindowTree {
    let is_side = |view: ViewId| sides.iter().any(|s| s.view == view);
    let mut main = match root {
        WindowTree::Split {
            axis: Axis::Horizontal,
            children,
        } => {
            let mut kept: Vec<(WindowTree, f32)> = children
                .iter()
                .filter(|(child, _)| !child.all(&mut |v| is_side(v)))
                .cloned()
                .collect();
            match kept.len() {
                // Nothing but side windows: the removals below keep the last one.
                0 => root.clone(),
                1 => kept.swap_remove(0).0,
                _ => WindowTree::Split {
                    axis: Axis::Horizontal,
                    children: kept,
                },
            }
        }
        other => other.clone(),
    };
    for side in sides {
        main.remove(side.view);
    }
    main
}

fn column(sides: &[SideWindow], side: Side, folds: &FoldedHeaders) -> Option<(WindowTree, u16)> {
    let mut on: Vec<&SideWindow> = sides.iter().filter(|s| s.side == side).collect();
    on.sort_by_key(|s| s.slot);
    let cols = on.iter().map(|s| s.cols).max()?;
    let tree = match on.as_slice() {
        [one] => WindowTree::Leaf(one.view),
        many => WindowTree::Split {
            axis: Axis::Vertical,
            children: many
                .iter()
                .zip(folds.shares(many))
                .map(|(s, share)| (WindowTree::Leaf(s.view), share))
                .collect(),
        },
    };
    Some((tree, cols))
}

/// The column height is unknown. Give new windows the mean share to preserve the others' proportions.
fn shares(on: &[&SideWindow]) -> Vec<f32> {
    let given: Vec<f32> = on.iter().filter_map(|s| s.rows).map(f32::from).collect();
    if given.is_empty() {
        return vec![1.0; on.len()];
    }
    let mean = given.iter().sum::<f32>() / given.len() as f32;
    on.iter()
        .map(|s| s.rows.map_or(mean, f32::from).max(1.0))
        .collect()
}

pub(crate) fn compose(main: WindowTree, sides: &[SideWindow], frame_cols: u32) -> WindowTree {
    compose_fitted(main, sides, frame_cols, &FoldedHeaders::default())
}

fn compose_fitted(
    main: WindowTree,
    sides: &[SideWindow],
    frame_cols: u32,
    folds: &FoldedHeaders,
) -> WindowTree {
    let (left, right) = (
        column(sides, Side::Left, folds),
        column(sides, Side::Right, folds),
    );
    if left.is_none() && right.is_none() {
        return main;
    }
    let taken: u32 = left.iter().chain(&right).map(|(_, cols)| u32::from(*cols)).sum();
    let main_cols = frame_cols
        .saturating_sub(taken)
        .max(main.min_span(Axis::Horizontal));
    let mut children = Vec::with_capacity(4);
    children.extend(left.map(|(tree, cols)| (tree, f32::from(cols))));
    match main {
        WindowTree::Split {
            axis: Axis::Horizontal,
            children: inner,
        } => {
            // Flatten the main split to avoid nesting splits on the same axis.
            let shares: Vec<f32> = inner.iter().map(|(_, share)| *share).collect();
            let cols = whole_columns(&shares, main_cols);
            children.extend(
                inner
                    .into_iter()
                    .zip(cols)
                    .map(|((child, _), cols)| (child, cols as f32)),
            );
        }
        other => children.push((other, main_cols as f32)),
    }
    children.extend(right.map(|(tree, cols)| (tree, f32::from(cols))));
    WindowTree::Split {
        axis: Axis::Horizontal,
        children,
    }
}

/// Use whole columns so rounding in the layout never takes a column from a side window.
fn whole_columns(shares: &[f32], total: u32) -> Vec<u32> {
    let sum: f32 = shares.iter().map(|share| share.max(0.0)).sum();
    let exact: Vec<f32> = shares
        .iter()
        .map(|share| {
            let part = if sum > 0.0 {
                share.max(0.0) / sum
            } else {
                1.0 / shares.len() as f32
            };
            part * total as f32
        })
        .collect();
    let mut cols: Vec<u32> = exact.iter().map(|e| e.floor() as u32).collect();
    let mut order: Vec<usize> = (0..cols.len()).collect();
    order.sort_by(|a, b| exact[*b].fract().total_cmp(&exact[*a].fract()));
    let mut left = total.saturating_sub(cols.iter().sum());
    for i in order.into_iter().cycle() {
        if left == 0 {
            break;
        }
        cols[i] += 1;
        left -= 1;
    }
    cols
}

fn assumed_cols(ed: &Editor, frame: FrameId, index: usize) -> u32 {
    let fitted = ed
        .ext
        .get::<Layouts>()
        .and_then(|layouts| layouts.state(frame, index))
        .map_or(0, |state| state.sides.frame_cols);
    if fitted > 0 {
        return fitted;
    }
    ed.frames.get(frame).map_or(80, |f| {
        let grid = f.metrics.as_ref().map_or(Advance::whole(8), |m| m.grid());
        grid.cols_in(f.size_px.0).max(1)
    })
}

fn recompose(ed: &mut Editor, frame: FrameId, index: usize, cols: u32) {
    let sides = windows(ed, frame, index).to_vec();
    if let Some(t) = ed.frames.get_mut(frame).and_then(|f| f.tabs.get_mut(index)) {
        let main = main_tree(&t.root, &sides);
        t.root = compose(main, &sides, cols);
    }
}

/// Keep side columns in place when splitting, balancing or rotating the main windows.
pub(crate) fn with_main(ed: &mut Editor, frame: FrameId, index: usize, change: impl FnOnce(&mut WindowTree)) {
    let sides = windows(ed, frame, index).to_vec();
    let cols = assumed_cols(ed, frame, index);
    let Some(t) = ed.frames.get_mut(frame).and_then(|f| f.tabs.get_mut(index)) else {
        return;
    };
    if sides.is_empty() {
        change(&mut t.root);
        return;
    }
    let mut main = main_tree(&t.root, &sides);
    change(&mut main);
    t.root = compose(main, &sides, cols);
}

pub(crate) fn fitted<'t>(
    ed: &Editor,
    frame: FrameId,
    index: usize,
    tab: &'t Tab,
    area: CellRect,
    metrics: &MetricsTable,
) -> Cow<'t, WindowTree> {
    let sides = windows(ed, frame, index);
    if sides.is_empty() {
        Cow::Borrowed(&tab.root)
    } else {
        let headers = FoldedHeaders::of(ed, sides, metrics, area.rows);
        Cow::Owned(compose_fitted(
            main_tree(&tab.root, sides),
            sides,
            area.cols,
            &headers,
        ))
    }
}

/// Folded headers take their measured height. Expanded sections divide the remaining rows.
#[derive(Clone, Debug, Default, PartialEq)]
struct FoldedHeaders {
    rows: u32,
    heights: smallvec::SmallVec<[(ViewId, u32); 2]>,
}

impl FoldedHeaders {
    fn of(ed: &Editor, windows: &[SideWindow], metrics: &MetricsTable, rows: u32) -> Self {
        let heights = windows
            .iter()
            .filter(|w| w.collapsed())
            .map(|w| (w.view, header_rows(ed, w.view, metrics)))
            .collect();
        Self { rows, heights }
    }

    fn height(&self, view: ViewId) -> Option<u32> {
        self.heights.iter().find(|(v, _)| *v == view).map(|(_, h)| *h)
    }

    fn shares(&self, column: &[&SideWindow]) -> Vec<f32> {
        let fixed: u32 = column.iter().filter_map(|w| self.height(w.view)).sum();
        if fixed == 0 {
            return shares(column);
        }
        let room = self.rows.saturating_sub(fixed);
        let expanded: Vec<_> = column.iter().copied().filter(|w| !w.collapsed()).collect();
        let mut sizes = if expanded.is_empty() {
            Vec::new()
        } else {
            whole_columns(&shares(&expanded), room)
        }
        .into_iter();
        let mut parts: Vec<_> = column
            .iter()
            .map(|w| self.height(w.view).or_else(|| sizes.next()).unwrap_or(0) as f32)
            .collect();
        if expanded.is_empty()
            && let Some(last) = parts.last_mut()
        {
            // The last view paints only its header. The rest of this column stays empty.
            *last += room as f32;
        }
        parts
    }
}

impl SideWindow {
    pub fn collapsed(&self) -> bool {
        self.section.is_some_and(SectionState::folded)
    }
}

/// Run before frame layout. Only changes to window cells warrant `layout.changed`.
pub fn refit(ed: &mut Editor, frame: FrameId, metrics: &MetricsTable) {
    let Some(f) = ed.frames.get(frame) else {
        return;
    };
    let (index, Some(tab)) = (f.current, f.tab()) else {
        return;
    };
    let Some(state) = ed
        .ext
        .get::<Layouts>()
        .and_then(|layouts| layouts.state(frame, index))
        .map(|state| &state.sides)
        .filter(|state| !state.windows.is_empty())
    else {
        return;
    };
    let area = f.areas_of(Some(tab), metrics).windows;
    let headers = FoldedHeaders::of(ed, &state.windows, metrics, area.rows);
    let settled = state.fit.as_ref().is_some_and(|fit| {
        fit.area == area && fit.headers == headers && fit.root == tab.root && fit.windows == state.windows
    });
    if settled {
        return;
    }
    let windows = state.windows.clone();
    let target = compose_fitted(main_tree(&tab.root, &windows), &windows, area.cols, &headers);
    let changed = target.layout(area) != tab.root.layout(area);
    let fit = FitKey {
        area,
        headers,
        root: target.clone(),
        windows,
    };
    if let Some(state) = sides_mut(ed, frame, index) {
        state.frame_cols = area.cols;
        state.fit = Some(fit);
    }
    // Store the fitted tree even if the cells match so the next frame can skip the fit.
    if let Some(t) = ed.frames.get_mut(frame).and_then(|f| f.tab_mut()) {
        t.root = target;
    }
    if changed {
        ops::layout_changed(ed, frame);
    }
}

/// For side columns, row limits count columns and percentages refer to frame width.
pub fn cols_of(fit: Fit, frame_cols: u32) -> u16 {
    let cols = match fit {
        Fit::MaxRows(n) | Fit::ContentRows { max_rows: n } => u32::from(n),
        Fit::Max(p) | Fit::Content { max_percent: p } => frame_cols * u32::from(p.min(100)) / 100,
        Fit::Popup => u32::from(DEFAULT_COLS),
    };
    u16::try_from(cols).unwrap_or(u16::MAX)
}

/// Reserve room for a main window beside the column.
fn clamped(cols: u16, frame_cols: u32) -> u16 {
    let most = frame_cols.saturating_sub(MIN_COLS).max(MIN_COLS);
    u16::try_from(u32::from(cols).clamp(MIN_COLS, most)).unwrap_or(u16::MAX)
}

fn showing(ed: &Editor, open: &[SideWindow], buf: BufferId, side: Side) -> Option<SideWindow> {
    open.iter()
        .find(|s| s.side == side && ed.views.get(s.view).is_some_and(|v| v.buffer == buf))
        .copied()
}

pub(super) fn destination(
    ed: &Editor,
    open: &[SideWindow],
    buf: BufferId,
    side: Side,
    slot: i32,
) -> Option<SideWindow> {
    if let Some(kind) = Section::of(ed, buf) {
        return open
            .iter()
            .find(|w| w.section.is_some_and(|s| s.kind == kind))
            .copied();
    }
    if let Some(window) = showing(ed, open, buf, side) {
        return Some(window);
    }
    // A slot number alone cannot displace a section or a buffer that keeps its window.
    open.iter()
        .find(|s| {
            s.side == side
                && s.slot == slot
                && s.section.is_none()
                && !ed.views.get(s.view).is_some_and(|v| keeps(ed, v.buffer))
        })
        .copied()
}

/// A joining section inherits its column width. Otherwise a saved width takes precedence over `size`.
pub(crate) fn show(
    cx: &mut Cx<'_>,
    (frame, index): (FrameId, usize),
    buf: BufferId,
    side: Side,
    slot: i32,
    size: Option<Fit>,
    params: DisplayParams,
) -> Option<ViewId> {
    if let Some(top) = side.slot_top() {
        let params = DisplayParams {
            height: size.unwrap_or(params.height),
            ..params
        };
        return display_rule::show_slot_at(cx, (frame, index), buf, params, top);
    }
    let metrics = metrics_of(cx, frame);
    let ed = cx.editor();
    let buffer = ed.buffers.get(buf)?;
    let frame_cols = ed.frames.get(frame)?.cells(&metrics).0;
    let section = Section::of(ed, buf);
    let wanted = size.map(|fit| clamped(cols_of(fit, frame_cols), frame_cols));
    let open = windows(ed, frame, index);
    match destination(ed, open, buf, side, slot) {
        Some(found) => {
            // An explicit side request can override weak dedication.
            ops::show(ed, found.view, buf).ok()?;
            if let Some(cols) = wanted.filter(|cols| *cols != found.cols && section.is_none()) {
                tab::before_change_at(ed, frame, index);
                resize_side(ed, frame, index, side, cols, frame_cols);
            }
            Some(found.view)
        }
        None => {
            // A restored column can be on a different edge from the current default.
            let column = section.and_then(|_| open.iter().find(|w| w.section.is_some()));
            let side = column.map_or(side, |w| w.side);
            let slot = section.map_or(slot, |s| s.slot(open, side));
            let width = column.map(|w| w.cols);
            let at = open.len();
            let name = buffer.name().to_string();
            let prefs = &sides_mut(ed, frame, index)?.preferences;
            let saved = prefs.closed.iter().find(|(s, _)| Some(s.kind) == section);
            let window = SideSpec {
                name,
                buffer: Some(buf),
                side,
                slot,
                cols: width
                    .or_else(|| prefs.width(side))
                    .or(wanted)
                    .unwrap_or_else(|| clamped(DEFAULT_COLS, frame_cols)),
                rows: saved.and_then(|(_, rows)| *rows),
                section: section.map(|kind| SectionState {
                    kind,
                    collapsed: saved.is_some_and(|(s, _)| s.collapsed),
                }),
                no_other_window: false,
                dedicated: Dedication::Weak,
            };
            tab::before_change_at(ed, frame, index);
            if let Some(kind) = section
                && let Some(state) = sides_mut(ed, frame, index)
            {
                kind.opened(&mut state.windows, side);
            }
            Some(open_window(ed, frame, index, buf, window, at, frame_cols))
        }
    }
}

fn open_window(
    ed: &mut Editor,
    frame: FrameId,
    index: usize,
    buf: BufferId,
    w: SideSpec,
    at: usize,
    frame_cols: u32,
) -> ViewId {
    let view = ops::open_view(ed, buf, ViewRole::Window);
    if let Some(v) = ed.views.get_mut(view) {
        v.dedicated = w.dedicated;
        v.no_other_window = w.no_other_window;
        v.made_for = Some(buf);
    }
    if let Some(state) = sides_mut(ed, frame, index) {
        state
            .preferences
            .closed
            .retain(|(s, _)| Some(s.kind) != w.section.map(|s| s.kind));
        state.windows.insert(
            at,
            SideWindow {
                view,
                side: w.side,
                slot: w.slot,
                cols: w.cols,
                rows: w.rows,
                section: w.section,
            },
        );
    }
    recompose(ed, frame, index, frame_cols);
    ops::layout_changed(ed, frame);
    view
}

pub(crate) fn close(ed: &mut Editor, frame: FrameId, index: usize, view: ViewId) {
    tab::before_change_at(ed, frame, index);
    let cols = assumed_cols(ed, frame, index);
    let before = windows(ed, frame, index).to_vec();
    let after: Vec<SideWindow> = before.iter().filter(|s| s.view != view).copied().collect();
    if let Some(state) = sides_mut(ed, frame, index) {
        if let Some(w) = before.iter().find(|w| w.view == view)
            && let Some(section) = w.section
        {
            state.preferences.closed.retain(|(s, _)| s.kind != section.kind);
            state.preferences.closed.push((section, w.rows));
        }
        state.windows.clone_from(&after);
    }
    let Some(t) = ed.frames.get_mut(frame).and_then(|f| f.tabs.get_mut(index)) else {
        return;
    };
    // Remove all side windows first so the main windows keep their proportions.
    t.root = compose(main_tree(&t.root, &before), &after, cols);
    let was_selected = t.selected == view;
    ops::close_view(ed, view);
    if was_selected {
        ops::reselect_in(ed, frame, index);
    }
    ops::layout_changed(ed, frame);
}

/// Quitting the last side window lets `window.side_toggle` reopen it.
pub(crate) fn quit(ed: &mut Editor, frame: FrameId, index: usize, view: ViewId) {
    let open = windows(ed, frame, index);
    let last = open.len() == 1;
    let spec = open.iter().find(|s| s.view == view).and_then(|s| spec_of(ed, s));
    close(ed, frame, index, view);
    if let (true, Some(spec)) = (last, spec)
        && let Some(state) = sides_mut(ed, frame, index)
    {
        state.preferences.stowed = vec![spec];
    }
}

fn spec_of(ed: &Editor, s: &SideWindow) -> Option<SideSpec> {
    let v = ed.views.get(s.view)?;
    Some(SideSpec {
        buffer: Some(v.buffer),
        name: ed.buffers.get(v.buffer)?.name().to_string(),
        side: s.side,
        slot: s.slot,
        cols: s.cols,
        rows: s.rows,
        section: s.section,
        no_other_window: v.no_other_window,
        dedicated: v.dedicated,
    })
}

pub(crate) fn forget_dead(ed: &mut Editor, frame: FrameId, index: usize) {
    let alive: Vec<ViewId> = windows(ed, frame, index)
        .iter()
        .map(|s| s.view)
        .filter(|v| ed.views.contains_key(*v))
        .collect();
    if let Some(state) = sides_mut(ed, frame, index) {
        state.windows.retain(|s| alive.contains(&s.view));
    }
}

fn resize_side(ed: &mut Editor, frame: FrameId, index: usize, side: Side, cols: u16, frame_cols: u32) {
    if let Some(state) = sides_mut(ed, frame, index) {
        for window in state.windows.iter_mut().filter(|s| s.side == side) {
            window.cols = cols;
        }
    }
    recompose(ed, frame, index, frame_cols);
    ops::layout_changed(ed, frame);
}

fn set_cols(ed: &mut Editor, view: ViewId, cols: u16) {
    let Some(loc) = ops::locate(ed, view) else {
        return;
    };
    let Some(found) = find(ed, loc.frame, loc.tab, view) else {
        return;
    };
    let frame_cols = assumed_cols(ed, loc.frame, loc.tab);
    let cols = clamped(cols, frame_cols);
    if cols != found.cols {
        tab::before_change_at(ed, loc.frame, loc.tab);
        if let Some(state) = sides_mut(ed, loc.frame, loc.tab) {
            state.preferences.remember_width(found.side, cols);
        }
        resize_side(ed, loc.frame, loc.tab, found.side, cols, frame_cols);
    }
}

/// Preserve the row proportions set by dragging a divider within a column.
pub(crate) fn note_rows(
    ed: &mut Editor,
    frame: FrameId,
    index: usize,
    view: ViewId,
    root: &WindowTree,
    area: CellRect,
) {
    let Some(found) = find(ed, frame, index, view) else {
        return;
    };
    let cells = root.layout(area);
    if let Some(state) = sides_mut(ed, frame, index) {
        for w in state
            .windows
            .iter_mut()
            .filter(|w| w.side == found.side && !w.collapsed())
        {
            if let Some((_, c)) = cells.iter().find(|(v, _)| *v == w.view) {
                w.rows = Some(u16::try_from(c.rows).unwrap_or(u16::MAX));
            }
        }
    }
}

pub(crate) fn note_widths(ed: &mut Editor, frame: FrameId, index: usize, root: &WindowTree, area: CellRect) {
    if windows(ed, frame, index).is_empty() {
        return;
    }
    let original = ed.frames[frame].tabs[index].root.layout(area);
    let cells = root.layout(area);
    if let Some(state) = sides_mut(ed, frame, index) {
        for window in &mut state.windows {
            if let Some((_, c)) = cells.iter().find(|(v, _)| *v == window.view)
                && original
                    .iter()
                    .any(|(v, old)| *v == window.view && old.cols != c.cols)
            {
                window.cols = u16::try_from(c.cols).unwrap_or(u16::MAX);
                state.preferences.remember_width(window.side, window.cols);
            }
        }
    }
}

/// Skip buffers killed while their windows were hidden.
pub fn toggle(ed: &mut Editor) -> Option<Toggled> {
    let frame = ed.focused_frame()?;
    let index = ed.frames.get(frame)?.current;
    let open = windows(ed, frame, index).to_vec();
    if !open.is_empty() {
        let stowed: Vec<SideSpec> = open.iter().filter_map(|s| spec_of(ed, s)).collect();
        for s in &open {
            close(ed, frame, index, s.view);
        }
        sides_mut(ed, frame, index)?.preferences.stowed = stowed;
        return Some(Toggled::Hidden(open.len()));
    }
    if sides_mut(ed, frame, index)?.preferences.stowed.is_empty() {
        return None;
    }
    let frame_cols = assumed_cols(ed, frame, index);
    tab::before_change(ed, frame);
    let stowed = std::mem::take(&mut sides_mut(ed, frame, index)?.preferences.stowed);
    let mut shown = 0;
    for window in stowed {
        if let Some(buf) = window.resolve(ed) {
            open_window(ed, frame, index, buf, window, shown, frame_cols);
            shown += 1;
        }
    }
    Some(Toggled::Shown(shown))
}

pub(crate) fn drag_divider(ed: &mut Editor, frame: FrameId, metrics: &MetricsTable, view: ViewId, x: f32) {
    let Some(index) = ed.frames.get(frame).map(|f| f.current) else {
        return;
    };
    let Some(found) = find(ed, frame, index, view) else {
        return;
    };
    let cells = ops::window_cells(ed, frame, index, metrics);
    let Some((_, c)) = cells.iter().find(|(v, _)| *v == view) else {
        return;
    };
    let edge = metrics.grid().nearest_edge(x.max(0.0) as u32);
    let cols = match found.side {
        Side::Left => edge.saturating_sub(c.col),
        Side::Right | Side::Bottom | Side::Top => (c.col + c.cols).saturating_sub(edge),
    };
    set_cols(ed, view, u16::try_from(cols).unwrap_or(u16::MAX));
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SidePlace {
    pub side: Side,
    pub slot: i32,
    pub cols: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<SectionState>,
}

impl From<&SideWindow> for SidePlace {
    fn from(s: &SideWindow) -> Self {
        Self {
            side: s.side,
            slot: s.slot,
            cols: s.cols,
            rows: s.rows,
            section: s.section,
        }
    }
}

/// Reopens a vacant position. A named section can move within the tab while popped out,
/// and an ordinary panel can share its slot number.
pub(crate) fn reopen(
    ed: &mut Editor,
    frame: FrameId,
    index: usize,
    buffer: BufferId,
    place: &SidePlace,
    slot_index: usize,
    skip: bool,
) -> Option<ViewId> {
    let open = windows(ed, frame, index);
    let occupied = |section: Option<Section>| {
        open.iter().any(|w| match w.section {
            Some(current) => section == Some(current.kind),
            None => section.is_none() && w.side == place.side && w.slot == place.slot,
        })
    };
    let saved = place.section.map(|s| s.kind);
    if occupied(saved) || showing(ed, open, buffer, place.side).is_some() {
        return None;
    }
    // A replacement buffer needs a place of its own and cannot inherit another section's fold.
    let returning = Section::of(ed, buffer);
    let (slot, section, at) = if returning == saved {
        let at = open
            .iter()
            .enumerate()
            .filter(|(_, w)| w.side == place.side && w.slot == place.slot)
            .nth(slot_index)
            .map_or(open.len(), |(i, _)| i);
        (place.slot, place.section, at)
    } else {
        if occupied(returning) {
            return None;
        }
        let slot = returning.map_or(place.slot, |kind| kind.slot(open, place.side));
        let section = returning.map(|kind| SectionState {
            kind,
            collapsed: false,
        });
        (slot, section, open.len())
    };
    let window = SideSpec {
        name: ed
            .buffers
            .get(buffer)
            .map(|b| b.name().to_string())
            .unwrap_or_default(),
        buffer: Some(buffer),
        side: place.side,
        slot,
        cols: place.cols,
        rows: place.rows,
        section,
        dedicated: Dedication::Weak,
        no_other_window: skip,
    };
    let _ = tab::select_tab(ed, frame, index);
    let cols = assumed_cols(ed, frame, index);
    Some(open_window(ed, frame, index, buffer, window, at, cols))
}

/// Restored views already have their buffers. The caller closes any views it did not reuse.
pub(crate) fn restore(
    ed: &mut Editor,
    frame: FrameId,
    index: usize,
    main: WindowTree,
    restored: &[(ViewId, SidePlace)],
    preferences: &SidePreferences,
) -> WindowTree {
    let frame_cols = assumed_cols(ed, frame, index);
    let sides: Vec<SideWindow> = restored
        .iter()
        .map(|(view, info)| SideWindow {
            view: *view,
            side: info.side,
            slot: info.slot,
            cols: info.cols,
            rows: info.rows,
            section: info.section,
        })
        .collect();
    for (view, _) in restored {
        if let Some(v) = ed.views.get_mut(*view)
            && v.dedicated == Dedication::None
        {
            v.dedicated = Dedication::Weak;
        }
    }
    if let Some(state) = sides_mut(ed, frame, index) {
        state.windows.clone_from(&sides);
        state.preferences.clone_from(preferences);
    }
    compose(main, &sides, frame_cols)
}

#[cfg(test)]
mod tests {
    use slotmap::SlotMap;

    use super::*;

    fn views(n: usize) -> Vec<ViewId> {
        let mut map: SlotMap<ViewId, ()> = SlotMap::with_key();
        (0..n).map(|_| map.insert(())).collect()
    }

    fn area(cols: u32) -> CellRect {
        CellRect {
            col: 0,
            row: 0,
            cols,
            rows: 20,
        }
    }

    fn width_of(tree: &WindowTree, view: ViewId, cols: u32) -> u32 {
        tree.layout(area(cols))
            .into_iter()
            .find(|(v, _)| *v == view)
            .map_or(0, |(_, c)| c.cols)
    }

    #[test]
    fn composing_the_main_tree_again_keeps_every_window_where_it_is() {
        let v = views(5);
        let side = |view, side, cols| SideWindow {
            view,
            side,
            slot: 0,
            cols,
            rows: None,
            section: None,
        };
        let main = WindowTree::Split {
            axis: Axis::Horizontal,
            children: vec![(WindowTree::Leaf(v[1]), 0.5), (WindowTree::Leaf(v[2]), 0.5)],
        };
        let left = [side(v[0], Side::Left, 30)];
        let right = [side(v[3], Side::Right, 21)];
        let both = [side(v[0], Side::Left, 30), side(v[3], Side::Right, 20)];
        let column = [
            side(v[0], Side::Left, 24),
            SideWindow {
                slot: 1,
                ..side(v[4], Side::Left, 24)
            },
        ];
        for sides in [&left[..], &right[..], &both[..], &column[..]] {
            let first = compose(main.clone(), sides, 80);
            let mut root = first.clone();
            for _ in 0..4 {
                root = compose(main_tree(&root, sides), sides, 80);
            }
            assert_eq!(
                root.layout(area(80)),
                first.layout(area(80)),
                "no drift beside {sides:?}"
            );
            let (a, b) = (width_of(&root, v[1], 80), width_of(&root, v[2], 80));
            assert!(a.abs_diff(b) <= 1, "equal halves beside {sides:?}: {a} and {b}");
        }
        let root = compose(main, &right, 80);
        assert_eq!(
            width_of(&root, v[3], 80),
            21,
            "the right column keeps every column it asked for"
        );
        assert_eq!(width_of(&root, v[1], 80) + width_of(&root, v[2], 80), 59);
    }
}
