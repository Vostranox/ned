// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Move the selection instead of scrolling the float over the prompt, rule and
//! chips. Isearch steps one row at a time because each step waits for its search.

use std::cell::Cell;
use std::rc::Rc;

use ned_base::{FrameId, PickerId, ViewId};
use ned_core::command::dispatch::{PointerSink, ResolvedCall};
use ned_core::command::invocation::{InvokeOrigin, Prefix};
use ned_core::registry::Registrar;
use ned_core::view::pointer::{InputEvent, wheel_rows};
use ned_core::{Cx, Editor};
use ned_display::{InputOrigin, KeySeq};
use smallvec::SmallVec;

use super::text_card;
use crate::act::{Step, target};
use crate::pickers::lines;
use crate::session::{self, with_session};

const NEXT_LINE: &str = "isearch.next_line";
const PREVIOUS_LINE: &str = "isearch.previous_line";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Turned {
    Session(PickerId),
    Search(ViewId),
}

struct WheelPointer {
    inner: Option<Rc<dyn PointerSink>>,
    /// Accumulate touchpad fractions only within the same list.
    pending: Cell<Option<(Turned, f32)>>,
}

impl PointerSink for WheelPointer {
    fn pointer(&self, cx: &mut Cx<'_>, ev: &InputEvent) -> Option<ResolvedCall> {
        if let InputEvent::Pointer {
            kind: ned_display::PointerKind::Press { button, clicks: 1 },
            hit: Some(hit),
            frame,
            ..
        } = ev
            && let Some(call) = press_row(cx, *frame, hit, *button)
        {
            return Some(call);
        }
        let InputEvent::Wheel {
            view: Some(view),
            rows,
            discrete,
            ..
        } = ev
        else {
            return self.inner.as_ref().and_then(|inner| inner.pointer(cx, ev));
        };
        let view = *view;
        if let Some(id) = session::listing_in(cx.editor(), view) {
            let rows = self.whole(Turned::Session(id), wheel_rows(cx, view, *rows, *discrete));
            turn(cx, id, rows);
            return None;
        }
        if let Some((frame, prompt_view, bottom_up)) = lines::wheel_target(cx.editor(), view) {
            let rows = self.whole(
                Turned::Search(prompt_view),
                wheel_rows(cx, view, *rows, *discrete),
            );
            if rows == 0 {
                return None;
            }
            let name = if (rows > 0) != bottom_up {
                NEXT_LINE
            } else {
                PREVIOUS_LINE
            };
            return line_step(cx.editor(), name, frame, prompt_view);
        }
        if text_card::card_in(cx.editor(), view).is_some() {
            // Its line would scroll out of the card.
            return None;
        }
        self.inner.as_ref().and_then(|inner| inner.pointer(cx, ev))
    }
}

/// Both submit and the context menu act on the selection, so select the clicked row first.
fn press_row(
    cx: &mut Cx<'_>,
    frame: FrameId,
    hit: &ned_display::Hit,
    button: ned_display::MouseButton,
) -> Option<ResolvedCall> {
    use ned_display::{HitArea, HitTarget, MouseButton};
    let (HitArea::Float, Some(view), HitTarget::Pos(pos)) = (hit.area, hit.view, hit.target) else {
        return None;
    };
    let ed = cx.editor();
    let buffer = ed.views.get(view)?.buffer;
    ed.flush(buffer);
    let b = ed.buffers.get(buffer)?;
    if hit.buffer != Some(buffer) || hit.version != b.version() || pos > b.text().len() {
        return None;
    }
    let (row, menu) = b
        .ext
        .get::<super::canvas::RowMenus>()?
        .get(usize::try_from(b.text().line_of(pos)).ok()?)?;
    let command = match button {
        MouseButton::Left => "prompt.submit_input",
        MouseButton::Right => menu?,
        _ => return None,
    };
    let id = session::listing_in(ed, view)?;
    let prompt = with_session(cx, id, |cx, s| {
        let revision = s.input_revision();
        s.follow_input(cx);
        if revision != s.input_revision() || !s.current_row(row) {
            return None;
        }
        s.select(cx, Some(row.index));
        s.clicked = (button == MouseButton::Left).then(|| s.click_revision(row));
        Some(s.prompt())
    })??;
    let ed = cx.editor();
    let mut call = line_step(ed, command, frame, ed.prompts.get(prompt)?.view)?;
    call.origin = InvokeOrigin::Mouse;
    if button == MouseButton::Left {
        ned_core::list::mouse::followed(ed);
    }
    Some(call)
}

impl WheelPointer {
    fn whole(&self, turned: Turned, rows: f32) -> i32 {
        if !rows.is_finite() {
            return 0;
        }
        let left = match self.pending.get() {
            Some((last, left)) if last == turned => left,
            _ => 0.0,
        };
        let rows = left + rows;
        let whole = rows.trunc();
        self.pending.set(Some((turned, rows - whole)));
        // A notch's configured row count fits in i32 even at maximum acceleration.
        whole as i32
    }
}

/// Positive steps move down the screen. The wheel never steps onto the prompt input.
fn turn(cx: &mut Cx<'_>, id: PickerId, rows: i32) {
    let n = rows.unsigned_abs() as usize;
    if n == 0 {
        return;
    }
    let step = if rows > 0 {
        Step::Next(n)
    } else {
        Step::Previous(n)
    };
    with_session(cx, id, |cx, s| {
        let step = if s.shows_bottom_up(cx.editor()) {
            step.mirrored()
        } else {
            step
        };
        let page = s.page(cx);
        let next = target(step, s.selected(), s.rows().len(), page, false);
        s.select(cx, next);
    });
}

/// Run isearch steps as keys because a mouse command would end the search.
/// `press_row` restores the mouse origin.
fn line_step(ed: &Editor, name: &str, frame: FrameId, view: ViewId) -> Option<ResolvedCall> {
    Some(ResolvedCall {
        command: ed.reg.commands.id(name)?,
        keys: KeySeq::Keys(SmallVec::new()),
        origin: InvokeOrigin::Key,
        input: InputOrigin::Interactive,
        args: None,
        // A prefix typed before the turn stays for the next key.
        prefix: Some(Prefix::None),
        shift_translated: false,
        frame,
        view,
        press: None,
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) {
    let inner = reg.editor().reg.hooks.dispatch.pointer.clone();
    reg.pointer_sink(Rc::new(WheelPointer {
        inner,
        pending: Cell::new(None),
    }));
}
