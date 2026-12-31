// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep copy-mode selections pinned to grid cells through output and reflow.
//! Adopt selection writes against the old text before each edit, then project the cells
//! onto the new text so edit mapping never looks like a selection write.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, CancelToken, Pos, SubId, ViewId};
use ned_core::buffer::external::ExternalApplyHook;
use ned_core::clipboard;
use ned_core::command::StaticPlace;
use ned_core::command::args::Args;
use ned_core::command::dispatch::{CommandEnd, PostInvocationHook, run_nested};
use ned_core::command::invocation::Invocation;
use ned_core::decor::{HighlightSink, InstalledDecorator, ViewCtx};
use ned_core::edit::PASTE_ON_POOL;
use ned_core::event::kinds::EventKind;
use ned_core::face;
use ned_core::kill::{self, KillEntry};
use ned_core::modal;
use ned_core::redisplay::modeline::{self, Span};
use ned_core::redisplay::publish::{style_for, style_of};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::each::SelCx;
use ned_core::select::rect;
use ned_core::term::{CopyMotion, CopyView};
use ned_core::value::{Callback, Value};
use ned_core::view::View;
use ned_core::view::history::points;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler};
use ned_display::{
    CellRange, ClipSelection, CursorShape, Rgba, StyleId, TermCursor, TermOverlay, TermState, WriteOpts,
};
use ned_text::{Assoc, RegionState, Selection, SelectionSet, Text};
use ned_vt::{Backend, PAGE_ROWS, ScreenPoint, Scroll, Scrollbar, TerminalBackend};
use smallvec::SmallVec;

use crate::carry::{Anchored, Named, Shown};
use crate::copy_model::{Model, TrackedRegions, on_row_text, state_of};
use crate::manager::{self, TermListener};
use crate::prefix::{Paste, paste};
use crate::profiles;
use crate::record::{TermEvent, TerminalShared};
use crate::state::{self, COPY};
use crate::text::{self, CHUNK, COLUMNS, Look, Place, RowLayout, RowsRead, TAB, TermText, Want, clamp_row};

/// Typing waits for the initial search read. The rest of the history loads during the search.
const SEARCH_WAIT: Duration = Duration::from_millis(100);

/// Output or a resize can invalidate rows between the read and the copy.
const COPY_READS: usize = 3;

#[derive(Default)]
struct Copies(HashMap<BufferId, Copy>);

struct Copy {
    text: Arc<TermText>,
    view: ViewId,
    /// Only an explicit scroll in this window may move the grid to the layout's top.
    scroll_generation: u64,
    model: Model,
    /// CommandPost clears the program name while the editor owns the keys.
    automatic_owner: Option<u32>,
    /// Output arrived during reflow. Catch up to the cursor once the text has a place again.
    behind: bool,
    /// Epoch and first virtual row after the history at pin time, used to count new rows.
    pinned: Option<(u64, u64)>,
    sub: SubId,
    /// The viewport decorators' epochs the overlay was last drawn for ([`decorations_epoch`]).
    decorated: u64,
}

impl Copy {
    fn changed(&self, view: &View) -> bool {
        self.model.written(state_of(&view.sels)) || view.layout.scroll_generation() != self.scroll_generation
    }
}

/// A cell of the grid as it was numbered when it was taken: the rows can move before it is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Spot {
    /// The cell; a column past the last one stands for the end of the row.
    pub(crate) cell: ScreenPoint,
    pub(crate) layout: RowLayout,
}

#[derive(Clone, Copy, Debug)]
struct Styles {
    region: StyleId,
    cursor: StyleId,
    cursor_color: Option<Rgba>,
}

impl Styles {
    fn of(ed: &mut Editor) -> Styles {
        let cursor_color = ed
            .reg
            .faces
            .id("cursor")
            .and_then(|face| face::face_style(ed, face))
            .map(|(style, _)| style.bg.unwrap_or(style.fg));
        Styles {
            region: style_of(ed, "region"),
            cursor: style_of(ed, "cursor"),
            cursor_color,
        }
    }
}

pub(crate) fn active(ed: &Editor, b: BufferId) -> bool {
    ed.ext.get::<Copies>().is_some_and(|c| c.0.contains_key(&b))
}

fn copy_of(ed: &Editor, b: BufferId) -> Option<&Copy> {
    ed.ext.get::<Copies>()?.0.get(&b)
}

fn copy_mut(ed: &mut Editor, b: BufferId) -> Option<&mut Copy> {
    ed.ext.get_mut::<Copies>()?.0.get_mut(&b)
}

fn entered(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(text) = text::current(ed, b) else {
        return;
    };
    let Some(view) = ed.view_showing(b) else {
        return;
    };
    forget(cx, b);
    let follows = manager::entry(cx.editor(), b).is_some_and(|e| e.spec.follow);
    let listener: TermListener = Rc::new(heard);
    let Ok(sub) = manager::subscribe(cx, b, listener) else {
        return;
    };
    // From here on a reflow is recorded, so the cell pinned below and the text stay in step.
    text.set_copy(true);
    let ed = cx.editor();
    ed.flush(b);
    let state = selections(ed, b, view).map(|sels| state_of(sels));
    let version = ed
        .buffers
        .get(b)
        .map(|buffer| buffer.version())
        .unwrap_or_default();
    let (bar, cursor, model) = text.shared().with_backend(|vt| {
        let model = Model::at_cursor(vt, state, version);
        let (bar, cursor) = (vt.scrollbar(), vt.cursor());
        text.shared()
            .set_following(follows || u64::from(cursor.row) + 1 >= bar.total);
        (bar, cursor, model)
    });
    let automatic_owner = profiles::automatic_owner(ed, b);
    let scroll_generation = ed.views[view].layout.scroll_generation();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(CopyView {
            motion: move_grid,
            attach,
        });
    }
    ed.ext.get_or_default::<Copies>().0.insert(
        b,
        Copy {
            text,
            view,
            scroll_generation,
            model,
            automatic_owner,
            behind: false,
            pinned: None,
            sub,
            decorated: 0,
        },
    );
    refresh_window(cx, b, &bar, cursor.row);
    settle(cx, b, Why::Output);
}

fn left(cx: &mut Cx<'_>, b: BufferId) {
    if !forget(cx, b) {
        return;
    }
    let ed = cx.editor();
    for (_, view) in ed.views.iter_mut().filter(|(_, v)| v.buffer == b) {
        view.set_output_following(None);
    }
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.output_point = None;
    }
    if let Some(entry) = manager::entry_mut(ed, b) {
        entry.overlay = Arc::new(TermOverlay::default());
    }
    modeline::set_process(ed, b, Vec::new());
    crate::mouse::copy_ended(ed, b);
    state::show(ed, b);
    if state::of(ed, b) == Some(TermState::Char) {
        profiles::apply_profile(cx, b);
    }
}

fn forget(cx: &mut Cx<'_>, b: BufferId) -> bool {
    let Some(mut copy) = cx.editor().ext.get_mut::<Copies>().and_then(|c| c.0.remove(&b)) else {
        return false;
    };
    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
        buffer.ext.remove::<CopyView>();
    }
    copy.text.set_copy(false);
    copy.text.shared().with_backend(|vt| {
        copy.model.untrack(vt);
        copy.text.shared().set_following(true);
        copy.text.shared().scroll_to_tail(vt);
    });
    copy.text.shared().wake_ui();
    manager::unsubscribe(cx, copy.sub);
    true
}

/// A restart invalidates every cell tracked by the old engine.
fn on_current_engine(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(old) = copy_text(ed, b) else {
        return;
    };
    if text::current(ed, b).is_some_and(|now| !Arc::ptr_eq(&now, &old)) {
        forget(cx, b);
        if in_copy_state(cx.editor(), b) {
            entered(cx, b);
        }
    }
}

pub fn in_copy_state(ed: &Editor, b: BufferId) -> bool {
    matches!(manager::state(ed, b), Some(TermState::Copy | TermState::Exited))
}

