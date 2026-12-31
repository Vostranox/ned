// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Mouse input for windows. Hits refer to the displayed frame, so map them through later
//! edits before dispatch. Wheel events scroll without selecting a window. Floats never take focus.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, FrameId, Pos, Version, ViewId};
use ned_display::hit::DIVIDER_GRAB_PX;
use ned_display::{Advance, FrameSnap, HoverSpan, InputOrigin, KeySeq, MetricsTable};
pub use ned_display::{Hit, HitArea, HitTarget, InputEvent, Mods, MouseButton, PointerKind};
use ned_layout::{RowSpot, Spot, Top};
use ned_text::{Assoc, DecorFilter, DecorKind, DecorLayer, RegionState, Selection};

use super::config::clamp;
use super::frame::{FrameAreas, metrics_of};
use super::ops::{self, Place};
use super::side;
use super::tab;
use super::view::with_layout;
use super::window::{Axis, Boundary, MIN_ROWS, WindowTree};
use crate::command::StaticPlace;
use crate::command::args::{ArgValue, Args};
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::dispatch::{PointerSink, ResolvedCall, dispatch};
use crate::command::invocation::{Invocation, InvokeOrigin};
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::option::{OptType, opt};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::task::TaskScope;
use crate::session::recipe::value_from_json;
use crate::value::Value;

crate::declare_options! {
    /// The rows one notch of a mouse wheel scrolls; terminals scroll their scrollback as far.
    pub WHEEL_SCROLL_LINES: u32 = "mouse.wheel_scroll_lines", default 3, scopes GLOBAL, flags PERSIST,
        type OptType::Int { min: 1, max: 100 }, example 5;
    /// Whether quick wheel notches scroll further: a notch less than 50 ms after one in the same direction
    /// scrolls twice the rows, a third and later ones three times.
    pub WHEEL_PROGRESSIVE_SPEED: bool = "mouse.wheel_progressive_speed", default false, scopes GLOBAL;
    /// How far touchpad scrolling moves the text, as a factor (1.0: a pixel of the fingers' travel moves
    /// the text 4 px, `ned_display::TOUCHPAD_TRAVEL`; 0.25 moves it as far as the fingers).
    pub TOUCHPAD_SCROLL_FACTOR: f64 = "mouse.touchpad_scroll_factor", default 1.0, scopes GLOBAL,
        flags PERSIST, type OptType::Number { min: 0.1, max: 20.0 }, example 1.5;
}

const QUICK_NOTCHES: Duration = Duration::from_millis(50);

const MOST_SPEEDUP: u32 = 3;

pub const BUTTON_PRESS: &str = "button.press";

/// The situation of a command that acts on the button at the cursor.
pub(crate) const BUTTON: &str = "button";

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    crate::keymap::places::define_situation(reg, BUTTON);
    reg.command(CommandDef::at(
        StaticPlace::States(&[BUTTON]),
        BUTTON_PRESS,
        "In a buffer with buttons (a help page's links, a Markdown preview's): runs the button at \
             point, as a click on it does; `\\<page>\\[button.press]` there. A button is a span of text that runs a command, \
             drawn as a link: `mouse-1` released over the span it was pressed on runs it too, point left \
             where it was.",
        Handler::Sync(press_button),
    ))?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Drag {
    view: ViewId,
    anchor: Spot,
    /// Map the anchor from this buffer version after edits.
    of: (BufferId, Version),
    row: Option<RowFrom>,
}

/// `line` belongs to the source buffer. `host` is the start of the line holding the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowFrom {
    source: BufferId,
    line: u32,
    host: Pos,
}

impl Drag {
    fn at(ed: &Editor, view: ViewId, p: Pos) -> Drag {
        Drag {
            view,
            anchor: Spot::Pos(p),
            of: shown_version(ed, view),
            row: None,
        }
    }

    fn on_row(ed: &mut Editor, view: ViewId, spot: RowSpot) -> Drag {
        let of = shown_version(ed, view);
        let row = super::rows::row_at(ed, view, spot).and_then(|row| {
            let host = ed.buffers.get(of.0)?.text().line_range(spot.line).start;
            Some(RowFrom {
                source: row.rows.source,
                line: row.lines().start,
                host,
            })
        });
        Drag {
            view,
            anchor: Spot::Row(spot),
            of,
            row,
        }
    }

