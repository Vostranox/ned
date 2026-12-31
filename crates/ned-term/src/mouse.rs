// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Route terminal pointer events before the window model handles them.
//! Only cell lookups take the engine lock. Motion reports to programs must stay lock-free.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, SubId, ViewId};
use ned_core::clipboard;
use ned_core::command::dispatch::{PointerSink, ResolvedCall};
use ned_core::event::bus::{Scope, SubOptions, Subscription, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::list::Visit;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Handle, Value};
use ned_core::view::pointer::wheel_rows;
use ned_core::{CmdError, Cx, Editor};
use ned_display::{ClipSelection, HitArea, HitTarget, InputEvent, Mods, MouseButton, PointerKind, TermState};
use ned_vt::mouse::wheel_route;
use ned_vt::{
    Backend, MouseAction, MouseEncoder, MouseEncoding, ScreenPoint, TermSize, TerminalBackend, VtMods,
    VtMouse, WheelRoute,
};
use tokio::sync::oneshot;

use crate::copy::{self, Spot};
use crate::links::{self, LinkAt};
use crate::manager::{self, TermInput, Writes};
use crate::record::TerminalShared;
use crate::text::{self, COLUMNS, TermText, clamp_row};
use crate::{osc133, profiles, state};

/// The cursor keys one row of wheel sends to a program on the alternate screen with `?1007`.
const KEYS_PER_ROW: usize = 3;

/// The word separators from the tmux configuration and herdr, besides whitespace.
const SEPARATORS: &str = "!\"#$%&'()*+,-./:;<=>?@[\\]^`{|}~";

#[derive(Default)]
struct MouseState {
    drag: Option<Drag>,
    /// Incremented for each press or drag that invalidates an output lookup.
    gesture: u64,
    /// A released selection still being read. Middle clicks wait for its primary write.
    pending: Option<PendingCopy>,
    wheel: HashMap<ViewId, (ned_base::JobId, WheelRoute, f32)>,
    /// The state to restore at the live screen.
    wheeled: HashMap<BufferId, (TermState, Option<u32>)>,
    /// The program that received each press, even if the pointer has since left its grid.
    buttons: HashMap<MouseButton, (BufferId, ned_base::JobId)>,
}

struct PendingCopy {
    drag: Drag,
    pastes: Vec<oneshot::Sender<()>>,
}

impl MouseState {
    fn steps(&mut self, view: ViewId, job: ned_base::JobId, route: WheelRoute, rows: f32) -> isize {
        let fraction = self
            .wheel
            .get(&view)
            .filter(|(last_job, last, _)| *last_job == job && *last == route)
            .map_or(0.0, |(_, _, fraction)| *fraction);
        let total = fraction + rows;
        let whole = total.trunc();
        self.wheel.insert(view, (job, route, total - whole));
        whole as isize
    }
}

#[derive(Clone, Copy, Debug)]
struct Drag {
    gesture: u64,
    job: ned_base::JobId,
    buffer: BufferId,
    view: ViewId,
    from: Spot,
    last: ScreenPoint,
    moved: bool,
    /// The press selected a word, a line or a command's output.
    selected: bool,
    /// The starting cell can no longer be located. Do not copy this drag.
    lost: bool,
    from_char: bool,
    /// Shift cannot turn an already reported press into a selection drag.
    reported: bool,
}

#[derive(Clone, Copy, Debug)]
struct Pointer {
    /// Pixels from the grid's left and top edges and cell dimensions in the hovered view.
    px: (u32, u32),
    cell_size: (u16, u16),
    row: u32,
    col: u16,
}

impl Pointer {
    fn from_target(target: HitTarget) -> Option<Self> {
        let HitTarget::Cell { col, px, cell } = target else {
            return None;
        };
        Some(Self {
            px,
            cell_size: cell,
            row: px.1 / u32::from(cell.1.max(1)),
            col,
        })
    }