/// Return false if a cell was pruned or its layout can no longer be mapped.
pub(crate) fn select_cells(
    cx: &mut Cx<'_>,
    b: BufferId,
    view: ViewId,
    head: Spot,
    mark: Option<Spot>,
) -> bool {
    follow_window(cx.editor(), b, Some(view));
    sync(cx.editor(), b);
    let Some(text) = copy_text(cx.editor(), b) else {
        return false;
    };
    let spots: SmallVec<[Spot; 2]> = std::iter::once(head).chain(mark).collect();
    let find = |vt: &mut Backend, now: &text::CellNow<'_>| -> Option<SmallVec<[Named; 2]>> {
        spots
            .iter()
            .map(|spot| on_row_text(vt, now(spot.cell, spot.layout)?))
            .collect()
    };
    // The rows are read first, so the text holds them when the cells are projected.
    let Some(cells) = text.with_cells(find) else {
        return false;
    };
    for at in &cells {
        text::refresh(
            cx,
            b,
            &Want::Rows(at.cell.row..at.cell.row.saturating_add(1)),
            CHUNK,
        );
    }
    let follows_output = manager::entry(cx.editor(), b).is_some_and(|e| e.spec.follow);
    let Some(copy) = copy_mut(cx.editor(), b) else {
        return false;
    };
    let selected = text.with_cells(|vt, now| {
        let cells = find(vt, now)?;
        copy.model.select(vt, cells[0], cells.get(1).copied());
        text.shared()
            .set_following(follows(&copy.model, vt, follows_output));
        Some(())
    });
    if selected.is_none() {
        return false;
    }
    project(cx.editor(), b);
    settle(cx, b, Why::User);
    true
}

/// Keep point inside the viewport. Return whether the live screen is visible again.
pub(crate) fn scroll_by(cx: &mut Cx<'_>, b: BufferId, view: ViewId, rows: isize) -> bool {
    follow_window(cx.editor(), b, Some(view));
    sync(cx.editor(), b);
    let follows_output = manager::entry(cx.editor(), b).is_some_and(|e| e.spec.follow);
    let Some(copy) = copy_mut(cx.editor(), b) else {
        return true;
    };
    let text = Arc::clone(&copy.text);
    let (at_tail, edge) = text.shared().with_backend(|vt| {
        let (bar, at_tail) = text.shared().scroll_by(vt, rows);
        let (top, bottom) = (bar.offset, bar.offset + bar.len.saturating_sub(1));
        let edge = match copy.model.head(vt).map(|head| u64::from(head.row)) {
            Some(row) if (top..=bottom).contains(&row) => None,
            Some(row) if row < top => Some(top),
            _ => Some(bottom),
        };
        let edge = edge.map(|row| ScreenPoint {
            row: clamp_row(row),
            col: 0,
        });
        if let Some(cell) = edge {
            copy.model.select(vt, Named::at(cell), None);
            text.shared()
                .set_following(at_tail && follows(&copy.model, vt, follows_output));
        } else if !at_tail {
            text.shared().set_following(false);
        }
        (at_tail, edge)
    });
    text.shared().wake_ui();
    if let Some(cell) = edge {
        project(cx.editor(), b);
        text::refresh(cx, b, &Want::Rows(cell.row..cell.row.saturating_add(1)), CHUNK);
    }
    settle(cx, b, Why::User);
    at_tail
}

/// Include a page in either direction. Another window's point can be far from
/// the shared viewport, so read its row separately without loading the gap.
fn refresh_window(cx: &mut Cx<'_>, b: BufferId, bar: &Scrollbar, row: u32) {
    let top = bar.offset.saturating_sub(bar.len);
    let bottom = (bar.offset + 2 * bar.len).min(bar.total);
    let rows = clamp_row(top)..clamp_row(bottom);
    if !rows.contains(&row) {
        text::refresh(cx, b, &Want::Rows(row..row.saturating_add(1)), CHUNK);
    }
    text::refresh(cx, b, &Want::Rows(rows), CHUNK);
}

fn buffer_text(ed: &mut Editor, b: BufferId) -> Text {
    text::flushed_buffer(ed, b)
        .map(|buf| buf.text().clone())
        .unwrap_or_default()
}

pub(crate) fn position(text: &Text, place: &Place, at: ScreenPoint) -> Option<Pos> {
    let line = place.line(at.row)?;
    Some(text.from_line_col(line, u32::from(at.col), COLUMNS))
}

pub(crate) fn cell(text: &Text, place: &Place, pos: Pos, cols: u16) -> Option<ScreenPoint> {
    let (line, col) = text.to_line_col(pos, COLUMNS);
    let line = match place.row(line) {
        Some(_) => line,
        None => line
            .checked_sub(1)
            .filter(|l| pos >= text.len() && place.row(*l).is_some())?,
    };
    let col = u16::try_from(col).unwrap_or(u16::MAX).min(cols.saturating_sub(1));
    Some(ScreenPoint {
        row: place.row(line)?,
        col,
    })
}

/// A motion can put point on the last row without putting it at the shell's cursor.
pub(crate) fn point_track(ed: &Editor, b: BufferId, view: ViewId) -> (Option<&Model>, bool) {
    let Some(copy) = copy_of(ed, b).filter(|c| c.view == view) else {
        return (None, false);
    };
    let Some(v) = ed.views.get(view).filter(|v| v.buffer == b) else {
        return (None, false);
    };
    if copy.model.written(state_of(&v.sels)) {
        return (None, false);
    }
    let follows = v
        .output_following()
        .unwrap_or_else(|| copy.text.shared().following())
        && copy.model.at_shell_cursor();
    (Some(&copy.model), follows)
}

fn copy_text(ed: &Editor, b: BufferId) -> Option<Arc<TermText>> {
    copy_of(ed, b).map(|copy| Arc::clone(&copy.text))
}

fn placed(ed: &mut Editor, b: BufferId, text: &TermText) -> bool {
    let base = buffer_text(ed, b);
    text.with_engine(&base, |_, place| place.is_some())
}

/// A buffer switch resets the text top even when the grid hasn't moved.
/// A subsequent explicit history restore still changes the generation.
fn attach(ed: &mut Editor, view: ViewId) {
    let b = ed.views[view].buffer;
    follow_window(ed, b, None);
    let generation = ed.views[view].layout.scroll_generation();
    let Some(copy) = copy_mut(ed, b) else { return };
    if copy.view == view {
        copy.scroll_generation = generation;
    }
    let text = Arc::clone(&copy.text);
    let base = buffer_text(ed, b);
    text.with_anchor(&base, |vt, _, anchor| {
        place_layout(&mut ed.views[view], &base, anchor, &vt.scrollbar());
    });
}

