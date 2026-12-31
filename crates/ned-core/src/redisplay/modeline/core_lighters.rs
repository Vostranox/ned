// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_base::Kinded;

use super::*;
use crate::command::kbd_macro;
use crate::option::store::set_now;
use crate::option::{OptScope, SetRequest, Source};
use crate::view::{self, view::WORD_WRAP};

fn defining_macro(cx: &SegmentCx<'_>) -> Option<Cow<'static, str>> {
    kbd_macro::recording(cx.editor).then_some(Cow::Borrowed(" Def"))
}

fn wrapping(cx: &SegmentCx<'_>) -> Option<Cow<'static, str>> {
    crate::view::wrap::visual_line(cx.editor, cx.buffer.id, cx.view.id).then_some(Cow::Borrowed(" Wrap"))
}

fn stop_wrapping(cx: &mut Cx<'_>, view: ViewId) -> CmdResult {
    let ed = cx.editor();
    let buffer = view::buffer_of(ed, view)?;
    let option = ed
        .reg
        .options
        .id(WORD_WRAP.name)
        .ok_or_else(|| CmdError::user("The word wrap option is not defined"))?;
    let request = SetRequest {
        option,
        scope: OptScope::Buffer(buffer),
        value: Some(Value::Bool(false)),
        source: Source::Session,
    };
    set_now(cx, request).map_err(|err| CmdError::failed(err.kind(), &err))
}

fn cursors(cx: &SegmentCx<'_>) -> Option<Cow<'static, str>> {
    let n = cx.view.sels.len();
    (n > 1).then(|| Cow::Owned(format!(" mc:{n}")))
}

/// Keep the primary cursor's region when dropping the others.
fn one_cursor(cx: &mut Cx<'_>, view: ViewId) -> CmdResult {
    let ed = cx.editor();
    view::flushed_buffer_of(ed, view)?;
    if let Some(v) = ed.views.get_mut(view) {
        crate::select::ops::keep_primary(&mut v.sels);
    }
    Ok(())
}

pub(super) fn install(reg: &mut Registrar<'_>) {
    define_lighter(
        reg,
        LighterDef {
            name: "visual-line",
            doc: "Long lines wrap at word boundaries in the buffer: the option `ui.word_wrap`.",
            show: wrapping,
            off: Some(stop_wrapping),
            placement: Placement::End,
        },
    );
    define_lighter(
        reg,
        LighterDef {
            name: "defining-kbd-macro",
            doc: "The keys typed are being recorded as a keyboard macro.",
            show: defining_macro,
            off: None,
            placement: Placement::End,
        },
    );
    define_lighter(
        reg,
        LighterDef {
            name: "multiple-cursors",
            doc: "The window edits with several cursors; turning it off leaves the primary cursor alone.",
            show: cursors,
            off: Some(one_cursor),
            placement: Placement::Front,
        },
    );
}