    /// The focused view sizes the PTY. Preserve the hovered cell and the
    /// pointer's fractional offset within it when the two views differ.
    fn event(
        &self,
        size: TermSize,
        action: MouseAction,
        button: Option<ned_vt::MouseButton>,
        mods: Mods,
    ) -> VtMouse {
        let scale = |index: u32, pixel: u32, source: u16, dest: u32, limit: u32| {
            let source = u32::from(source.max(1));
            let offset = pixel % source * dest / source;
            (index * dest + offset).min(limit.saturating_sub(1)) as f32
        };
        VtMouse {
            action,
            button,
            mods: VtMods::from_bits_truncate(mods.bits()),
            x: scale(
                u32::from(self.col),
                self.px.0,
                self.cell_size.0,
                size.cell_width,
                size.width_px(),
            ),
            y: scale(
                self.row,
                self.px.1,
                self.cell_size.1,
                size.cell_height,
                size.height_px(),
            ),
        }
    }

    /// A smaller view may size the PTY. Below its grid, clamp drags to the last row and ignore presses.
    fn on_screen(&self, vt: &Backend) -> (ScreenPoint, bool) {
        let bar = vt.scrollbar();
        let row = u64::from(self.row);
        let cell = ScreenPoint {
            row: clamp_row(bar.offset + row.min(bar.len.saturating_sub(1))),
            // The program's grid may not have the shown size yet.
            col: self.col.min(vt.size().cols.saturating_sub(1)),
        };
        (cell, row < bar.len)
    }

    /// Read the cell and row layout under one lock so output cannot move the rows between reads.
    fn locate(&self, ed: &mut Editor, b: BufferId) -> Option<(Arc<TermText>, Spot, bool)> {
        let text = text::current(ed, b)?;
        let base = text::flushed_buffer(ed, b)?.text();
        let (spot, inside) = text.with_look(base, |vt, look, _| {
            let (cell, inside) = self.on_screen(vt);
            let layout = look.row_layout();
            (Spot { cell, layout }, inside)
        });
        Some((text, spot, inside))
    }

    fn drag_spot(&self, ed: &mut Editor, b: BufferId) -> Option<Spot> {
        self.locate(ed, b).map(|(_, spot, _)| spot)
    }

    fn press_spot(&self, ed: &mut Editor, b: BufferId) -> Option<(Arc<TermText>, Spot)> {
        self.locate(ed, b)
            .and_then(|(text, spot, inside)| inside.then_some((text, spot)))
    }
}

struct TermPointer {
    inner: Option<Rc<dyn PointerSink>>,
}

impl PointerSink for TermPointer {
    fn pointer(&self, cx: &mut Cx<'_>, ev: &InputEvent) -> Option<ResolvedCall> {
        if terminal_event(cx, ev, self.inner.as_deref()) {
            return None;
        }
        self.inner.as_ref()?.pointer(cx, ev)
    }
}

fn terminal_of(ed: &Editor, view: ViewId) -> Option<(BufferId, Arc<TerminalShared>)> {
    let b = ed.views.get(view)?.buffer;
    Some((b, manager::terminal(ed, b)?))
}

/// The window model still needs grid events to clear hover, select the window and finish drags.
fn terminal_event(cx: &mut Cx<'_>, ev: &InputEvent, inner: Option<&dyn PointerSink>) -> bool {
    match ev {
        InputEvent::Pointer {
            kind: PointerKind::Leave,
            ..
        } => {
            // Focus loss can send a leave without a release for held buttons.
            for (button, owner) in std::mem::take(&mut state_of(cx.editor()).buttons) {
                forget_button(cx.editor(), button, owner);
            }
            released(cx, None);
            false
        }
        InputEvent::Pointer {
            kind,
            hit: Some(hit),
            mods,
            ..
        } if hit.area == HitArea::Terminal => {
            let Some(view) = hit.view else {
                return false;
            };
            let Some((b, shared)) = terminal_of(cx.editor(), view) else {
                return false;
            };
            let Some(at) = Pointer::from_target(hit.target) else {
                return false;
            };
            if let Some(inner) = inner {
                // A terminal's grid binds no mouse command.
                let _ = inner.pointer(cx, ev);
            }
            pointer(cx, view, b, &shared, *kind, at, *mods);
            true
        }
        InputEvent::Pointer {
            kind: PointerKind::Release { button },
            ..
        } => {
            if let Some(owner) = state_of(cx.editor()).buttons.remove(button) {
                forget_button(cx.editor(), *button, owner);
            }
            *button == MouseButton::Left && released(cx, None)
        }
        InputEvent::Wheel {
            view: Some(view),
            target,
            rows,
            discrete,
            mods,
            ..
        } => {
            let Some((b, shared)) = terminal_of(cx.editor(), *view) else {
                return false;
            };
            wheel(cx, *view, b, &shared, *target, (*rows, *discrete), *mods);
            true
        }
        _ => false,
    }
}

