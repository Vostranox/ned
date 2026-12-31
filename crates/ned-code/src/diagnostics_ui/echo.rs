// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The idle timer also updates the diagnostics list after edits, even when inline messages
//! suppress the echo.

use std::rc::Rc;
use std::time::Duration;

use ned_base::{Pos, TimerId, ViewId};
use ned_core::diagnostics::Diagnostic;
use ned_core::diagnostics::map::current;
use ned_core::option::opt;
use ned_core::prompt::echo::flash;
use ned_core::{Callback, Cx, Editor, Value};
use ned_text::Text;

use super::annotate::summary;
use super::decorate::shown_range;
use super::{INLINE, enabled};

const DELAY: Duration = Duration::from_millis(900);

#[derive(Default)]
struct Echo(Option<TimerId>);

pub(crate) fn arm(cx: &mut Cx<'_>) {
    let due = cx.services().clock.now() + DELAY;
    let ed = cx.editor();
    if let Some(armed) = ed.ext.get_or_default::<Echo>().0.take() {
        ed.timers.cancel(armed);
    }
    if !enabled(ed) {
        return;
    }
    let timer = ed.timers.add(
        due,
        None,
        Callback::Rust(Rc::new(|cx: &mut Cx<'_>, _: &[Value]| {
            let ed = cx.editor();
            ed.ext.get_or_default::<Echo>().0 = None;
            show(ed);
            super::list::follow(cx);
            Ok(Value::Nil)
        })),
    );
    ed.ext.get_or_default::<Echo>().0 = Some(timer);
}

fn show(ed: &mut Editor) {
    let Some(frame) = ed.focused_frame() else {
        return;
    };
    if ed.frames[frame].echo.isearch {
        return;
    }
    let Some(view) = ed.focused_view(frame).and_then(|v| ed.views.get(v)) else {
        return;
    };
    let (b, at) = (view.buffer, view.sels.primary().head);
    if opt(ed, INLINE, b, ViewId::default()) {
        return;
    }
    let snapshot = current(ed);
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let here = at_point(buffer.text(), snapshot.of(b), at);
    if here.is_empty() {
        return;
    }
    let text = here.iter().map(|d| summary(d)).collect::<Vec<_>>().join("\n");
    flash(ed, frame, &text);
}

/// The diagnostics at `at` in `text`, most severe first. The input is sorted by position.
/// Empty ranges match both the reported position and the highlighted text.
pub(crate) fn at_point<'d>(text: &'d Text, diags: &'d [Diagnostic], at: Pos) -> Vec<&'d Diagnostic> {
    let mut here = touching(text, diags, at).collect::<Vec<_>>();
    here.sort_by_key(|d| std::cmp::Reverse(d.severity));
    here
}

pub(crate) fn touching<'a>(
    text: &'a Text,
    diags: &'a [Diagnostic],
    at: Pos,
) -> impl Iterator<Item = &'a Diagnostic> {
    let line = text.line_of(at.min(text.len()));
    // An empty diagnostic's symbol lies on its line, so none starting past point's line covers point.
    let upto = diags.partition_point(|d| text.line_of(d.range.start.min(text.len())) <= line);
    diags[..upto].iter().filter(move |d| {
        if d.range.is_empty() {
            d.range.start == at || shown_range(text, d.range.clone()).contains(&at)
        } else {
            d.range.contains(&at)
        }
    })
}
