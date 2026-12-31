// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Delay delimiter matching until point settles and cache the result across redisplays.
//! An unescaped closer before point takes precedence over an opener at point.

use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use ned_base::{BufferId, Pos, TimerId, Version, ViewId};
use ned_core::cx::Cx;
use ned_core::decor::viewport::{HighlightSink, ViewCtx, ViewportDecorator};
use ned_core::editor::Editor;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::matching::{ShowParen, paren_at, paren_match};
use ned_core::syntax::state::with_syntax;
use ned_core::value::{Callback, Value};

pub const DELAY: Duration = Duration::from_millis(125);

/// Where show-paren draws: over the syntax faces.
const PRIORITY: i32 = 1000;

const NAMESPACE: &str = "show-paren";

#[derive(Debug, Default)]
struct Armed {
    timer: Option<TimerId>,
    at: Option<(ViewId, BufferId, Version, Pos)>,
}

fn focused_point(ed: &Editor) -> Option<(ViewId, BufferId, Version, Pos)> {
    let view = ed.focused_frame().and_then(|f| ed.focused_view(f))?;
    let (b, head) = ed.views.get(view).map(|v| (v.buffer, v.sels.primary().head))?;
    let version = ed.buffers.get(b)?.version();
    Some((view, b, version, head))
}

fn cached(ed: &Editor, view: ViewId, b: BufferId, version: Version, pos: Pos) -> bool {
    ed.buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<ShowParen>())
        .is_some_and(|sp| sp.view == view && sp.version == version && sp.pos == pos)
}

/// Without a fresh tree, `paren_match` limits the scan to 100 KiB even for unmatched delimiters.
fn show(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, ned_core::command::CmdError> {
    let ed = cx.editor();
    let armed = ed.ext.get_or_default::<Armed>();
    armed.timer = None;
    let expected = armed.at;
    if focused_point(ed) != expected {
        ed.ext.get_or_default::<Armed>().at = None;
        return Ok(Value::Nil);
    }
    let Some((view, b, version, head)) = focused_point(ed) else {
        return Ok(Value::Nil);
    };
    if cached(ed, view, b, version, head) {
        return Ok(Value::Nil);
    }
    let faces = (ed.reg.faces.id("paren-match"), ed.reg.faces.id("paren-mismatch"));
    let (found, scanned) =
        with_syntax(ed, b, |syntax, state| paren_match(syntax, state, version, head)).unwrap_or((None, 0));
    if let Some(buffer) = ed.buffers.get_mut(b) {
        let slot = buffer.ext.get_or_default::<ShowParen>();
        // On a cache miss, only a match or mismatch needs a new highlight.
        let epoch = slot.epoch + u64::from(found.is_some());
        *slot = ShowParen {
            view,
            version,
            pos: head,
            found,
            scanned,
            epoch,
            faces,
        };
    }
    Ok(Value::Nil)
}

/// Checking before the frame avoids the extra core turn `view.selection_changed` would cost.
/// Unrelated buffer changes mustn't rearm the timer and wake an idle editor.
fn step(cx: &mut Cx<'_>) {
    let due = cx.services().clock.now() + DELAY;
    let ed = cx.editor();
    let Some((view, b, version, head)) = focused_point(ed) else {
        return;
    };
    let at = Some((view, b, version, head));
    let armed = ed.ext.get_or_default::<Armed>();
    if armed.at == at {
        return;
    }
    armed.at = at;
    if let Some(id) = armed.timer.take() {
        ed.timers.cancel(id);
    }
    if cached(ed, view, b, version, head) {
        return;
    }
    let delimiter = with_syntax(ed, b, |syntax, _| paren_at(syntax, head).is_some()).unwrap_or(false);
    if delimiter {
        let id = ed.timers.add(due, None, Callback::Rust(Rc::new(show)));
        ed.ext.get_or_default::<Armed>().timer = Some(id);
    }
}

struct ParenDecorator;

impl ViewportDecorator for ParenDecorator {
    fn decorate(&mut self, v: &ViewCtx<'_>, r: Range<Pos>, out: &mut HighlightSink) {
        let Some(sp) = v.buffer_ext.get::<ShowParen>() else {
            return;
        };
        if sp.view != v.view || sp.version != v.version || v.sels.primary().head != sp.pos {
            return;
        }
        let Some(found) = &sp.found else {
            return;
        };
        let visible = |range: &Range<Pos>| range.start < r.end && range.end > r.start;
        match (&found.there, sp.faces) {
            (Some(there), (Some(face), _)) => {
                for range in [&found.here, there] {
                    if visible(range) {
                        out.push(range.clone(), face, PRIORITY);
                    }
                }
            }
            (None, (_, Some(face))) if visible(&found.here) => out.push(found.here.clone(), face, PRIORITY),
            _ => {}
        }
    }

    fn epoch(&self, v: &ViewCtx<'_>) -> u64 {
        v.buffer_ext.get::<ShowParen>().map_or(0, |sp| sp.epoch)
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.decorator(NAMESPACE, Box::new(ParenDecorator));
    reg.background("show-paren", step);
    Ok(())
}