fn pointer(
    cx: &mut Cx<'_>,
    view: ViewId,
    b: BufferId,
    shared: &Arc<TerminalShared>,
    kind: PointerKind,
    at: Pointer,
    mods: Mods,
) {
    let reports = shared.modes().load().mouse_reporting() && !mods.contains(Mods::SHIFT);
    match kind {
        PointerKind::Press { button, clicks } => {
            let mouse = state_of(cx.editor());
            mouse.gesture = mouse.gesture.wrapping_add(1);
            if button == MouseButton::Left {
                mouse.drag = None;
            }
            if reports {
                let owner = (b, shared.job());
                // Another window may have received the previous release.
                if let Some(displaced) = mouse.buttons.insert(button, owner).filter(|o| *o != owner) {
                    forget_button(cx.editor(), button, displaced);
                }
                report(cx, b, shared, MouseAction::Press, Some(button), at, mods);
                if button == MouseButton::Left
                    && let Some(at) = at.drag_spot(cx.editor(), b)
                {
                    start_drag(cx, b, view, at, true);
                }
                return;
            }
            match button {
                MouseButton::Left if mods.contains(Mods::CTRL) => open_link(cx, b, view, at),
                MouseButton::Left if mods.contains(Mods::ALT) => select_output(cx, b, view, at),
                MouseButton::Left => {
                    if let Some((_, at)) = at.press_spot(cx.editor(), b) {
                        pressed(cx, b, view, at, clicks);
                    }
                }
                MouseButton::Middle => paste_primary(cx, b),
                _ => {}
            }
        }
        PointerKind::Move => {
            let drag = state_of(cx.editor())
                .drag
                .filter(|d| d.buffer == b && d.view == view && d.job == shared.job());
            if reports || drag.is_some_and(|d| d.reported) {
                report(cx, b, shared, MouseAction::Motion, None, at, mods);
            } else if let Some(drag) = drag
                && let Some(at) = at.drag_spot(cx.editor(), b)
            {
                dragged(cx, b, drag, at);
            }
        }
        PointerKind::Release { button } => {
            if let Some(owner) = state_of(cx.editor()).buttons.remove(&button) {
                if reports && owner == (b, shared.job()) {
                    report(cx, b, shared, MouseAction::Release, Some(button), at, mods);
                } else {
                    forget_button(cx.editor(), button, owner);
                }
            }
            if button == MouseButton::Left {
                released(cx, Some((view, at, shared)));
            }
        }
        PointerKind::Leave => {}
    }
}

fn state_of(ed: &mut Editor) -> &mut MouseState {
    ed.ext.get_or_default::<MouseState>()
}

/// A release outside the program's grid or with Shift held bypasses its encoder.
fn forget_button(ed: &mut Editor, button: MouseButton, (b, job): (BufferId, ned_base::JobId)) {
    if let Some(entry) = manager::entry_mut(ed, b)
        && entry.shared.job() == job
        && let Some(encoder) = entry.mouse.as_mut()
    {
        encoder.release_button(vt_button(button));
    }
}

fn report(
    cx: &mut Cx<'_>,
    b: BufferId,
    shared: &TerminalShared,
    action: MouseAction,
    button: Option<MouseButton>,
    at: Pointer,
    mods: Mods,
) {
    let size = shared.size();
    let event = at.event(size, action, button.map(vt_button), mods);
    send_report(cx, b, shared, size, &event);
}