/// A reopened popup can have the same selections in a new window.
fn follow_window(ed: &mut Editor, b: BufferId, view: Option<ViewId>) {
    let shows = |v: ViewId| ed.views.get(v).is_some_and(|v| v.buffer == b);
    let Some(current) = copy_of(ed, b).map(|c| c.view) else {
        return;
    };
    let wanted = view
        .filter(|v| shows(*v))
        .or_else(|| (!shows(current)).then(|| ed.view_showing(b)).flatten());
    if let Some(wanted) = wanted.filter(|&v| v != current) {
        let scroll_generation = ed.views[wanted].layout.scroll_generation();
        let Some(copy) = copy_mut(ed, b) else {
            return;
        };
        copy.view = wanted;
        copy.scroll_generation = scroll_generation;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    User,
    /// The text or the output moved: the view stays unless point went to another cell.
    Output,
}

fn sync(ed: &mut Editor, b: BufferId) {
    ed.flush(b);
    let Some(copy) = copy_of(ed, b) else {
        return;
    };
    let (text, view) = (Arc::clone(&copy.text), copy.view);
    let Some(state) = selections(ed, b, view).map(|sels| state_of(sels)) else {
        return;
    };
    if copy_of(ed, b).is_none_or(|copy| !copy.model.written(state)) {
        return;
    }
    let Some(set) = selections(ed, b, view).map(|sels| sels.snapshot()) else {
        return;
    };
    // Restored layouts carry their own follow setting.
    let known = shown_view(ed, b, view).and_then(|v| ed.views[v].output_following());
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let (base, version) = (buffer.text().clone(), buffer.version());
    let follows_output = manager::entry(ed, b).is_some_and(|e| e.spec.follow);
    let Some(copy) = copy_mut(ed, b) else {
        return;
    };
    if copy.model.version() != version {
        // A change no hook saw: its mapping cannot be told from a write.
        project(ed, b);
        return;
    }
    text.with_anchor(&base, |vt, _, anchor| {
        let moved = copy.model.adopt(vt, &base, anchor.as_ref(), &set, state);
        if copy.model.region_active() {
            text.shared().set_following(false);
        } else if let Some(follow) = known {
            text.shared().set_following(follow);
        } else if moved {
            text.shared()
                .set_following(follows(&copy.model, vt, follows_output));
        }
    });
}

fn follows(model: &Model, vt: &Backend, follows_output: bool) -> bool {
    !model.region_active()
        && model.head(vt).is_some_and(|head| {
            u64::from(head.row) + 1 >= vt.scrollbar().total || (follows_output && head.row >= vt.cursor().row)
        })
}

/// A Lua view operation can arrive without a CommandPre, including in another split.
fn move_grid(ed: &mut Editor, view: ViewId, motion: CopyMotion) -> bool {
    let b = ed.views[view].buffer;
    follow_window(ed, b, Some(view));
    sync(ed, b);
    // A history restore and a relative scroll can arrive in one Lua call.
    if copy_of(ed, b).is_some_and(|c| c.scroll_generation != ed.views[view].layout.scroll_generation()) {
        present(ed, b, Why::Output);
    }
    let follows_output = manager::entry(ed, b).is_some_and(|e| e.spec.follow);
    let Some(copy) = copy_mut(ed, b) else { return false };
    let text = Arc::clone(&copy.text);
    let shared = text.shared();
    let (scrolled, full) = shared.with_backend(|vt| {
        let bar = vt.scrollbar();
        let before = copy.model.head_pin();
        let (top, full) = copy.model.motion(vt, &bar, shared.tail_top(&bar), motion);
        if before != copy.model.head_pin() {
            shared.set_following(follows(&copy.model, vt, follows_output));
        }
        let scrolled = show(shared, vt, copy.model.head(vt), top);
        (scrolled, full)
    });
    project(ed, b);
    present(ed, b, Why::Output);
    if scrolled {
        shared.wake_ui();
    }
    full
}

/// Copy text has one unwrapped line per grid row. Use the row's position in this
/// text, which can still include pruned rows or predate a reflow.
fn place_layout(view: &mut View, base: &Text, anchor: Option<Anchored<'_>>, bar: &Scrollbar) {
    view.layout.set_rows(clamp_row(bar.len).max(1));
    let Some(anchor) = anchor else { return };
    let row = clamp_row(bar.offset);
    let line = match anchor.place() {
        Some(place) => place.line(row),
        None => Some(base.line_of(anchor.pos_of(base, Named::at(ScreenPoint { row, col: 0 })).pos)),
    };
    if let Some(line) = line {
        let mut top = view.layout.top();
        top.block = line;
        top.row = 0;
        top.px = 0;
        view.layout.adjust_top(top);
    }
}

/// Until the text maps to the grid again, leave selections in place and mark them synced.
fn project(ed: &mut Editor, b: BufferId) {
    ed.flush(b);
    let Some(copy) = copy_mut(ed, b) else {
        return;
    };
    let (text, view) = (Arc::clone(&copy.text), copy.view);
    let scroll_generation = copy.scroll_generation;
    let mut model = std::mem::take(&mut copy.model);
    let mut moved = None;
    if let Some(buffer) = ed.buffers.get(b) {
        let (base, version, from) = (buffer.text().clone(), buffer.version(), model.version());
        let mapped = |pos: Pos| {
            if from == version {
                Some(pos)
            } else {
                buffer.changes().map(from, pos, Assoc::After)
            }
        };
        let placed = text.with_anchor(&base, |vt, _, anchor| {
            let bar = vt.scrollbar();
            let end = text.shared().tail_top(&bar) + bar.len;
            if end < bar.total {
                model.limit_to(vt, clamp_row(end.saturating_sub(1)));
            }
            // Leave an explicit history restore for present() to apply.
            if let Some(v) = ed.views.get_mut(view)
                && v.buffer == b
                && v.layout.scroll_generation() == scroll_generation
            {
                place_layout(v, &base, anchor, &bar);
            }
            let Some(anchor) = anchor else {
                return false;
            };
            model.place(vt, &base, &anchor, mapped);
            true
        });
        if let Some(sels) = selections(ed, b, view) {
            if placed {
                let old = sels.primary().head;
                model.write(sels, version);
                let head = sels.primary().head;
                moved = (old != head).then_some((old, head));
            } else {
                model.synced_unplaced(sels, version);
            }
        }
    }
    let shown = shown_view(ed, b, view);
    // Going back restores the window's point over the hidden buffer's saved selection.
    if shown.is_none()
        && let Some((old, head)) = moved
    {
        let saved: SmallVec<[_; 2]> = points(ed, b).filter(|&(_, at)| at == old).collect();
        if let Some(buffer) = ed.buffers.get_mut(b) {
            for (point, _) in saved {
                buffer.derived().anchors.set(point, head);
            }
        }
    }
    if let Some(copy) = copy_mut(ed, b) {
        copy.model = model;
        if let Some(v) = shown {
            ed.views[v].set_output_following(Some(text.shared().following()));
        }
    }
}

fn shown_view(ed: &Editor, b: BufferId, view: ViewId) -> Option<ViewId> {
    ed.views.get(view).filter(|v| v.buffer == b).map(|_| view)
}

pub(crate) fn settle(cx: &mut Cx<'_>, b: BufferId, why: Why) {
    on_current_engine(cx, b);
    sync(cx.editor(), b);
    let Some(text) = copy_text(cx.editor(), b) else {
        return;
    };
    if !placed(cx.editor(), b, &text) {
        let bar = text.shared().with_backend(|vt| vt.scrollbar());
        refresh_window(cx, b, &bar, clamp_row(bar.offset));
    }
    project(cx.editor(), b);
    // Reading a shared row separates endpoints that mapped to the same position.
    read_rows_of(cx, b, true);
    present(cx.editor(), b, why);
}

fn read_rows_of(cx: &mut Cx<'_>, b: BufferId, shared: bool) {
    let Some(copy) = copy_of(cx.editor(), b) else {
        return;
    };
    let rows = copy
        .text
        .shared()
        .with_backend(|vt| copy.model.unread_rows(vt, shared));
    let started = Instant::now();
    for rows in rows.chunk_by(|a, b| a / PAGE_ROWS == b / PAGE_ROWS) {
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
            continue;
        };
        let left = CHUNK.saturating_sub(started.elapsed());
        text::refresh(cx, b, &Want::Rows(*first..last.saturating_add(1)), left);
    }
}

fn present(ed: &mut Editor, b: BufferId, why: Why) {
    let styles = Styles::of(ed);
    let base = buffer_text(ed, b);
    let Some(copy) = copy_mut(ed, b) else {
        return;
    };
    let (text, view) = (Arc::clone(&copy.text), copy.view);
    let scroll_generation = copy.scroll_generation;
    let reveal = copy.model.take_moved() || text.shared().following() || why == Why::User;
    let model = std::mem::take(&mut copy.model);
    let drawn = shown_view(ed, b, view).map(|view| {
        let v = &ed.views[view];
        let requested = (v.layout.scroll_generation() != scroll_generation)
            .then(|| base.line_range(v.layout.top().block).start);
        // Taken before the overlay is built, so highlights that change meanwhile are drawn again.
        let decorated = decorations_epoch(ed, b, view);
        let (overlay, scrolled, look, cursor) = text.with_anchor(&base, |vt, look, anchor| {
            let top = requested
                .and_then(|pos| anchor?.cell_now(&base, pos))
                .map(|at| at.cell.row);
            // A picker can cover point on the bottom row. A repaint of the live screen
            // must not scroll pinned history to reveal the same tracked cell.
            let head = model.cursor(vt);
            let scrolled = (reveal || top.is_some()) && show(text.shared(), vt, head, top);
            let (bar, cols) = (vt.scrollbar(), vt.size().cols);
            if scrolled || requested.is_some() {
                place_layout(&mut ed.views[view], &base, anchor, &bar);
            }
            let place = anchor.and_then(|a| a.place());
            let set = &ed.views[view].sels;
            let mut overlay = if let Some(place) = &place
                && !model.unread_heads()
                && !model.on_wrapped_blanks(vt)
            {
                overlay(&base, place, set, &bar, cols, styles)
            } else {
                cells_overlay(vt, &model, &bar, styles)
            };
            if let Some(head) = head.or_else(|| cell(&base, place.as_ref()?, set.primary().head, cols)) {
                draw_cursor(&mut overlay, head, true, &bar, styles);
            }
            let cursor = place.and_then(|place| {
                under_decorations(&mut overlay, &base, &place, &bar, cols, |shown| {
                    decorations(ed, b, view, shown)
                });
                position(&base, &place, vt.cursor())
            });
            (overlay, scrolled, *look, cursor)
        });
        (overlay, scrolled, look, cursor, decorated)
    });
    if let Some(copy) = copy_mut(ed, b) {
        copy.model = model;
    }
    let Some((overlay, scrolled, look, cursor, decorated)) = drawn else {
        return;
    };
    if let (Some(cursor), Some(buffer)) = (cursor, ed.buffers.get_mut(b)) {
        buffer.output_point = Some(cursor);
    }
    let follow = text.shared().following();
    ed.views[view].set_output_following(Some(follow));
    let scroll_generation = ed.views[view].layout.scroll_generation();
    let below = copy_mut(ed, b).map_or(0, |copy| {
        copy.scroll_generation = scroll_generation;
        copy.decorated = decorated;
        pin(copy, follow, &look)
    });
    if scrolled {
        text.shared().wake_ui();
    }
    show_pinned(ed, b, below);
    draw(ed, b, overlay);
}

