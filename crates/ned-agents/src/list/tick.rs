// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! While the list is visible, wake when the next displayed age changes.

use std::rc::Rc;
use std::time::Instant;

use ned_base::{BufferId, TimerId};
use ned_core::value::{Callback, Value};
use ned_core::{Cx, Editor};

#[derive(Default)]
struct Ticker(Option<(BufferId, Instant, TimerId)>);

pub(crate) fn arm(cx: &mut Cx<'_>, buf: BufferId, next: Option<Instant>) {
    let ed = cx.editor();
    let next = next.filter(|_| ned_core::view::ops::visibly_showing(ed, buf));
    if let Some((old, at, timer)) = ed.ext.get_or_default::<Ticker>().0 {
        if old == buf && next == Some(at) {
            return;
        }
        ed.timers.cancel(timer);
        ed.ext.get_or_default::<Ticker>().0 = None;
    }
    let Some(at) = next else { return };
    if at <= cx.services().clock.now() {
        crate::list_buffer::changed(cx);
        return;
    }
    let fire = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        cx.editor().ext.get_or_default::<Ticker>().0 = None;
        if ned_core::view::ops::visibly_showing(cx.editor(), buf) {
            crate::list_buffer::changed(cx);
        }
        Ok(Value::Nil)
    }));
    let timer = cx.editor().timers.add_redraw(at, fire);
    cx.editor().ext.get_or_default::<Ticker>().0 = Some((buf, at, timer));
}

pub fn pending(ed: &Editor) -> bool {
    ed.ext.get::<Ticker>().is_some_and(|t| t.0.is_some())
}