    /// Find a comparison row by its source line after a redraw. Only search the mapped host
    /// line, so moving the row to another block ends the drag.
    fn moved(&self, ed: &mut Editor, now: Version) -> Option<Drag> {
        let b = self.of.0;
        let (anchor, row) = match (self.anchor, self.row) {
            (Spot::Pos(_), _) if now == self.of.1 => return Some(*self),
            (Spot::Pos(p), _) => {
                let p = ed.buffers.get(b)?.changes().map_char(self.of.1, p).flatten()?;
                (Spot::Pos(p), None)
            }
            (Spot::Row(spot), Some(from)) => {
                let buffer = ed.buffers.get(b)?;
                let host = if now == self.of.1 {
                    from.host
                } else {
                    buffer.changes().map(self.of.1, from.host, Assoc::After)?
                };
                let line = buffer.text().line_of(host);
                let host = buffer.text().line_range(line).start;
                let row = super::rows::row_showing(ed, self.view, line, (from.source, from.line), spot.row)?;
                (
                    Spot::Row(RowSpot { line, row, ..spot }),
                    Some(RowFrom { host, ..from }),
                )
            }
            (Spot::Row(_), None) => return None,
        };
        Some(Drag {
            anchor,
            of: (b, now),
            row,
            ..*self
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct Notch {
    at: Instant,
    down: bool,
    run: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DividerDrag {
    frame: FrameId,
    view: ViewId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    Windows(Boundary),
    /// The divider under the top side slot (`true`) or above the bottom one (`false`).
    Slot(bool),
}

/// Record the layout only before the first move of a divider drag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SplitDrag {
    frame: FrameId,
    edge: Edge,
    moved: bool,
}

enum Change {
    Windows(WindowTree),
    Slot(bool, u16),
}

#[derive(Debug, Default)]
struct PointerState {
    hovered: Option<BufferId>,
    drag: Option<Drag>,
    divider: Option<DividerDrag>,
    split: Option<SplitDrag>,
    notch: Option<Notch>,
    /// Run the command only on release over the same button in the same view.
    button: Option<(ViewId, Button)>,
    over_button: Option<HoverSpan>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
    pub range: Range<Pos>,
    pub command: Arc<str>,
    /// The command's arguments as JSON text. Arrays supply arguments in order, objects in sorted
    /// key order. A string, number or boolean supplies one. `None`, `null` and invalid JSON supply none.
    pub args: Option<Arc<str>>,
}

/// Stored in the decoration data of [`DecorKind::VirtualLines`] for cell-level hit testing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowButtons(pub Vec<RowButton>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowButton {
    /// Zero-based row within this decoration.
    pub row: u16,
    /// The cells it covers, from the text area's left edge (the row's indent included).
    pub cols: Range<u16>,
    pub command: Arc<str>,
    /// The command's arguments as JSON text, as a [`Button`]'s.
    pub args: Option<Arc<str>>,
}

/// Follow the character the user saw. If it disappeared, drop the hit but keep the event
/// so a release still ends the drag.
pub(crate) fn resolve_stale_hit(core: &AsyncCx, event: &mut InputEvent, kept: &mut Option<HitFrame>) {
    if let InputEvent::Wheel {
        view: aimed,
        buffer: Some(buffer),
        ..
    } = event
        && let Some(view) = *aimed
    {
        // A wheel turned over a buffer the window no longer shows scrolls nothing.
        let shows = core.read(|r| r.editor().views.get(view).is_some_and(|v| v.buffer == *buffer));
        if !shows.unwrap_or(false) {
            *aimed = None;
        }
        return;
    }
    let InputEvent::Pointer { frame, hit, pos, .. } = event else {
        return;
    };
    if let Some(Hit {
        area: HitArea::Float,
        view: Some(view),
        buffer: Some(buffer),
        version,
        ..
    }) = *hit
    {
        // A new list can give the same byte offset to a different action.
        let current = core.read(|r| {
            let ed = r.editor();
            ed.views.get(view).is_some_and(|v| v.buffer == buffer)
                && ed
                    .buffers
                    .get(buffer)
                    .is_some_and(|b| b.version() == version && b.open_tx().is_none_or(|tx| tx.is_empty()))
        });
        if !current.unwrap_or(false) {
            *hit = None;
        }
        return;
    }
    let Some(Hit {
        view: Some(view),
        area: HitArea::Body | HitArea::Terminal,
        target,
        buffer,
        version,
        ..
    }) = hit
    else {
        return;
    };
    let view = *view;
    let Ok(Some(since)) = core.read(|r| {
        let ed = r.editor();
        let v = ed.views.get(view)?;
        if buffer.is_some_and(|b| b != v.buffer) {
            return Some(Since::Gone);
        }
        let (HitTarget::Pos(p) | HitTarget::Virtual { anchor: p, .. }) = *target else {
            return None;
        };
        v.visible?;
        let shown = ed.buffers.get(v.buffer)?;
        let now = shown.version();
        (now != *version).then(|| match shown.changes().map_char(*version, p) {
            Some(Some(at)) => Since::Moved(now, at),
            Some(None) => Since::Gone,
            None => Since::Expired,
        })
    }) else {
        return;
    };
    match since {
        Since::Moved(now, at) => {
            if let HitTarget::Pos(p) | HitTarget::Virtual { anchor: p, .. } = target {
                *p = at;
            }
            *version = now;
        }
        Since::Gone => *hit = None,
        // A layout change may have put another window under the same pixel.
        Since::Expired => core.update_unborrowed(|cx| {
            *hit = retested(cx, *frame, view, kept).and_then(|current| {
                ned_display::hit_test(&current, pos.0, pos.1)
                    .filter(|h| h.view == Some(view) && h.area == HitArea::Body)
            });
        }),
    }
}

enum Since {
    Gone,
    Moved(Version, Pos),
    /// Its version is older than the change log keeps.
    Expired,
}

/// Reuse one fresh frame for queued drag events older than the change log. The dispatcher
/// drops it when other input or work runs.
#[derive(Debug)]
pub(crate) struct HitFrame {
    key: HitFrameKey,
    frame: Arc<FrameSnap>,
}

type HitFrameKey = (FrameId, (u32, u32), usize, ViewId, BufferId, Version, Top, u32);

fn retested(
    cx: &mut Cx<'_>,
    frame: FrameId,
    view: ViewId,
    kept: &mut Option<HitFrame>,
) -> Option<Arc<FrameSnap>> {
    let ed = cx.editor();
    let key = ed.frames.get(frame).zip(ed.views.get(view)).and_then(|(f, v)| {
        let version = ed.buffers.get(v.buffer)?.version();
        Some((
            frame,
            f.size_px,
            f.current,
            view,
            v.buffer,
            version,
            v.layout.top(),
            v.layout.hscroll(),
        ))
    })?;
    if let Some(kept) = kept.as_ref().filter(|k| k.key == key) {
        return Some(Arc::clone(&kept.frame));
    }
    let mut current = crate::redisplay::shot::snapshot_now(cx)?
        .frames
        .into_iter()
        .find(|f| f.id == frame)?;
    // Cached hits must not keep terminals alive.
    current
        .views
        .retain(|v| !matches!(v.content, ned_display::ViewContent::Terminal(_)));
    for float in &mut current.floats {
        if float.terminal.is_some() {
            Arc::make_mut(float).terminal = None;
        }
    }
    let current = Arc::new(current);
    *kept = Some(HitFrame {
        key,
        frame: Arc::clone(&current),
    });
    Some(current)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Pointer;

impl PointerSink for Pointer {
    fn pointer(&self, cx: &mut Cx<'_>, ev: &InputEvent) -> Option<ResolvedCall> {
        match ev {
            InputEvent::Pointer {
                kind:
                    PointerKind::Press {
                        button: button @ (MouseButton::Left | MouseButton::Middle | MouseButton::Right),
                        clicks,
                    },
                hit,
                frame,
                pos,
                mods,
                ..
            } => {
                let on_divider = *button == MouseButton::Left
                    && hit
                        .as_ref()
                        .is_some_and(|hit| grab_divider(cx, *frame, hit.area, *pos));
                if let (false, Some(hit)) = (on_divider, hit)
                    && !(*button == MouseButton::Left && press_on_button(cx, *frame, hit, *clicks))
                {
                    return press(cx, *frame, hit, *pos, *button, *clicks, *mods);
                }
            }
            InputEvent::Pointer {
                kind: PointerKind::Move,
                hit,
                pos,
                ..
            } => moved(cx, hit.as_ref(), *pos),
            InputEvent::Pointer {
                kind: PointerKind::Release {
                    button: MouseButton::Left,
                },
                hit,
                frame,
                pos,
                ..
            } => {
                cancel_drag(cx.editor());
                let state = cx.editor().ext.get_or_default::<PointerState>();
                if let Some(pressed) = state.button.take() {
                    return released_on_button(cx, *frame, hit.as_ref(), pressed);
                }
                return crate::list::mouse::release(cx, Some(*pos));
            }
            InputEvent::Pointer {
                kind: PointerKind::Leave,
                ..
            } => {
                let ed = cx.editor();
                cancel_drag(ed);
                let state = ed.ext.get_or_default::<PointerState>();
                state.button = None;
                state.over_button = None;
                crate::list::mouse::hover(ed, None);
                crate::help_look::hover(ed, None);
                let _ = crate::list::mouse::release(cx, None);
                hover_buffer(cx, None);
            }
            InputEvent::Wheel {
                view: Some(view),
                rows,
                cols,
                discrete,
                mods,
                ..
            } => {
                let ed = cx.editor();
                let shows_picture = ed
                    .views
                    .get(*view)
                    .is_some_and(|v| crate::image::display(ed, v.buffer).is_some());
                if shows_picture {
                    let (cols, rows) = if mods.contains(Mods::SHIFT) && *cols == 0.0 {
                        (*rows, 0.0)
                    } else {
                        (*cols, *rows)
                    };
                    let scaled = |cx: &mut Cx<'_>, n: f32| {
                        if n == 0.0 {
                            0.0
                        } else {
                            wheel_rows(cx, *view, n, *discrete)
                        }
                    };
                    let cells = (scaled(cx, cols), scaled(cx, rows));
                    crate::image::wheel(cx, *view, cells);
                } else {
                    let rows = wheel_rows(cx, *view, *rows, *discrete);
                    wheel(cx.editor(), *view, rows);
                }
            }
            _ => {}
        }
        None
    }
}

/// Divider ends in the padding belong to the nearest cell along the boundary.
fn grab_divider(cx: &mut Cx<'_>, frame: FrameId, hit: HitArea, (x, y): (f32, f32)) -> bool {
    let axis = match hit {
        HitArea::ColDivider => Axis::Horizontal,
        HitArea::RowDivider => Axis::Vertical,
        _ => return false,
    };
    let metrics = metrics_of(cx, frame);
    let ed = cx.editor();
    let Some((index, areas, tree)) = tab_tree(ed, frame, &metrics) else {
        return false;
    };
    let windows = areas.windows;
    let (grid, across, along) = match axis {
        Axis::Horizontal => {
            let ch = u32::from(metrics.cell_h.max(1));
            let row = (y.max(0.0) as u32 / ch).clamp(windows.row, windows.row + windows.rows - 1);
            (metrics.grid(), x, row)
        }
        Axis::Vertical => {
            let col = metrics.grid().col_at(x.max(0.0) as u32).min(windows.cols - 1);
            (Advance::whole(metrics.cell_h), y, col)
        }
    };
    let Some(line) = divider_line(across, grid) else {
        return false;
    };
    let edge = if axis == Axis::Vertical && areas.top.is_some() && line == windows.row {
        Edge::Slot(true)
    } else if axis == Axis::Vertical && areas.side.is_some_and(|(_, slot)| line == slot.row) {
        Edge::Slot(false)
    } else if let Some(boundary) = tree.boundary_at(windows, axis, line, along) {
        if axis == Axis::Horizontal
            && let Some(panel) = side::windows(ed, frame, index)
                .iter()
                .find(|s| s.view == boundary.before || s.view == boundary.after)
        {
            let drag = DividerDrag {
                frame,
                view: panel.view,
            };
            let state = ed.ext.get_or_default::<PointerState>();
            state.divider = Some(drag);
            state.drag = None;
            return true;
        }
        Edge::Windows(boundary)
    } else {
        return false;
    };
    let state = ed.ext.get_or_default::<PointerState>();
    state.split = Some(SplitDrag {
        frame,
        edge,
        moved: false,
    });
    state.drag = None;
    true
}

/// A divider occupies the last pixel of the preceding cell.
fn divider_line(p: f32, grid: Advance) -> Option<u32> {
    let p = p.floor() as i32;
    let line = grid.nearest_edge(u32::try_from(p + 1).ok()?);
    let divider = i32::try_from(grid.col_x(line)).ok()? - 1;
    ((p - divider).abs() <= DIVIDER_GRAB_PX).then_some(line)
}

fn line_near(p: f32, grid: Advance) -> u32 {
    grid.nearest_edge((p.max(0.0) + 1.0) as u32)
}

fn tab_tree<'e>(
    ed: &'e Editor,
    frame: FrameId,
    metrics: &MetricsTable,
) -> Option<(usize, FrameAreas, Cow<'e, WindowTree>)> {
    let f = ed.frames.get(frame)?;
    let tab = f.tab()?;
    let areas = f.areas_of(Some(tab), metrics);
    let tree = side::fitted(ed, frame, f.current, tab, areas.windows, metrics);
    Some((f.current, areas, tree))
}

fn slot_rows(areas: &FrameAreas, top: bool, to: u32, least: u32) -> Option<u16> {
    let (_, cells) = if top { areas.top } else { areas.side }?;
    let wanted = if top {
        to.saturating_sub(cells.row)
    } else {
        (cells.row + cells.rows).saturating_sub(to)
    };
    let most = cells.rows + areas.windows.rows.saturating_sub(least);
    let rows = wanted.clamp(MIN_ROWS, most.max(MIN_ROWS));
    (rows != cells.rows).then(|| u16::try_from(rows).unwrap_or(u16::MAX))
}

fn drag_edge(cx: &mut Cx<'_>, split: SplitDrag, pos: (f32, f32)) {
    let metrics = metrics_of(cx, split.frame);
    let ed = cx.editor();
    let Some((index, areas, tree)) = tab_tree(ed, split.frame, &metrics) else {
        return;
    };
    let change = match split.edge {
        Edge::Windows(boundary) => {
            if boundary.axis == Axis::Vertical
                && [boundary.before, boundary.after]
                    .iter()
                    .any(|v| side::find(ed, split.frame, index, *v).is_some_and(|w| w.collapsed()))
            {
                return;
            }
            let mut root = tree.into_owned();
            let to = match boundary.axis {
                Axis::Horizontal => line_near(pos.0, metrics.grid()),
                Axis::Vertical => line_near(pos.1, Advance::whole(metrics.cell_h)),
            };
            root.move_boundary(boundary, to, areas.windows)
                .then_some(Change::Windows(root))
        }
        Edge::Slot(top) => {
            let to = line_near(pos.1, Advance::whole(metrics.cell_h));
            slot_rows(&areas, top, to, tree.min_body_rows()).map(|rows| Change::Slot(top, rows))
        }
    };
    let Some(change) = change else {
        return;
    };
    if !split.moved {
        tab::before_change(ed, split.frame);
        if let Some(drag) = &mut ed.ext.get_or_default::<PointerState>().split {
            drag.moved = true;
        }
    }
    match change {
        Change::Windows(root) => {
            if let Edge::Windows(b) = split.edge {
                match b.axis {
                    Axis::Horizontal => side::note_widths(ed, split.frame, index, &root, areas.windows),
                    Axis::Vertical => side::note_rows(ed, split.frame, index, b.before, &root, areas.windows),
                }
            }
            if let Some(tab) = ed.frames.get_mut(split.frame).and_then(|f| f.tabs.get_mut(index)) {
                tab.root = root;
            }
        }
        Change::Slot(top, rows) => {
            let tab = ed.frames.get_mut(split.frame).and_then(|f| f.tabs.get_mut(index));
            if let Some(slot) = tab.and_then(|t| t.slot_mut(top).as_mut()) {
                // The rows the pointer gave stay as the slot's buffer changes.
                slot.rows = rows;
                slot.fit = None;
            }
        }
    }
    ops::layout_changed(ed, split.frame);
}

/// A hit below the laid-out rows maps to the last line's end for text editing.
/// Panels accept the blank to the right of a name, but only on a drawn row.
fn panel_row(ed: &Editor, view: ViewId, hit: &Hit) -> Option<bool> {
    let v = ed.views.get(view)?;
    side::Section::of(ed, v.buffer)?;
    Some((hit.row as usize) < v.layout.shown().len())
}

fn moved(cx: &mut Cx<'_>, hit: Option<&Hit>, pos: (f32, f32)) {
    let state = cx.editor().ext.get_or_default::<PointerState>();
    let (divider, split, dragging) = (state.divider, state.split, state.drag.is_some());
    if let Some(split) = split {
        drag_edge(cx, split, pos);
        return;
    }
    if let Some(divider) = divider {
        let metrics = metrics_of(cx, divider.frame);
        side::drag_divider(cx.editor(), divider.frame, &metrics, divider.view, pos.0);
        return;
    }
    let ed = cx.editor();
    // Cancel a pending click beyond the drag threshold even on icons, so moving back cannot revive it.
    let held = crate::list::mouse::holds(ed, pos);
    if dragging && held {
        return;
    }
    match hit {
        Some(hit) if dragging => drag(ed, hit),
        _ if dragging => {}
        hit => {
            let over = hit.and_then(|h| match (h.view, h.area, h.target) {
                (Some(view), HitArea::Body, HitTarget::Pos(p))
                    if !h.void || panel_row(ed, view, h) == Some(true) =>
                {
                    Some((view, p))
                }
                (Some(view), HitArea::Body, HitTarget::Virtual { anchor, .. })
                    if panel_row(ed, view, h) == Some(true) =>
                {
                    Some((view, anchor))
                }
                (Some(view), HitArea::Body, HitTarget::Fringe { line, .. } | HitTarget::Gutter { line })
                    if panel_row(ed, view, h) == Some(true) =>
                {
                    let text = ed.buffers.get(ed.views.get(view)?.buffer)?.text();
                    Some((view, text.line_range(line).start))
                }
                _ => None,
            });
            crate::list::mouse::hover(ed, over);
            crate::help_look::hover(ed, over);
            hover_button(ed, over, hit);
            hover_buffer(cx, over);
        }
    }
}

/// Called with `None` when the pointer leaves the buffer's text.
#[derive(Clone, Copy)]
pub struct OnHover(pub fn(&mut Cx<'_>, BufferId, Option<(ViewId, Pos)>));

fn hover_buffer(cx: &mut Cx<'_>, over: Option<(ViewId, Pos)>) {
    let ed = cx.editor();
    let buffer = over.and_then(|(view, _)| ed.views.get(view).map(|v| v.buffer));
    let state = ed.ext.get_or_default::<PointerState>();
    let left = std::mem::replace(&mut state.hovered, buffer).filter(|&b| Some(b) != buffer);
    let hook = |ed: &Editor, b: BufferId| ed.buffers.get(b)?.ext.get::<OnHover>().copied();
    if let Some(b) = left
        && let Some(OnHover(hover)) = hook(cx.editor(), b)
    {
        hover(cx, b, None);
    }
    if let Some(b) = buffer
        && let Some(OnHover(hover)) = hook(cx.editor(), b)
    {
        hover(cx, b, over);
    }
}

/// Runs after point settles. Virtual text passes its anchor without moving point.
#[derive(Clone, Copy)]
pub struct OnClick(pub fn(&mut Cx<'_>, ViewId, Pos, u8));

fn press(
    cx: &mut Cx<'_>,
    frame: FrameId,
    hit: &Hit,
    pos: (f32, f32),
    button: MouseButton,
    clicks: u8,
    mods: Mods,
) -> Option<ResolvedCall> {
    let ed = cx.editor();
    let view = hit.view?;
    let place = ops::locate(ed, view).filter(|l| l.frame == frame)?.place;
    if matches!(place, Place::Window | Place::Side)
        && mods.is_empty()
        && let Some((p, command)) = crate::section::visibility::click(ed, hit, button, clicks)
        && let Some(call) = ResolvedCall::mouse(ed, command, None, frame, view)
    {
        ops::select(ed, view).ok()?;
        place_point(ed, view, p);
        if button == MouseButton::Left {
            crate::list::mouse::followed(ed);
        }
        return Some(call);
    }
    let at = match (hit.area, hit.target) {
        (HitArea::Body, HitTarget::Pos(_)) if hit.void && panel_row(ed, view, hit) == Some(false) => None,
        (HitArea::Body, HitTarget::Pos(p)) => Some(p),
        _ => None,
    };
    let anchor = match (hit.area, hit.target) {
        (HitArea::Body, HitTarget::Virtual { anchor, .. }) => Some(anchor),
        _ => None,
    };
    match place {
        Place::Window | Place::Side if button == MouseButton::Left => {
            // A panel row that opens on release leaves focus to the visit.
            let opens = at
                .or(anchor)
                .is_some_and(|p| crate::list::mouse::opens_row(ed, view, p, clicks));
            if !opens {
                let _ = ops::select(ed, view);
            }
            if hit.area == HitArea::Body
                && let Some(Spot::Row(spot)) = super::rows::press(ed, view, hit.target)
            {
                let drag = Drag::on_row(ed, view, spot);
                ed.ext.get_or_default::<PointerState>().drag = Some(drag);
                return None;
            }
            let on_click = ed
                .views
                .get(view)
                .and_then(|v| ed.buffers.get(v.buffer))
                .and_then(|b| b.ext.get::<OnClick>().copied());
            let mut clicked = anchor;
            if let Some(p) = at {
                let (p, settled) = if crate::list::mouse::keeps_point(ed, view, p, clicks, hit.void) {
                    // Links wait for release before following the target.
                    (p, p)
                } else {
                    let p = place_point(ed, view, p);
                    // Drag from the settled point, but send the clicked row or fold to the handlers.
                    (p, ed.views.get(view).map_or(p, |v| v.sels.primary().head))
                };
                let drag = Drag::at(ed, view, settled);
                ed.ext.get_or_default::<PointerState>().drag = Some(drag);
                clicked = Some(p);
            }
            if let Some(p) = clicked {
                crate::list::mouse::press(cx, view, p, pos, button, clicks, hit.void);
            }
            if let (Some(OnClick(click)), Some(p)) = (on_click, clicked) {
                click(cx, view, p, clicks);
            }
        }
        Place::Window | Place::Side => {
            if let Some(p) = at.or(anchor) {
                crate::list::mouse::press(cx, view, p, pos, button, clicks, hit.void);
            }
        }
        Place::Prompt if button == MouseButton::Left => {
            if let Some(p) = at {
                let start = crate::prompt::buffer::input_start(ed, view).unwrap_or(0);
                set_point(ed, view, p, start);
            }
        }
        Place::Prompt | Place::Float => {}
    }
    None
}

fn place_point(ed: &mut Editor, view: ViewId, p: Pos) -> Pos {
    let p = set_point(ed, view, p, 0);
    super::rows::leave(ed, view);
    crate::select::ops::settle_view(ed, view);
    p
}

pub fn button_at(ed: &mut Editor, view: ViewId, p: Pos) -> Option<Button> {
    let buffer = ed.views.get(view)?.buffer;
    ed.flush(buffer);
    button_in(ed.buffers.get(buffer)?, view, p)
}

/// The highest-priority button at `p` in a buffer whose decorations have been flushed.
pub(crate) fn button_in(buffer: &crate::Buffer, view: ViewId, p: Pos) -> Option<Button> {
    let filter = DecorFilter {
        view: Some(view),
        layer: DecorLayer::Paint,
        namespaces: None,
    };
    buffer
        .decor()
        .query(p..p + 1, &filter)
        .filter(|(range, _, _)| range.contains(&p))
        .filter_map(|(range, _, d)| match &d.kind {
            DecorKind::Button { command, args } => Some((
                d.priority,
                Button {
                    range,
                    command: Arc::clone(command),
                    args: args.clone(),
                },
            )),
            _ => None,
        })
        .max_by_key(|(priority, _)| *priority)
        .map(|(_, button)| button)
}

pub fn hovered_button(ed: &Editor) -> Option<HoverSpan> {
    let over = ed.ext.get::<PointerState>()?.over_button.clone()?;
    ed.views.get(over.view).is_some().then_some(over)
}

fn hover_button(ed: &mut Editor, over: Option<(ViewId, Pos)>, hit: Option<&Hit>) {
    let span = over.and_then(|(view, p)| {
        let range = if let Some(button) = button_at(ed, view, p) {
            button.range
        } else {
            let inline = hit.filter(|h| h.inline)?;
            crate::section::visibility::click(ed, inline, MouseButton::Left, 1)?;
            p..p + 1
        };
        Some(HoverSpan { view, range })
    });
    ed.ext.get_or_default::<PointerState>().over_button = span;
}

/// Button clicks leave point alone. Ignore the second press of a double click.
fn press_on_button(cx: &mut Cx<'_>, frame: FrameId, hit: &Hit, clicks: u8) -> bool {
    let (Some(view), HitArea::Body) = (hit.view, hit.area) else {
        return false;
    };
    let ed = cx.editor();
    let in_window = ops::locate(ed, view)
        .is_some_and(|l| l.frame == frame && matches!(l.place, Place::Window | Place::Side));
    if hit.void || !in_window {
        return false;
    }
    let Some(button) = button_hit(ed, view, hit.target) else {
        return false;
    };
    if clicks == 1 {
        let _ = ops::select(ed, view);
        let state = ed.ext.get_or_default::<PointerState>();
        state.button = Some((view, button));
        state.drag = None;
    }
    true
}

/// A virtual row button uses the decoration's anchor as its range.
fn button_hit(ed: &mut Editor, view: ViewId, target: HitTarget) -> Option<Button> {
    match target {
        HitTarget::Pos(p) => button_at(ed, view, p),
        HitTarget::Virtual {
            decor,
            idx,
            anchor,
            col,
        } => {
            let buffer = ed.views.get(view)?.buffer;
            let idx = with_layout(ed, view, |layout, doc| {
                let line = doc.text().line_of(anchor.min(doc.len()));
                let (id, row) = layout.virtual_row_index(doc, line, idx)?;
                (id == decor).then_some(u16::try_from(row).ok()?)
            })??;
            let (_, _, decoration) = ed.buffers.get(buffer)?.decor().get(decor)?;
            let buttons = decoration.data.as_deref()?.downcast_ref::<RowButtons>()?;
            let button = buttons.0.iter().find(|b| b.row == idx && b.cols.contains(&col))?;
            Some(Button {
                range: anchor..anchor,
                command: Arc::clone(&button.command),
                args: button.args.clone(),
            })
        }
        _ => None,
    }
}

fn released_on_button(
    cx: &mut Cx<'_>,
    frame: FrameId,
    hit: Option<&Hit>,
    (view, pressed): (ViewId, Button),
) -> Option<ResolvedCall> {
    let hit = hit?;
    let (Some(at), HitArea::Body) = (hit.view, hit.area) else {
        return None;
    };
    if at != view || hit.void {
        return None;
    }
    let ed = cx.editor();
    let now = button_hit(ed, view, hit.target)?;
    if now != pressed {
        return None;
    }
    let call = button_call(ed, frame, view, &now, InvokeOrigin::Mouse)?;
    // A button can be replaced by a visitable row before the second press.
    crate::list::mouse::followed(ed);
    Some(call)
}

fn button_call(
    ed: &Editor,
    frame: FrameId,
    view: ViewId,
    button: &Button,
    origin: InvokeOrigin,
) -> Option<ResolvedCall> {
    let command = ed.reg.commands.id(&button.command)?;
    let def = ed.reg.commands.get(command)?;
    let args = button_args(ed, def, button.args.as_deref());
    Some(ResolvedCall {
        command,
        keys: KeySeq::Keys(smallvec::SmallVec::new()),
        origin,
        input: InputOrigin::Interactive,
        args: Some(args),
        prefix: None,
        shift_translated: false,
        frame,
        view,
        press: None,
    })
}

fn button_args(ed: &Editor, def: &CommandDef, json: Option<&str>) -> Args {
    let value = json
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .map_or(Value::Nil, |json| value_from_json(&json));
    let values: Vec<Value> = match value {
        Value::Nil => Vec::new(),
        Value::List(items) => items.to_vec(),
        Value::Map(fields) => fields.values().cloned().collect(),
        one => vec![one],
    };
    Args(
        values
            .iter()
            .enumerate()
            .map(|(i, v)| match (def.args.get(i), v) {
                // A command that reads its arguments itself takes text as text.
                (None, Value::Str(text)) => ArgValue::Text(Arc::clone(text)),
                (spec, v) => ArgValue::of_value(spec, v, &ed.reg.commands),
            })
            .collect(),
    )
}

/// Dispatch the button's command after `button.press` returns.
fn press_button(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let view = inv.view;
    let point = ed
        .views
        .get(view)
        .map(|v| v.sels.primary().head)
        .ok_or_else(|| CmdError::user("No window"))?;
    let button = button_at(ed, view, point).ok_or_else(|| CmdError::user("No button at point"))?;
    let call = button_call(ed, inv.frame, view, &button, inv.origin)
        .ok_or_else(|| CmdError::user(format!("No command {}", button.command)))?;
    cx.spawn(
        TaskScope::Detached,
        BUTTON_PRESS,
        move |core: AsyncCx| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move { dispatch(&core, call) })
        },
    );
    Ok(())
}

/// Applies the plain click option and reports whether a single cursor remains.
pub(super) fn collapse_for_click(ed: &mut Editor, view: ViewId) -> bool {
    let Some(v) = ed.views.get(view) else {
        return false;
    };
    if v.sels.len() == 1 {
        return true;
    }
    if !opt(ed, crate::select::COLLAPSE_SELECTION, v.buffer, view) {
        return false;
    }
    crate::select::ops::keep_primary(&mut ed.views[view].sels);
    true
}

fn set_point(ed: &mut Editor, view: ViewId, p: Pos, least: Pos) -> Pos {
    let Some(buffer) = ed.views.get(view).map(|v| v.buffer) else {
        return p;
    };
    ed.flush(buffer);
    let Some(b) = ed.buffers.get(buffer) else {
        return p;
    };
    let p = clamp(b.text(), p).max(least);
    collapse_for_click(ed, view);
    if let Some(v) = ed.views.get_mut(view) {
        let primary = v.sels.primary_index();
        let kept = *v.sels.primary();
        v.sels.set(
            primary,
            Selection {
                head: p,
                mark: kept.mark,
                goal: None,
            },
        );
        v.sels.set_region(RegionState::Inactive);
    }
    p
}

pub(crate) fn cancel_drag(ed: &mut Editor) {
    if let Some(state) = ed.ext.get_mut::<PointerState>() {
        state.drag = None;
        state.divider = None;
        if state.split.take().is_some_and(|split| split.moved) {
            tab::commit_history(ed);
        }
    }
}

fn drag(ed: &mut Editor, hit: &Hit) {
    let Some(drag) = ed.ext.get_or_default::<PointerState>().drag else {
        return;
    };
    let (Some(view), HitArea::Body) = (hit.view, hit.area) else {
        return;
    };
    if view != drag.view {
        return;
    }
    // The hit already follows edits. Map the press to the same version before extending the region.
    let of = shown_version(ed, view);
    let moved = if of.0 == drag.of.0 {
        drag.moved(ed, of.1)
    } else {
        None
    };
    let state = ed.ext.get_or_default::<PointerState>();
    let Some(moved) = moved else {
        // A fresh hit test can recover the pointer position, but cannot recover a lost press.
        state.drag = None;
        return;
    };
    state.drag = Some(moved);
    let anchor = moved.anchor;
    if super::rows::drag(ed, view, anchor, hit.target) {
        return;
    }
    let (HitTarget::Pos(p), Spot::Pos(anchor)) = (hit.target, anchor) else {
        return;
    };
    let head = set_point(ed, view, p, 0);
    // The text may have shrunk since the press (output, another view's edit): the anchor stays in it.
    let anchor = ed
        .views
        .get(view)
        .and_then(|v| ed.buffers.get(v.buffer))
        .map_or(head, |b| clamp(b.text(), anchor));
    let temporary = ed
        .views
        .get(view)
        .is_some_and(|v| opt(ed, crate::select::COLLAPSE_SELECTION, v.buffer, view));
    if let Some(v) = ed.views.get_mut(view) {
        let primary = v.sels.primary_index();
        v.sels.set(
            primary,
            Selection {
                head,
                mark: Some(anchor),
                goal: None,
            },
        );
        let state = if head == anchor {
            RegionState::Inactive
        } else if temporary {
            RegionState::Temporary
        } else {
            RegionState::Active
        };
        v.sels.set_region(state);
    }
}

fn shown_version(ed: &Editor, view: ViewId) -> (BufferId, Version) {
    ed.views
        .get(view)
        .and_then(|v| Some((v.buffer, ed.buffers.get(v.buffer)?.version())))
        .unwrap_or_default()
}

pub fn wheel_rows(cx: &mut Cx<'_>, view: ViewId, rows: f32, discrete: bool) -> f32 {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let Some(buffer) = ed.views.get(view).map(|v| v.buffer) else {
        return rows;
    };
    if !discrete {
        return rows * opt(ed, TOUCHPAD_SCROLL_FACTOR, buffer, view) as f32;
    }
    let lines = opt(ed, WHEEL_SCROLL_LINES, buffer, view);
    let speedup = if opt(ed, WHEEL_PROGRESSIVE_SPEED, buffer, view) {
        let last = &mut ed.ext.get_or_default::<PointerState>().notch;
        speedup(last, now, rows > 0.0)
    } else {
        1
    };
    rows * (lines * speedup) as f32
}

fn speedup(last: &mut Option<Notch>, now: Instant, down: bool) -> u32 {
    let run = match *last {
        Some(n) if n.down == down && now.saturating_duration_since(n.at) < QUICK_NOTCHES => {
            (n.run + 1).min(MOST_SPEEDUP)
        }
        _ => 1,
    };
    *last = Some(Notch { at: now, down, run });
    run
}

/// Touchpads send fractional rows. Accumulate them separately for each window.
fn wheel(ed: &mut Editor, view: ViewId, rows: f32) {
    if !rows.is_finite() {
        return;
    }
    let Some(v) = ed.views.get_mut(view) else {
        return;
    };
    let pending = &mut v.wheel_remainder;
    *pending += rows;
    let whole = pending.trunc();
    *pending -= whole;
    if whole == 0.0 {
        return;
    }
    scroll(ed, view, whole as i64);
}

/// Count display rows so scrolling up over a fold cannot put the top inside it.
pub fn scroll(ed: &mut Editor, view: ViewId, rows: i64) {
    if super::flushed_buffer_of(ed, view).is_err() {
        return;
    }
    if crate::term::CopyMotion::Scroll(rows).apply(ed, view).is_some() {
        return;
    }
    let v = &ed.views[view];
    let kept = *v.sels.primary();
    let finished = v.sels.region.is_active()
        && kept.mark.is_some_and(|m| m != kept.head)
        && !ed
            .ext
            .get::<PointerState>()
            .is_some_and(|p| p.drag.is_some_and(|d| d.view == view));
    let start = v.scroll_head();
    let Some((moved, back)) = with_layout(ed, view, |layout, doc| {
        layout.scroll(doc, rows);
        let moved = layout.keep_shown(doc, start, kept.goal);
        let back = finished && start != kept.head && layout.keep_shown(doc, kept.head, kept.goal).is_none();
        (moved, back)
    }) else {
        return;
    };
    if super::rows::paged(ed, view, rows > 0, moved.is_some()) {
        return;
    }
    super::rows::scrolled(ed, view);
    if finished {
        let v = &mut ed.views[view];
        if back {
            v.clear_reveal_selection();
        } else if let Some((edge, _)) = moved {
            v.reveal_selection(edge);
        }
    } else if let (Some((head, goal)), Some(v)) = (moved, ed.views.get_mut(view)) {
        let primary = v.sels.primary_index();
        v.sels.set(
            primary,
            Selection {
                head,
                goal: Some(goal),
                ..kept
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extra_row(ed: &mut Editor, b: BufferId, data: ned_base::Payload) -> ned_base::DecorId {
        use ned_text::{DecorScope, Decoration, Gravity, Placement, StyledText, VRow};
        let row = VRow {
            indent: 0,
            text: StyledText::plain("row", None),
            face: None,
            extend: false,
        };
        let decor = Decoration {
            range: 4..4,
            kind: DecorKind::VirtualLines {
                placement: Placement::Above,
                rows: Arc::from([row]),
                wrap: false,
                embed: None,
            },
            gravity: (Gravity::Right, Gravity::Right),
            scope: DecorScope::Buffer,
            priority: 0,
            evaporate: false,
            data: Some(data),
        };
        ed.buffers
            .get_mut(b)
            .expect("text")
            .derived()
            .decor
            .add(ned_base::NamespaceId(0), decor)
    }

    #[test]
    fn dragging_beside_a_clipped_rtl_tab_stays_on_visible_letters() {
        use ned_layout::{LayoutParams, Paint, TopWins, WrapMode};
        use ned_text::{SelectionSet, Text};

        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let ed = cx.editor();
            let text = Text::from(format!("{}\thidden", "א".repeat(40)).as_str());
            let b = ed.create_buffer(crate::buffer::BufferSpec::scratch("text").with_text(text));
            let frame = ed.create_frame(b, (640, 480), 1.0);
            let view = ed.focused_view(frame).expect("window");
            let rows = with_layout(ed, view, |layout, doc| {
                layout.set_params(LayoutParams {
                    text_cols: 42,
                    wrap: WrapMode::None,
                    ..LayoutParams::default()
                });
                layout.set_rows(1);
                assert_eq!(layout.hit(doc, 0, 0), HitTarget::Pos(78));
                layout.build(doc, &mut Paint::new(&SelectionSet::new(0), &mut TopWins))
            })
            .expect("layout");
            let hit = |x| Hit {
                view: Some(view),
                float: None,
                area: HitArea::Body,
                row: 0,
                target: rows.rows[0].map.target_at(x),
                buffer: Some(b),
                version: Version::ZERO,
                inline: false,
                void: false,
            };
            press(
                cx,
                frame,
                &hit(0),
                (0.0, 0.0),
                MouseButton::Left,
                1,
                Mods::empty(),
            );
            assert_eq!(cx.editor().views[view].sels.primary().head, 78);
            for (x, expected) in [(8, 78..78), (16, 76..78)] {
                press(
                    cx,
                    frame,
                    &hit(x),
                    (x as f32, 0.0),
                    MouseButton::Left,
                    1,
                    Mods::empty(),
                );
                drag(cx.editor(), &hit(0));
                assert_eq!(cx.editor().views[view].sels.primary().range(), Some(expected));
            }
        });
    }

    #[test]
    fn a_drag_from_a_comparison_row_survives_edits_to_its_buffer() {
        // (edit, the row's line after it, the pointer's position after it)
        let cases: [(Range<Pos>, &str, u32, Pos); 3] =
            [(0..0, "zero\n", 2, 15), (4..4, "x", 1, 10), (4..5, "T", 1, 10)];
        for (at, typed, line, pointer) in cases {
            let t = crate::server::tests::TestCore::new();
            t.update(|cx| {
                let ed = cx.editor();
                let b = ed.create_buffer(
                    crate::buffer::BufferSpec::scratch("text")
                        .with_text(ned_text::Text::from("one\ntwo\nthree\nfour\n")),
                );
                let v = ed.create_view(b, super::super::ViewRole::Window, 2);
                let rows = ned_text::CursorRows {
                    source: b,
                    lines: 1..2,
                    tab: 4,
                    refusal: "read only".into(),
                    label: "old".into(),
                };
                let decor = extra_row(ed, b, Arc::new(rows));
                let target = HitTarget::Virtual {
                    decor,
                    idx: 0,
                    anchor: 4,
                    col: 1,
                };
                let Some(Spot::Row(before)) = super::super::rows::press(ed, v, target) else {
                    panic!("the old line's row")
                };
                ed.ext.get_or_default::<PointerState>().drag = Some(Drag::on_row(ed, v, before));
                cx.edit(b)
                    .and_then(|mut tx| tx.replace(at.clone(), typed))
                    .expect("typed");
                crate::edit::commit::commit_buffer(cx, b);
                let ed = cx.editor();
                let version = ed.buffers.get(b).expect("text").version();
                let hit = Hit {
                    view: Some(v),
                    float: None,
                    area: HitArea::Body,
                    row: 3,
                    target: HitTarget::Pos(pointer),
                    buffer: Some(b),
                    version,
                    inline: false,
                    void: false,
                };
                drag(ed, &hit);
                let now = ed
                    .ext
                    .get::<PointerState>()
                    .and_then(|state| state.drag)
                    .unwrap_or_else(|| panic!("the drag goes on after {typed:?} at {at:?}"));
                assert_eq!(
                    now.anchor,
                    Spot::Row(RowSpot { line, ..before }),
                    "the row stays with its line after {typed:?} at {at:?}"
                );
                assert_eq!(
                    ed.views[v].sels.primary().head,
                    pointer,
                    "the region reaches the pointer after {typed:?} at {at:?}"
                );
            });
        }
    }
}