fn pin(copy: &mut Copy, follow: bool, look: &Look) -> u64 {
    rows_below(&mut copy.pinned, follow, look.epoch, look.shift + look.total)
}

/// Virtual row numbers restart on reflow, so an epoch change resets the count.
fn rows_below(pinned: &mut Option<(u64, u64)>, follow: bool, epoch: u64, end: u64) -> u64 {
    if follow {
        *pinned = None;
        return 0;
    }
    let from = match *pinned {
        Some((at, from)) if at == epoch => from,
        _ => {
            *pinned = Some((epoch, end));
            end
        }
    };
    end.saturating_sub(from)
}

fn show_pinned(ed: &mut Editor, b: BufferId, rows: u64) {
    let spans = if rows == 0 {
        Vec::new()
    } else {
        vec![Span::new(format!(" +{rows}"), &[])]
    };
    modeline::set_process(ed, b, spans);
}

fn show(
    shared: &TerminalShared,
    vt: &mut Backend,
    head: Option<ScreenPoint>,
    requested: Option<u32>,
) -> bool {
    if shared.following() && requested.is_none() {
        return shared.scroll_to_tail(vt);
    }
    let Some(head) = head else {
        return false;
    };
    let bar = vt.scrollbar();
    let tail = shared.tail_top(&bar);
    let row = u64::from(head.row);
    let first = row.saturating_sub(bar.len.saturating_sub(1));
    let top = requested
        .map_or(bar.offset, u64::from)
        .clamp(first, row)
        .min(tail);
    if top < tail {
        shared.set_following(false);
    }
    if top == bar.offset {
        return false;
    }
    vt.scroll_viewport(Scroll::Row(clamp_row(top)));
    true
}

fn extent(s: &Selection, shown: bool) -> Range<Pos> {
    match s.range() {
        Some(range) if shown => range,
        _ => s.head..s.head,
    }
}

fn in_view(p: ScreenPoint, bar: &Scrollbar) -> Option<(u16, u16)> {
    let row = u64::from(p.row).checked_sub(bar.offset)?;
    (row < bar.len).then(|| (u16::try_from(row).unwrap_or(u16::MAX), p.col))
}

fn shown_text(base: &Text, place: &Place, bar: &Scrollbar) -> Option<(Range<u32>, Range<Pos>)> {
    let rows = clamp_row(bar.offset)..clamp_row(bar.offset + bar.len);
    let lines = place.lines_showing(rows)?;
    // Include the line break: cell() places a head after the final newline on the last row.
    let shown = base.line_range(lines.start).start..base.line_range(lines.end).start;
    Some((lines, shown))
}

/// Keep search highlights beneath cursors and regions.
fn under_decorations(
    out: &mut TermOverlay,
    base: &Text,
    place: &Place,
    bar: &Scrollbar,
    cols: u16,
    decorations: impl FnOnce(Range<Pos>) -> Vec<(Range<Pos>, StyleId)>,
) {
    let Some((_, shown)) = shown_text(base, place, bar) else {
        return;
    };
    let marks: Vec<(CellRange, StyleId)> = decorations(shown)
        .into_iter()
        .filter_map(|(range, style)| Some((cells_of(base, place, range, cols, bar)?, style)))
        .collect();
    out.marks.splice(0..0, marks);
}

/// The viewport search assumes selections are sorted by position.
fn overlay(
    base: &Text,
    place: &Place,
    set: &SelectionSet,
    bar: &Scrollbar,
    cols: u16,
    styles: Styles,
) -> TermOverlay {
    let mut out = TermOverlay::default();
    let Some((lines, shown)) = shown_text(base, place, bar) else {
        return out;
    };
    let region = set.region.is_active();
    let sels = set.as_slice();
    let primary = set.primary();
    if region
        && set.rect
        && let Some(mark) = primary.mark
    {
        rect_marks(
            base,
            place,
            (primary.head, mark),
            &lines,
            bar,
            styles.region,
            &mut out,
        );
    }
    let from = sels.partition_point(|s| extent(s, region).end < shown.start);
    for (i, s) in sels.iter().enumerate().skip(from) {
        if extent(s, region).start > shown.end {
            break;
        }
        if region
            && !set.rect
            && let Some(region) = s.range()
            && let Some(range) = cells_of(base, place, region, cols, bar)
        {
            out.marks.push((range, styles.region));
        }
        if i != set.primary_index()
            && let Some(head) = cell(base, place, s.head, cols)
        {
            draw_cursor(&mut out, head, false, bar, styles);
        }
    }
    out
}

fn draw_cursor(out: &mut TermOverlay, head: ScreenPoint, primary: bool, bar: &Scrollbar, styles: Styles) {
    match in_view(head, bar) {
        Some((row, col)) if primary => {
            out.cursor = Some(TermCursor {
                col,
                row,
                in_viewport: true,
                visible: true,
                shape: CursorShape::Box,
                color: styles.cursor_color,
            });
        }
        Some((row, col)) => out.marks.push((
            CellRange {
                start: (row, col),
                end: (row, col.saturating_add(1)),
            },
            styles.cursor,
        )),
        None => {}
    }
}

/// Omit text highlights while the text and grid disagree.
fn cells_overlay(vt: &Backend, model: &Model, bar: &Scrollbar, styles: Styles) -> TermOverlay {
    let mut out = TermOverlay::default();
    let (primary, cells) = model.cells(vt);
    if model.region_active()
        && model.rect()
        && let Some((head, Some(mark))) = cells.get(primary)
    {
        let (left, right) = (head.col.min(mark.col), head.col.max(mark.col));
        let shown = clamp_row(bar.offset)..clamp_row(bar.offset + bar.len);
        for row in head.row.min(mark.row).max(shown.start)..=head.row.max(mark.row) {
            let Some((row, _)) = in_view(ScreenPoint { row, col: 0 }, bar) else {
                break;
            };
            out.marks.push((
                CellRange {
                    start: (row, left),
                    end: (row, right),
                },
                styles.region,
            ));
        }
    }
    for (i, (head, mark)) in cells.iter().enumerate() {
        if model.region_active()
            && !model.rect()
            && let Some(range) = mark.and_then(|mark| visible_range(*head, mark, bar))
        {
            out.marks.push((range, styles.region));
        }
        if i == primary {
            continue;
        }
        // Clamp as in cell() so the cursor stays put when the text catches up.
        let head = ScreenPoint {
            col: head.col.min(vt.size().cols.saturating_sub(1)),
            ..*head
        };
        draw_cursor(&mut out, head, false, bar, styles);
    }
    out
}

fn rect_marks(
    base: &Text,
    place: &Place,
    corners: (Pos, Pos),
    lines: &Range<u32>,
    bar: &Scrollbar,
    style: StyleId,
    out: &mut TermOverlay,
) {
    let (l1, c1) = base.to_line_col(corners.0, COLUMNS);
    let (l2, c2) = base.to_line_col(corners.1, COLUMNS);
    let column = |c: u32| u16::try_from(c).unwrap_or(u16::MAX);
    let (left, right) = (column(c1.min(c2)), column(c1.max(c2)));
    for line in l1.min(l2).max(lines.start)..=l1.max(l2).min(lines.end.saturating_sub(1)) {
        let Some((row, _)) = place
            .row(line)
            .and_then(|row| in_view(ScreenPoint { row, col: 0 }, bar))
        else {
            continue;
        };
        out.marks.push((
            CellRange {
                start: (row, left),
                end: (row, right),
            },
            style,
        ));
    }
}