fn send_report(cx: &mut Cx<'_>, b: BufferId, shared: &TerminalShared, size: TermSize, event: &VtMouse) {
    let modes = shared.modes().load();
    let Some(entry) = manager::entry_mut(cx.editor(), b).filter(|e| e.shared.job() == shared.job()) else {
        return;
    };
    if entry.mouse.is_none() {
        entry.mouse = MouseEncoder::new().ok();
    }
    let mut out = Vec::new();
    let encoded = entry
        .mouse
        .as_mut()
        .is_some_and(|encoder| encoder.encode(&modes, size, event, &mut out).unwrap_or(false));
    if encoded && !out.is_empty() {
        // Ignore reports racing process exit.
        let _sent = manager::send(cx, b, TermInput::Bytes(Arc::from(out)));
    }
}

fn vt_button(button: MouseButton) -> ned_vt::MouseButton {
    match button {
        MouseButton::Left => ned_vt::MouseButton::Left,
        MouseButton::Middle => ned_vt::MouseButton::Middle,
        MouseButton::Right => ned_vt::MouseButton::Right,
        MouseButton::Back => ned_vt::MouseButton::Back,
        MouseButton::Forward => ned_vt::MouseButton::Forward,
    }
}

fn start_drag(cx: &mut Cx<'_>, b: BufferId, view: ViewId, at: Spot, reported: bool) {
    if !reported
        && let Some(older) = state_of(cx.editor())
            .pending
            .take_if(|copy| copy.drag.buffer == b)
    {
        drag_ended(cx, older.drag, None);
    }
    let from_char = manager::state(cx.editor(), b) == Some(TermState::Char);
    let Some(term) = manager::terminal(cx.editor(), b) else {
        return;
    };
    let mouse = state_of(cx.editor());
    mouse.drag = Some(Drag {
        gesture: mouse.gesture,
        job: term.job(),
        buffer: b,
        view,
        from: at,
        last: at.cell,
        moved: false,
        selected: false,
        lost: false,
        from_char,
        reported,
    });
}

fn pressed(cx: &mut Cx<'_>, b: BufferId, view: ViewId, at: Spot, clicks: u8) {
    start_drag(cx, b, view, at, false);
    if clicks >= 2 {
        if !enter_copy(cx, b) {
            return;
        }
        if let Some((start, end)) = word_or_line(cx.editor(), b, at, clicks >= 3)
            && copy::select_cells(cx, b, view, end, Some(start))
            && let Some(drag) = state_of(cx.editor()).drag.as_mut()
        {
            drag.selected = true;
        }
        return;
    }
    if copy::active(cx.editor(), b) {
        copy::select_cells(cx, b, view, at, None);
    }
}

fn select_output(cx: &mut Cx<'_>, b: BufferId, view: ViewId, pointer: Pointer) {
    let Some((text, at)) = pointer.press_spot(cx.editor(), b) else {
        return;
    };
    start_drag(cx, b, view, at, false);
    let Some(press) = state_of(cx.editor()).drag else {
        return;
    };
    cx.spawn(TaskScope::Detached, "terminal.select_output", move |core| {
        Box::pin(async move {
            let Ok(Some(bounds)) = osc133::output_off_core(&core, Arc::clone(text.shared()), at.cell).await
            else {
                return;
            };
            let _ = core.update(|cx| {
                if current_drag(cx.editor(), press)
                    && text.row_layout() == at.layout
                    && output_found(cx, press, bounds)
                {
                    copy_and_return(cx, press);
                }
            });
        })
    });
}

fn same_source(ed: &Editor, drag: Drag) -> bool {
    ed.views.get(drag.view).is_some_and(|v| v.buffer == drag.buffer)
        && manager::entry(ed, drag.buffer).is_some_and(|e| e.shared.job() == drag.job)
}

fn current_drag(ed: &Editor, drag: Drag) -> bool {
    ed.ext
        .get::<MouseState>()
        .is_some_and(|state| state.gesture == drag.gesture)
        && same_source(ed, drag)
}

pub(crate) fn current_copy(ed: &Editor, id: u64) -> bool {
    ed.ext
        .get::<MouseState>()
        .and_then(|state| state.pending.as_ref())
        .is_some_and(|copy| copy.drag.gesture == id && same_source(ed, copy.drag))
}