fn visible_range(a: ScreenPoint, b: ScreenPoint, bar: &Scrollbar) -> Option<CellRange> {
    let key = |p: &ScreenPoint| (p.row, p.col);
    let (start, end) = if key(&a) <= key(&b) { (a, b) } else { (b, a) };
    let top = bar.offset;
    let bottom = bar.offset + bar.len;
    if u64::from(end.row) < top || u64::from(start.row) >= bottom || key(&start) == key(&end) {
        return None;
    }
    let row = |r: u32| u16::try_from(u64::from(r) - top).unwrap_or(u16::MAX);
    let from = if u64::from(start.row) < top {
        (0, 0)
    } else {
        (row(start.row), start.col)
    };
    let to = if u64::from(end.row) >= bottom {
        (u16::try_from(bar.len).unwrap_or(u16::MAX), 0)
    } else {
        (row(end.row), end.col)
    };
    Some(CellRange { start: from, end: to })
}

fn cells_of(base: &Text, place: &Place, range: Range<Pos>, cols: u16, bar: &Scrollbar) -> Option<CellRange> {
    if range.is_empty() {
        return None;
    }
    let start = cell(base, place, range.start, cols)?;
    let (line, col) = base.to_line_col(range.end, COLUMNS);
    let end = match place.row(line) {
        Some(row) => ScreenPoint {
            row,
            col: u16::try_from(col).unwrap_or(u16::MAX).min(cols),
        },
        // The last newline ends the region one row past the grid. The cursor stays on the grid.
        None if range.end == base.len() => ScreenPoint {
            row: place.row(line.checked_sub(1)?)?.saturating_add(1),
            col: 0,
        },
        None => return None,
    };
    visible_range(start, end, bar)
}

fn with_decorators<R>(
    ed: &mut Editor,
    b: BufferId,
    view: ViewId,
    shown: &[Range<Pos>],
    f: impl FnOnce(&ViewCtx<'_>, &mut [InstalledDecorator]) -> R,
) -> Option<R> {
    let selected = ed.focused_frame().and_then(|frame| ed.focused_view(frame)) == Some(view);
    let Editor {
        buffers, views, reg, ..
    } = ed;
    let buffer = buffers.get(b)?;
    let v = views.get(view).filter(|v| v.buffer == b)?;
    let ctx = ViewCtx {
        view,
        buffer: b,
        text: buffer.text(),
        version: buffer.version(),
        sels: &v.sels,
        selected,
        buffer_ext: &buffer.ext,
        shown,
    };
    Some(f(&ctx, &mut reg.hooks.decorators))
}

/// Draw higher-priority highlights last, as in file windows.
fn decorations(ed: &mut Editor, b: BufferId, view: ViewId, shown: Range<Pos>) -> Vec<(Range<Pos>, StyleId)> {
    let found = with_decorators(ed, b, view, std::slice::from_ref(&shown), |ctx, decorators| {
        let mut sink = HighlightSink::default();
        for installed in decorators {
            installed.decorator.decorate(ctx, shown.clone(), &mut sink);
        }
        sink
    });
    let mut found: Vec<_> = found
        .iter()
        .flat_map(HighlightSink::highlights)
        .filter(|h| !h.range.is_empty())
        .collect();
    found.sort_by_key(|h| h.priority);
    found
        .into_iter()
        .map(|h| (h.range.clone(), style_for(h.face)))
        .collect()
}

fn decorations_epoch(ed: &mut Editor, b: BufferId, view: ViewId) -> u64 {
    with_decorators(ed, b, view, &[], |ctx, decorators| {
        let mut h = std::hash::DefaultHasher::new();
        for installed in decorators.iter() {
            std::hash::Hash::hash(&(installed.id, installed.decorator.epoch(ctx)), &mut h);
        }
        std::hash::Hasher::finish(&h)
    })
    .unwrap_or_default()
}

/// Search results and timed highlights can change between commands without terminal output.
fn outside_changes(cx: &mut Cx<'_>) {
    let Some(copies) = cx.editor().ext.get::<Copies>() else {
        return;
    };
    let buffers: SmallVec<[BufferId; 2]> = copies.0.keys().copied().collect();
    for b in buffers {
        on_current_engine(cx, b);
        follow_window(cx.editor(), b, None);
        let ed = cx.editor();
        let Some((text, view)) = copy_of(ed, b).map(|c| (Arc::clone(&c.text), c.view)) else {
            continue;
        };
        if copy_of(ed, b).is_some_and(|c| c.behind) && placed(ed, b, &text) {
            sync(ed, b);
            follow_output(cx, b);
        }
        let ed = cx.editor();
        let Some(view) = shown_view(ed, b, view) else {
            continue;
        };
        ed.flush(b);
        let epoch = decorations_epoch(ed, b, view);
        let Some(copy) = copy_of(ed, b) else {
            continue;
        };
        if copy.changed(&ed.views[view]) {
            settle(cx, b, Why::User);
        } else if copy.decorated != epoch {
            present(cx.editor(), b, Why::Output);
        }
    }
}

fn draw(ed: &mut Editor, b: BufferId, overlay: TermOverlay) {
    let Some(entry) = manager::entry_mut(ed, b) else {
        return;
    };
    if *entry.overlay == overlay {
        return;
    }
    entry.overlay = Arc::new(overlay);
    state::show(ed, b);
}

/// Neither hook may read rows or change the text.
struct TextHook;

impl ExternalApplyHook for TextHook {
    fn before(&self, cx: &mut Cx<'_>, b: BufferId) {
        sync(cx.editor(), b);
    }

    fn after(&self, cx: &mut Cx<'_>, b: BufferId) {
        if active(cx.editor(), b) {
            project(cx.editor(), b);
            present(cx.editor(), b, Why::Output);
        }
    }
}

fn selections(ed: &mut Editor, b: BufferId, view: ViewId) -> Option<&mut SelectionSet> {
    if let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == b) {
        return Some(&mut v.sels);
    }
    ed.buffers.get_mut(b)?.last_sels.as_mut()
}

fn heard(cx: &mut Cx<'_>, b: BufferId, event: &TermEvent) {
    if !matches!(event, TermEvent::Output { .. }) {
        return;
    }
    on_current_engine(cx, b);
    follow_window(cx.editor(), b, None);
    // A write made since the last sync decides first whether point still follows.
    sync(cx.editor(), b);
    follow_output(cx, b);
}

fn follow_output(cx: &mut Cx<'_>, b: BufferId) {
    let Some(text) = copy_text(cx.editor(), b) else {
        return;
    };
    let (bar, cursor) = text.shared().with_backend(|vt| (vt.scrollbar(), vt.cursor()));
    // A saved layout can still have a follower while this window reads history. Keep the
    // program cursor's row materialized without scrolling or moving the reader.
    let rows = if text.shared().following() {
        clamp_row(bar.total.saturating_sub(2 * bar.len))..clamp_row(bar.total)
    } else {
        cursor.row..cursor.row.saturating_add(1)
    };
    text::refresh(cx, b, &Want::Rows(rows), CHUNK);
    let ed = cx.editor();
    let base = buffer_text(ed, b);
    let (placed, head) = text.with_engine(&base, |vt, place| {
        let head = place.and_then(|place| position(&base, &place, vt.cursor()));
        (place.is_some(), head)
    });
    if let (Some(head), Some(buffer)) = (head, ed.buffers.get_mut(b)) {
        buffer.output_point = Some(head);
    }
    if let Some(copy) = copy_mut(ed, b) {
        // Newer rows can wait for the next output event.
        copy.behind = text.shared().following() && !placed;
        if text.shared().following() && head.is_some() {
            text.shared().with_backend(|vt| copy.model.follow(vt));
        }
    }
    project(ed, b);
    present(cx.editor(), b, Why::Output);
}

/// A hidden terminal can exit without a window to follow. Pin its cursor when shown,
/// before the first command could replace a selection made since the visit.
fn ensure_copy(cx: &mut Cx<'_>, b: BufferId) {
    on_current_engine(cx, b);
    if !active(cx.editor(), b) && in_copy_state(cx.editor(), b) {
        entered(cx, b);
    }
}