/// Return true to copy immediately if the release arrived during the output scan.
fn output_found(cx: &mut Cx<'_>, press: Drag, (start, end): (ScreenPoint, ScreenPoint)) -> bool {
    if !enter_copy(cx, press.buffer) {
        return false;
    }
    let after = ScreenPoint {
        row: end.row,
        col: end.col.saturating_add(1),
    };
    let spot = |cell| Spot { cell, ..press.from };
    if !copy::select_cells(cx, press.buffer, press.view, spot(after), Some(spot(start))) {
        return false;
    }
    match state_of(cx.editor()).drag.as_mut() {
        Some(drag) if drag.buffer == press.buffer && drag.from == press.from && !drag.moved => {
            drag.selected = true;
            false
        }
        _ => true,
    }
}

fn word_or_line(ed: &mut Editor, b: BufferId, at: Spot, line: bool) -> Option<(Spot, Spot)> {
    let text = text::current(ed, b)?;
    let base = text::flushed_buffer(ed, b)?.text();
    let row = text.with_look(base, |vt, look, _| {
        let same = look.row_layout() == at.layout;
        same.then(|| text::row_text(vt, at.cell.row)).flatten()
    })?;
    let range = if line {
        0..row.len()
    } else {
        let pos = row.from_line_col(0, u32::from(at.cell.col), COLUMNS);
        word_around(&row.slice(0..row.len()).to_cow(), pos)
    };
    let spot = |pos| {
        let col = row.to_line_col(pos, COLUMNS).1;
        Spot {
            cell: ScreenPoint {
                col: u16::try_from(col).unwrap_or(u16::MAX),
                ..at.cell
            },
            ..at
        }
    };
    Some((spot(range.start), spot(range.end)))
}

/// A separator is a word of its own.
fn word_around(line: &str, at: usize) -> Range<usize> {
    let separates = |c: char| c.is_whitespace() || SEPARATORS.contains(c);
    let mut at = at.min(line.len());
    while !line.is_char_boundary(at) {
        at -= 1;
    }
    if let Some(c) = line[at..].chars().next().filter(|c| separates(*c)) {
        return at..at + c.len_utf8();
    }
    let start = line[..at]
        .char_indices()
        .rev()
        .find(|(_, c)| separates(*c))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let end = line[at..].find(separates).map_or(line.len(), |i| at + i);
    start..end.max(start)
}

fn dragged(cx: &mut Cx<'_>, b: BufferId, drag: Drag, at: Spot) {
    if at.cell == drag.last {
        return;
    }
    if !enter_copy(cx, b) {
        return;
    }
    let mouse = state_of(cx.editor());
    mouse.gesture = mouse.gesture.wrapping_add(1);
    if let Some(d) = mouse.drag.as_mut() {
        d.gesture = mouse.gesture;
        d.last = at.cell;
        d.moved = true;
    }
    let selected = copy::select_cells(cx, b, drag.view, at, Some(drag.from));
    if let Some(d) = state_of(cx.editor()).drag.as_mut() {
        d.lost = !selected;
    }
}

fn released(cx: &mut Cx<'_>, at: Option<(ViewId, Pointer, &Arc<TerminalShared>)>) -> bool {
    let Some(drag) = state_of(cx.editor()).drag.take() else {
        return false;
    };
    if !current_drag(cx.editor(), drag) || drag.reported {
        return true;
    }
    let at = at
        .filter(|(view, _, shared)| *view == drag.view && shared.job() == drag.job)
        .and_then(|(_, at, _)| at.drag_spot(cx.editor(), drag.buffer));
    if !drag.moved && !drag.selected {
        if at.is_none_or(|at| at.cell != drag.from.cell) {
            state_of(cx.editor()).gesture = drag.gesture.wrapping_add(1);
        }
        return true;
    }
    let b = drag.buffer;
    let lost = match at.filter(|_| drag.moved) {
        Some(at) => !copy::select_cells(cx, b, drag.view, at, Some(drag.from)),
        None => drag.lost,
    };
    if lost && copy::active(cx.editor(), b) {
        let err =
            CmdError::user("Nothing was copied: the text where the drag started cannot be found any more");
        drag_ended(cx, drag, Some(&err));
        return true;
    }
    copy_and_return(cx, drag);
    true
}

/// Reserve the selection before another pointer event can ask for it in this input batch.
fn copy_and_return(cx: &mut Cx<'_>, drag: Drag) {
    let pending = PendingCopy {
        drag,
        pastes: Vec::new(),
    };
    if let Some(older) = state_of(cx.editor()).pending.replace(pending) {
        drag_ended(cx, older.drag, None);
    }
    cx.spawn(TaskScope::Detached, "terminal.copy_selection", move |core| {
        Box::pin(async move {
            let copied = copy::copy_regions(
                &core,
                drag.buffer,
                drag.view,
                Some(drag.gesture),
                &ned_base::CancelToken::detached(),
            )
            .await;
            let _ = core.update(|cx| {
                let Some(copy) = state_of(cx.editor())
                    .pending
                    .take_if(|copy| copy.drag.gesture == drag.gesture)
                else {
                    return;
                };
                match copied {
                    Ok(true) => {
                        for paste in copy.pastes {
                            let _ = paste.send(());
                        }
                    }
                    Ok(false) | Err(CmdError::Cancelled) => {}
                    Err(err) => return drag_ended(cx, drag, Some(&err)),
                }
                drag_ended(cx, drag, None);
            });
        })
    });
}

fn drag_ended(cx: &mut Cx<'_>, drag: Drag, err: Option<&CmdError>) {
    if !same_source(cx.editor(), drag) {
        return;
    }
    if let Some(err) = err {
        cx.editor().report_error("terminal.copy_selection", err);
    }
    if drag.from_char && copy::active(cx.editor(), drag.buffer) {
        // The terminal may have exited meanwhile; it then stays in copy state.
        let _ = state::set(cx, drag.buffer, TermState::Char);
    }
}

fn enter_copy(cx: &mut Cx<'_>, b: BufferId) -> bool {
    if copy::active(cx.editor(), b) {
        return true;
    }
    state::set(cx, b, TermState::Copy).is_ok() && copy::active(cx.editor(), b)
}

fn open_link(cx: &mut Cx<'_>, b: BufferId, view: ViewId, pointer: Pointer) {
    let Some((text, at)) = pointer.press_spot(cx.editor(), b) else {
        return;
    };
    cx.spawn(TaskScope::Detached, "terminal.open_link", move |core| {
        Box::pin(async move {
            if core.read(|r| manager::buffer_of(r.editor(), text.shared())).ok() != Some(Some(b)) {
                return;
            }
            let opened = match links::opening(&core, b, LinkAt::Cell(view, at.cell, at.layout)).await {
                Ok(Some(opening)) => opening.run(&core, b, Visit::Here).await,
                Ok(None) => return,
                Err(err) => Err(err),
            };
            if let Err(err) = opened {
                // Reporting can fail if the editor is already borrowed.
                let _reported = core.update(|cx| cx.editor().report_error("terminal.open_link", &err));
            }
        })
    });
}

/// Reserve the paste before awaiting the primary selection so later typing follows it.
fn paste_primary(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Ok(turn) = manager::live(ed, b).and_then(|_| Writes::queue(ed, b)) else {
        return;
    };
    let pending = state_of(ed).pending.as_mut().map(|copy| {
        let (ready, wait) = oneshot::channel();
        copy.pastes.push(ready);
        wait
    });
    turn.send(cx, "terminal.paste_primary", move |core| async move {
        if let Some(wait) = pending {
            wait.await.ok()?;
        }
        let text = clipboard::read_text(&core, ClipSelection::Primary).await;
        text.ok().flatten().map(TermInput::Paste)
    });
}