fn before_command(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    ensure_copy(cx, b);
    let view = cx.core().invocation().map(|inv| inv.view);
    follow_window(cx.editor(), b, view);
    sync(cx.editor(), b);
    let Some(copy) = copy_of(cx.editor(), b) else {
        return Ok(Value::Nil);
    };
    let (bar, row) = copy.text.shared().with_backend(|vt| {
        let bar = vt.scrollbar();
        let row = copy
            .model
            .head(vt)
            .map_or_else(|| clamp_row(bar.offset), |p| p.row);
        (bar, row)
    });
    refresh_window(cx, b, &bar, row);
    // The other cursors' rows too: a command runs at each of them.
    project(cx.editor(), b);
    read_rows_of(cx, b, false);
    match args.get(1) {
        Some(Value::Str(name)) if &**name == "search.forward" => text::fill(cx, b, Some(row), true),
        Some(Value::Str(name)) if &**name == "search.backward" => text::fill(cx, b, Some(row), false),
        Some(Value::Str(name)) if &**name == "search.lines" => text::fill(cx, b, None, false),
        _ => {}
    }
    Ok(Value::Nil)
}

/// Run before delivery of events queued by the command.
struct AfterCommand;

impl PostInvocationHook for AfterCommand {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        if !active(cx.editor(), inv.buffer) {
            return;
        }
        follow_window(cx.editor(), inv.buffer, Some(inv.view));
        let ed = cx.editor();
        ed.flush(inv.buffer);
        // A picker can temporarily hide the bottom row. Revealing an unchanged point there
        // would scroll a pinned viewport just as the command reads it.
        if let Some(copy) = copy_of(ed, inv.buffer)
            && shown_view(ed, inv.buffer, copy.view).is_none_or(|view| copy.changed(&ed.views[view]))
        {
            settle(cx, inv.buffer, Why::User);
        }
        if copy_of(cx.editor(), inv.buffer).is_some_and(|copy| copy.model.unread_heads()) {
            read_rows_of(cx, inv.buffer, false);
        }
    }
}

/// For changes that bypassed `TextHook`, project again to avoid adopting mapped positions.
fn text_event(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let version = ed.buffers.get(b).map(|buffer| buffer.version());
    if copy_of(ed, b).is_some_and(|c| Some(c.model.version()) != version) {
        project(ed, b);
        present(cx.editor(), b, Why::Output);
    }
    Ok(Value::Nil)
}

fn killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = args.first().and_then(Value::as_buffer) {
        forget(cx, b);
    }
    Ok(Value::Nil)
}

/// Snapshot text, ranges and wrap information together so later output cannot change the copy.
struct Regions {
    base: Text,
    ranges: Vec<(Shown, Shown)>,
    primary: Option<(Shown, Shown)>,
    rect: bool,
    rows: RowsRead,
}

impl Regions {
    /// A send requests the primary region. Never execute commands at other cursors.
    fn for_send(mut self) -> Self {
        if !self.rect {
            self.ranges
                .retain(|&(from, to)| self.primary == Some((from, to)) || self.primary == Some((to, from)));
        }
        self
    }

    fn len(&self) -> usize {
        self.ranges.iter().map(|(from, to)| to.pos - from.pos).sum()
    }

    /// Generic copy needs one part per mark so yank can distribute them across cursors.
    fn entry(&self, cancel: &CancelToken) -> Result<KillEntry, CmdError> {
        Ok(KillEntry {
            parts: self.parts(cancel)?,
            spans: None,
            rect: self.rect,
        })
    }

    /// Restore selected blanks trimmed before soft wraps when joining rows.
    fn parts(&self, cancel: &CancelToken) -> Result<SmallVec<[Arc<str>; 1]>, CmdError> {
        self.ranges
            .iter()
            .map(|(from, to)| self.part(from, to, cancel))
            .collect()
    }

    fn part(&self, from: &Shown, to: &Shown, cancel: &CancelToken) -> Result<Arc<str>, CmdError> {
        let base = &self.base;
        let (first, last) = (base.line_of(from.pos), base.line_of(to.pos));
        let mut out = String::new();
        for line in first..=last {
            cancel.check()?;
            let text = base.line_range(line);
            let bytes = text.start.max(from.pos)..text.end.min(to.pos);
            if !bytes.is_empty() {
                out.push_str(&base.slice(bytes).to_cow());
            }
            match self.rows.blanks(base, line) {
                Some(blanks) => {
                    let before = if line == first { from.blanks } else { 0 };
                    let end = if line == last {
                        blanks.min(to.blanks)
                    } else {
                        blanks
                    };
                    out.extend(std::iter::repeat_n(' ', end.saturating_sub(before) as usize));
                }
                None if line < last => out.push('\n'),
                None => {}
            }
        }
        Ok(Arc::from(out))
    }
}

/// Terminal copy and send use only selected cells. Crossing just a soft wrap selects none.
fn selected_cells(mut entry: KillEntry) -> Option<KillEntry> {
    if !entry.rect {
        entry.parts.retain(|part| !part.is_empty());
    }
    (!entry.parts.is_empty()).then_some(entry)
}

fn ranges_of(model: &Model, base: &Text) -> Vec<(Shown, Shown)> {
    if !model.rect() {
        return model.shown_regions();
    }
    let at = |pos| Shown {
        pos,
        ..Shown::default()
    };
    model
        .primary_region()
        .map(|(mark, head)| rect::ranges(base, mark.pos, head.pos, TAB))
        .unwrap_or_default()
        .into_iter()
        .map(|row| (at(row.start), at(row.end)))
        .collect()
}

enum Found {
    Nothing,
    Regions(Regions, TrackedRegions),
    Unread(Arc<TermText>, Range<u64>),
}

fn primary_range(model: &Model) -> Option<Range<Pos>> {
    let (mark, head) = model.primary_region()?;
    model
        .region_active()
        .then_some(mark.pos.min(head.pos)..mark.pos.max(head.pos))
}

/// Match the original pins across reads. Pruning or a selection write can invalidate the copy.
fn find_regions(
    cx: &mut Cx<'_>,
    b: BufferId,
    view: ViewId,
    requested: Option<&Range<Pos>>,
    started: &mut Option<TrackedRegions>,
) -> Result<Found, CmdError> {
    on_current_engine(cx, b);
    let first = started.is_none();
    // A preview leaves the original selection in last_sels. Never follow another
    // window showing the same terminal, or reclaim its pins after a wait.
    if first && shown_view(cx.editor(), b, view).is_some() {
        follow_window(cx.editor(), b, Some(view));
    }
    if copy_of(cx.editor(), b).is_some_and(|copy| copy.view != view) {
        return Err(CmdError::Cancelled);
    }
    sync(cx.editor(), b);
    let changed = || CmdError::user("Nothing was copied: the region changed while its text was read");
    let Some(copy) = copy_mut(cx.editor(), b) else {
        return if first { Ok(Found::Nothing) } else { Err(changed()) };
    };
    if first && requested.is_some() && primary_range(&copy.model).as_ref() != requested {
        return Err(CmdError::Cancelled);
    }
    let text = Arc::clone(&copy.text);
    let (tracked, rows) = text.shared().with_backend(|vt| copy.model.regions(vt));
    let started = started.get_or_insert_with(|| tracked.clone());
    if *started != tracked {
        return Err(changed());
    }
    let Some(rows) = rows else {
        return Ok(Found::Nothing);
    };
    // Refreshing again could discard the worker's read and restart the copy.
    let read = !first || text::refresh(cx, b, &Want::Rows(rows), CHUNK);
    let ed = cx.editor();
    project(ed, b);
    let base = buffer_text(ed, b);
    let Some(copy) = copy_mut(ed, b) else {
        return Err(changed());
    };
    // Recheck the pins because rows can be pruned during the read.
    let (tracked, rows) = text.with_look(&base, |vt, look, _| {
        let (tracked, rows) = copy.model.regions(vt);
        (tracked, rows.map(|rows| look.virtual_rows(rows)))
    });
    if *started != tracked {
        return Err(changed());
    }
    if read && let Some(regions) = snapshot(copy, base) {
        return Ok(if regions.ranges.is_empty() {
            Found::Nothing
        } else {
            Found::Regions(regions, tracked)
        });
    }
    Ok(rows.map_or(Found::Nothing, |rows| Found::Unread(text, rows)))
}

fn snapshot(copy: &Copy, base: Text) -> Option<Regions> {
    if !copy.model.regions_exact() {
        return None;
    }
    let ranges = ranges_of(&copy.model, &base);
    let rows = copy.text.rows_read(&base, lines_of(&base, &ranges))?;
    Some(Regions {
        base,
        ranges,
        primary: copy.model.primary_region(),
        rect: copy.model.rect(),
        rows,
    })
}

fn lines_of(text: &Text, ranges: &[(Shown, Shown)]) -> Range<u32> {
    let last = ranges.iter().map(|(_, to)| to.pos).max();
    match (ranges.first(), last) {
        (Some((first, _)), Some(last)) => text.line_of(first.pos)..text.line_of(last) + 1,
        _ => 0..0,
    }
}