fn wheel(
    cx: &mut Cx<'_>,
    view: ViewId,
    b: BufferId,
    shared: &Arc<TerminalShared>,
    target: HitTarget,
    (rows, discrete): (f32, bool),
    mods: Mods,
) {
    let modes = shared.modes().load();
    let route = match wheel_route(&modes) {
        WheelRoute::Report if mods.contains(Mods::SHIFT) => WheelRoute::Scrollback,
        route => route,
    };
    let rows = match route {
        WheelRoute::Scrollback => wheel_rows(cx, view, rows, discrete),
        WheelRoute::Report | WheelRoute::CursorKeys => rows,
    };
    let ed = cx.editor();
    let views = &ed.views;
    let mouse = ed.ext.get_or_default::<MouseState>();
    mouse.wheel.retain(|&id, _| views.get(id).is_some());
    let steps = mouse.steps(view, shared.job(), route, rows);
    if steps == 0 {
        return;
    }
    match route {
        WheelRoute::Report => {
            let Some(at) = Pointer::from_target(target) else {
                return;
            };
            let button = if steps < 0 {
                ned_vt::MouseButton::WheelUp
            } else {
                ned_vt::MouseButton::WheelDown
            };
            let size = shared.size();
            let event = at.event(size, MouseAction::Press, Some(button), mods);
            for _ in 0..steps.unsigned_abs() {
                send_report(cx, b, shared, size, &event);
            }
        }
        WheelRoute::CursorKeys => {
            let key: &[u8] = match (steps < 0, modes.app_cursor) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            let bytes = key.repeat(KEYS_PER_ROW * steps.unsigned_abs());
            let _sent = manager::send(cx, b, TermInput::Bytes(Arc::from(bytes)));
        }
        WheelRoute::Scrollback => scroll(cx, view, b, steps),
    }
}

/// At the live screen, leave copy mode only if the wheel entered it.
fn scroll(cx: &mut Cx<'_>, view: ViewId, b: BufferId, steps: isize) {
    let entered = !copy::active(cx.editor(), b);
    if steps > 0 && entered {
        return;
    }
    if entered {
        let Some(previous) = manager::state(cx.editor(), b) else {
            return;
        };
        let owner = profiles::automatic_owner(cx.editor(), b);
        if !enter_copy(cx, b) {
            return;
        }
        state_of(cx.editor()).wheeled.insert(b, (previous, owner));
    }
    let at_bottom = copy::scroll_by(cx, b, view, steps);
    if at_bottom
        && steps > 0
        && let Some((previous, owner)) = state_of(cx.editor()).wheeled.remove(&b)
    {
        let next = owner.map_or(previous, |pid| profiles::resume_automatic(cx.editor(), b, pid));
        let _back = state::set(cx, b, next);
    }
}

pub(crate) fn copy_ended(ed: &mut Editor, b: BufferId) {
    if let Some(mouse) = ed.ext.get_mut::<MouseState>() {
        mouse.wheeled.remove(&b);
        let _ = mouse.pending.take_if(|copy| copy.drag.buffer == b);
    }
}

#[derive(Default)]
struct Focused(Option<ViewId>);

fn report_focus(ed: &Editor, b: BufferId, focused: bool) {
    let Some(shared) = manager::terminal(ed, b).filter(|t| !t.exited()) else {
        return;
    };
    let mut out = Vec::new();
    Backend::encode_focus(&shared.modes().load(), focused, &mut out);
    if !out.is_empty() {
        let _sent = shared.write_input(out);
    }
}

fn terminal_in(ed: &Editor, view: Option<ViewId>) -> Option<BufferId> {
    let b = ed.views.get(view?)?.buffer;
    manager::entry(ed, b).is_some().then_some(b)
}

/// Remember the window so a terminal shown there after focus arrived still receives focus-out.
/// Losing OS focus sends `focus.changed` without a view.
fn focus_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let view = args.iter().find_map(|arg| match arg {
        Value::Handle(Handle::View(view)) => Some(*view),
        _ => None,
    });
    let previous = std::mem::replace(&mut ed.ext.get_or_default::<Focused>().0, view);
    let (before, now) = (terminal_in(ed, previous), terminal_in(ed, view));
    if before != now {
        if let Some(b) = before {
            report_focus(ed, b, false);
        }
        if let Some(b) = now {
            report_focus(ed, b, true);
        }
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.extension(MouseState::default());
    let inner = reg.editor().reg.hooks.dispatch.pointer.clone();
    reg.pointer_sink(Rc::new(TermPointer { inner }));
    let owner = reg.unit();
    subscribe_with(
        reg,
        Subscription {
            id: SubId::default(),
            kind: EventKind::FocusChanged,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(focus_changed)),
            owner,
        },
        SubOptions::default(),
    );
    Ok(())
}