/// Read through the last selected row, following the same cells through a reflow.
async fn read_regions(
    core: &AsyncCx,
    b: BufferId,
    view: ViewId,
    requested: Option<&Range<Pos>>,
    mouse_copy: Option<u64>,
    cancel: &CancelToken,
) -> Result<Option<(Regions, TrackedRegions)>, CmdError> {
    let shared = core
        .read(|r| manager::terminal(r.editor(), b))?
        .ok_or_else(manager::not_terminal)?;
    // Live can temporarily cover the sending buffer with a preview.
    let showing = core.read(|r| r.editor().views.get(view).map(|v| v.buffer))?;
    let current = |ed: &Editor| {
        cancel.check()?;
        if ed.views.get(view).is_some_and(|v| Some(v.buffer) == showing)
            && manager::buffer_of(ed, &shared) == Some(b)
            && mouse_copy.is_none_or(|id| crate::mouse::current_copy(ed, id))
        {
            Ok(())
        } else {
            Err(CmdError::Cancelled)
        }
    };
    let mut started = None;
    let mut reads = 0;
    loop {
        let found = core.update(|cx| {
            current(cx.editor())?;
            find_regions(cx, b, view, requested, &mut started)
        })??;
        match found {
            Found::Nothing => return Ok(None),
            Found::Regions(regions, tracked) => return Ok(Some((regions, tracked))),
            Found::Unread(..) if reads == COPY_READS => {
                return Err(CmdError::user(
                    "Nothing was copied: the terminal changed faster than its text could be read",
                ));
            }
            Found::Unread(text, rows) => {
                reads += 1;
                match text::read_cancellable(core, b, &text, vec![rows], cancel).await {
                    // The next pass detects missing rows.
                    Ok(()) | Err(CmdError::User(_)) => {}
                    Err(err) => return Err(err),
                }
            }
        }
    }
}

/// Prepare the selection for synchronous readers that gather context after choosing a recipient.
pub async fn prepare_selection(core: &AsyncCx, b: BufferId, view: ViewId, cancel: &CancelToken) -> CmdResult {
    let selected = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        copy_of(ed, b)?;
        let sels = selections(ed, b, view)?;
        ned_core::select::ops::active_region(sels, sels.primary())
    })?;
    if let Some(range) = selected {
        read_regions(core, b, view, Some(&range), None, cancel)
            .await?
            .ok_or(CmdError::Cancelled)?;
    }
    Ok(())
}

/// Read only a fully materialized selection, never placeholders or a different region.
pub fn prepared_selection(ed: &Editor, b: BufferId, range: Range<Pos>) -> Result<String, CmdError> {
    let copy = copy_of(ed, b).ok_or(CmdError::Cancelled)?;
    if primary_range(&copy.model) != Some(range) {
        return Err(CmdError::Cancelled);
    }
    let buffer = ed.buffers.get(b).ok_or(CmdError::Cancelled)?;
    if copy.model.version() != buffer.version() {
        return Err(CmdError::Cancelled);
    }
    let regions = snapshot(copy, buffer.text().clone()).ok_or(CmdError::Cancelled)?;
    let entry =
        selected_cells(regions.for_send().entry(&CancelToken::never())?).ok_or(CmdError::Cancelled)?;
    Ok(entry.joined().to_string())
}

async fn extract_entry(
    core: &AsyncCx,
    b: BufferId,
    view: ViewId,
    (regions, tracked): (Regions, TrackedRegions),
    mouse_copy: Option<u64>,
    cancel: &CancelToken,
) -> Result<KillEntry, CmdError> {
    if regions.len() <= PASTE_ON_POOL {
        return regions.entry(cancel);
    }
    let identity = |ed: &mut Editor| {
        ed.flush(b);
        let shown = ed.views.get(view)?.buffer;
        let generation = selections(ed, b, view)?.generation();
        Some((shown, generation, manager::terminal(ed, b)?.job()))
    };
    let before = core
        .update(|cx| identity(cx.editor()))?
        .ok_or(CmdError::Cancelled)?;
    let entry = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |tok| regions.entry(tok))
        .await??;
    core.update(|cx| {
        let ed = cx.editor();
        cancel.check()?;
        if identity(ed) != Some(before)
            || copy_of(ed, b).is_none_or(|copy| copy.view != view)
            || mouse_copy.is_some_and(|id| !crate::mouse::current_copy(ed, id))
        {
            return Err(CmdError::Cancelled);
        }
        // Output maps the selection set even for edits below it. Compare the pins
        // after adopting any explicit selection changes, just as during history I/O.
        sync(ed, b);
        let copy = copy_mut(ed, b).ok_or(CmdError::Cancelled)?;
        let text = Arc::clone(&copy.text);
        if text.shared().with_backend(|vt| copy.model.regions(vt).0) != tracked {
            return Err(CmdError::Cancelled);
        }
        Ok(entry)
    })?
}

/// A soft wrap is never a command separator.
pub async fn selection_text(
    core: &AsyncCx,
    b: BufferId,
    view: ViewId,
    region: Option<Range<Pos>>,
    cancel: &CancelToken,
) -> Result<String, CmdError> {
    let empty = || CmdError::user("Nothing to send");
    let mut line = None;
    let plain = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        cancel.check()?;
        if region.is_none()
            && let Some(text) = copy_text(ed, b)
        {
            shown_view(ed, b, view).ok_or_else(empty)?;
            let seq = text.shared().content_seq();
            on_current_engine(cx, b);
            follow_window(cx.editor(), b, Some(view));
            sync(cx.editor(), b);
            let copy = copy_of(cx.editor(), b).ok_or(CmdError::Cancelled)?;
            if !Arc::ptr_eq(&text, &copy.text) {
                return Err(CmdError::Cancelled);
            }
            let pin = copy.model.head_pin().ok_or_else(empty)?;
            line = Some((Arc::clone(text.shared()), seq, pin));
            return Ok(None);
        }
        if region.is_some() && manager::terminal(ed, b).is_some() {
            let sels = selections(ed, b, view).ok_or_else(empty)?;
            if ned_core::select::ops::active_region(sels, sels.primary()) != region {
                return Err(CmdError::Cancelled);
            }
            return Ok(None);
        }
        if let Some(range) = &region
            && let Some(sels) = selections(ed, b, view).filter(|sels| sels.rect)
        {
            if ned_core::select::ops::active_region(sels, sels.primary()) != region {
                return Err(CmdError::Cancelled);
            }
            // Live can preview the recipient over the view that held the rectangle.
            let text = ed.buffers.get(b).ok_or_else(empty)?.text();
            let tab = ned_core::option::opt(ed, ned_core::option::TAB_WIDTH, b, view);
            let rows = rect::copy_rows(text, range.start, range.end, tab, cancel)?;
            return Ok(Some(rows.join("\n")));
        }
        let text = ed.buffers.get(b).ok_or_else(empty)?.text();
        let range = match region.clone() {
            Some(range) => range,
            None => {
                let head = ed
                    .views
                    .get(view)
                    .filter(|v| v.buffer == b)
                    .ok_or_else(empty)?
                    .sels
                    .primary()
                    .head;
                text.line_range(text.line_of(head))
            }
        };
        if let Some(source) = kill::copy_range(ed, b, range.clone()) {
            return Ok(Some(source));
        }
        Ok(Some(text.get_slice(range).ok_or_else(empty)?.to_string()))
    })??;
    if let Some(text) = plain {
        return Ok(text);
    }
    if let Some((shared, seq, pin)) = line {
        let text = crate::api::capture_line(core, Arc::clone(&shared), seq, pin, cancel).await?;
        return core.update(|cx| {
            cancel.check()?;
            let ed = cx.editor();
            sync(ed, b);
            if manager::buffer_of(ed, &shared) != Some(b)
                || point_track(ed, b, view).0.and_then(Model::head_pin) != Some(pin)
            {
                return Err(CmdError::Cancelled);
            }
            Ok(text)
        })?;
    }
    let (regions, tracked) = read_regions(core, b, view, region.as_ref(), None, cancel)
        .await?
        .ok_or_else(empty)?;
    let entry = extract_entry(core, b, view, (regions.for_send(), tracked), None, cancel).await?;
    let entry = selected_cells(entry).ok_or_else(empty)?;
    Ok(entry.joined().to_string())
}

pub(crate) async fn copy_regions(
    core: &AsyncCx,
    b: BufferId,
    view: ViewId,
    mouse_copy: Option<u64>,
    cancel: &CancelToken,
) -> Result<bool, CmdError> {
    if !core.read(|r| shown_view(r.editor(), b, view).is_some())? {
        return Err(CmdError::Cancelled);
    }
    let Some(regions) = read_regions(core, b, view, None, mouse_copy, cancel).await? else {
        return Ok(false);
    };
    let entry = extract_entry(core, b, view, regions, mouse_copy, cancel).await?;
    let Some(entry) = selected_cells(entry) else {
        return Ok(false);
    };
    core.update(|cx| {
        let joined = mouse_copy.map(|_| entry.joined());
        cancel.check()?;
        kill::kill_new(cx, entry);
        if let Some(joined) = joined {
            clipboard::write_selection(cx, ClipSelection::Primary, joined, WriteOpts::default());
        } else if manager::entry(cx.editor(), b).is_some_and(crate::lifecycle::program_running) {
            let ed = cx.editor();
            let previous = ed
                .buffers
                .get(b)
                .map(|buf| state::keys_of(ed, buf.modal.previous));
            let next = if previous == Some(TermState::Passthrough) {
                let owner = copy_of(ed, b).and_then(|copy| copy.automatic_owner);
                owner.map_or(TermState::Passthrough, |pid| {
                    profiles::resume_automatic(ed, b, pid)
                })
            } else {
                TermState::Char
            };
            state::set(cx, b, next)?;
        }
        Ok(true)
    })?
}

fn copy_region(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if !copy_regions(&core, inv.buffer, inv.view, None, &inv.cancel).await? {
            return Err(CmdError::user("No region to copy"));
        }
        Ok(())
    })
}

async fn search(core: AsyncCx, inv: Invocation, forward: bool) -> CmdResult {
    let row = core.update(|cx| head_row(cx.editor(), inv.buffer))?;
    if let Some(row) = row {
        text::read_towards(&core, inv.buffer, row, forward, SEARCH_WAIT).await?;
    }
    let name = if forward {
        "search.forward"
    } else {
        "search.backward"
    };
    let id = core
        .read(|r| r.editor().reg.commands.id(name))?
        .ok_or_else(|| CmdError::user(format!("{name} is not available")))?;
    run_nested(&core, &inv, id, inv.origin, None).await
}

fn head_row(ed: &Editor, b: BufferId) -> Option<u32> {
    let copy = copy_of(ed, b)?;
    let head = copy.text.shared().with_backend(|vt| copy.model.head(vt))?;
    Some(head.row)
}

fn search_forward(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(search(core, inv, true))
}

fn search_backward(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(search(core, inv, false))
}

fn copy_escape(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    if let Some(v) = ed.views.get_mut(inv.view) {
        if v.sels.len() > 1 {
            ned_core::select::ops::keep_primary(&mut v.sels);
            return Ok(());
        }
        if v.sels.region.is_active() {
            v.sels.set_region(RegionState::Inactive);
            return Ok(());
        }
    }
    state::set(cx, inv.buffer, TermState::Char)
}

fn space_move(s: &mut SelCx<'_, '_>, forward: bool) -> CmdResult {
    let b = s.buffer();
    let ed = s.cx().editor();
    let text = buffer_text(ed, b);
    let source = text::current(ed, b).ok_or_else(manager::not_terminal)?;
    let mut at = text.floor_char_boundary(s.selection().head.min(text.len()));
    let rope = text.rope();
    let mut chars = rope.chars_at(rope.byte_to_char(at));
    // Forward skips a word then whitespace. Backward skips whitespace then a word.
    let mut second = false;
    while let Some(c) = if forward { chars.next() } else { chars.prev() } {
        let len = c.len_utf8();
        let next = if forward { at + len } else { at - len };
        if c == '\n' {
            let line = text.line_of(at.min(next));
            let rows = source.rows_read(&text, line..line + 1);
            if rows.and_then(|rows| rows.blanks(&text, line)) == Some(0) {
                at = next;
                continue;
            }
        }
        if c.is_whitespace() == forward {
            second = true;
        } else if second {
            break;
        }
        at = next;
    }
    s.set_head(at);
    Ok(())
}

/// The copy state's hooks run the state's own view-source update, then copy mode's hook.
fn chained(first: Option<Callback>, then: fn(&mut Cx<'_>, BufferId)) -> Callback {
    Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, args: &[Value]| {
        if let Some(first) = &first {
            cx.fire(first, args.to_vec(), None);
        }
        if let Some(b) = args.first().and_then(Value::as_buffer) {
            then(cx, b);
        }
        Ok(Value::Nil)
    }))
}

/// Redefining the state preserves its ID, keymap and layers.
fn hook_state(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let ed = reg.editor();
    let mut def = modal::state::named(ed, COPY)
        .and_then(|id| ed.reg.states.get(id).cloned())
        .ok_or_else(|| RegisterError::Invalid(Arc::from("copy mode needs the copy state")))?;
    def.on_enter = Some(chained(def.on_enter.take(), entered));
    def.on_exit = Some(chained(def.on_exit.take(), left));
    modal::state::register(reg, def)?;
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.extension(Copies::default());
    reg.extension(ned_core::term::TerminalText {
        copy: |core, b, view, cancel| {
            Box::pin(async move {
                let Some(regions) = read_regions(core, b, view, None, None, cancel).await? else {
                    return Ok(None);
                };
                extract_entry(core, b, view, regions, None, cancel)
                    .await
                    .map(Some)
            })
        },
        paste: |core, inv| paste(core, inv, Paste::ClipboardOrKill),
        region: |ed, b, range| prepared_selection(ed, b, range).ok(),
    });
    hook_state(reg)?;
    text::on_terminals(reg, EventKind::ViewBufferChanged, false, |cx, args| {
        if let Some(b) = args.first().and_then(Value::as_buffer) {
            ensure_copy(cx, b);
        }
        Ok(Value::Nil)
    });
    text::on_terminals(reg, EventKind::CommandPre, false, before_command);
    reg.post_invocation(Rc::new(AfterCommand));
    reg.external_apply(Rc::new(TextHook));
    reg.background("terminal.copy_outside", outside_changes);
    text::on_terminals(reg, EventKind::BufferChanged, false, text_event);
    text::on_terminals(reg, EventKind::BufferKilled, true, killed);
    let commands = [
        CommandDef::at(
            StaticPlace::States(&[state::COPY_MAP]),
            "terminal.copy_region",
            "In a terminal's copy state (`terminal.copy_mode`): copy the region to the kill ring and the \
             clipboard, then type into the terminal again.",
            Handler::Async(copy_region),
        ),
        CommandDef::at(
            StaticPlace::States(&[state::COPY_MAP]),
            "terminal.paste_kill",
            "In a terminal's copy state (`terminal.copy_mode`): paste the newest kill into the terminal's \
             program, then type into it again. It also pastes in typing and passthrough states.",
            Handler::Async(|core, inv, _| paste(core, inv, Paste::Kill)),
        ),
        CommandDef::at(
            StaticPlace::States(&[state::COPY_MAP]),
            "terminal.search_forward",
            "In a terminal's copy state (`terminal.copy_mode`): search forward through the terminal's \
             history, read from point on first.",
            Handler::Async(search_forward),
        ),
        CommandDef::at(
            StaticPlace::States(&[state::COPY_MAP]),
            "terminal.search_backward",
            "In a terminal's copy state (`terminal.copy_mode`): search backward through the terminal's \
             history, read from point back first.",
            Handler::Async(search_backward),
        ),
        CommandDef::at(
            StaticPlace::States(&[state::COPY_MAP]),
            "terminal.copy_escape",
            "In a terminal's copy state (`terminal.copy_mode`): drop the other cursors, else the region, \
             else leave copy state.",
            Handler::Sync(copy_escape),
        ),
        CommandDef::at(
            StaticPlace::States(&[state::COPY_MAP]),
            "terminal.space_word_forward",
            "In a terminal's copy state (`terminal.copy_mode`): move to the start of the next \
             space-delimited word.",
            Handler::Each(|s, _| space_move(s, true)),
        ),
        CommandDef::at(
            StaticPlace::States(&[state::COPY_MAP]),
            "terminal.space_word_backward",
            "In a terminal's copy state (`terminal.copy_mode`): move to the start of the previous \
             space-delimited word.",
            Handler::Each(|s, _| space_move(s, false)),
        ),
    ];
    for def in commands {
        reg.command(def)?;
    }
    Ok(())
}
