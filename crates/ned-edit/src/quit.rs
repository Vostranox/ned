// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Cancelling just the newest request must leave the quit generation unchanged.
//! A macro replaying its own quit must advance to the new generation to keep running.

use ned_core::command::kbd_macro;
use ned_core::command::{
    ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation, InvokeOrigin,
};
use ned_core::cx::Cx;
use ned_core::prompt::buffer::{abort_innermost, innermost};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::waits;
use ned_core::select::ops;
use ned_core::value::Value;

use crate::cursors;

fn finds_nothing_open(cx: &mut Cx<'_>, inv: &Invocation) -> bool {
    let ed = cx.editor();
    if !inv.typed || kbd_macro::executing(ed) || kbd_macro::recording(ed) {
        return false;
    }
    ed.flush(inv.buffer);
    cursors::count(ed, inv.view) <= 1 && innermost(ed, inv.frame).is_none()
}

fn quit_beside_a_wait(cx: &mut Cx<'_>, inv: &Invocation) -> bool {
    if !finds_nothing_open(cx, inv) || !waits::reaches(cx.editor(), inv.frame) {
        return false;
    }
    let ed = cx.editor();
    let region = ed.views.get(inv.view).is_some_and(|v| v.sels.region.is_active());
    if region || inv.prefix.is_given() {
        ops::deactivate(ed, inv.view);
        return true;
    }
    waits::take(cx, inv.frame)
}

fn quit_dwim(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    if quit_beside_a_wait(cx, inv) {
        // Not `Quit`, after which hooks stop the buffer's own work too.
        return Err(CmdError::Cancelled);
    }
    // The UI bumps the generation only when something runs or holds the gate. An idle quit reaches here.
    cx.services().interrupt.quit.bump();
    if inv.origin == InvokeOrigin::Macro {
        kbd_macro::replayed_quit(cx);
    } else if kbd_macro::stop_replay(cx) {
        return Err(CmdError::Quit);
    }
    cx.editor().flush(inv.buffer);
    if cursors::count(cx.editor(), inv.view) > 1 {
        let collapse = matches!(
            args.get(0),
            Some(ArgValue::Value(Value::Bool(true)) | ArgValue::Bool(true))
        );
        cursors::quit_step(cx.editor(), inv.view, collapse);
        return Ok(());
    }
    if abort_innermost(cx) {
        return Ok(());
    }
    ops::deactivate(cx.editor(), inv.view);
    kbd_macro::cancel(cx);
    if inv.origin == InvokeOrigin::Macro {
        Ok(())
    } else {
        Err(CmdError::Quit)
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        "keyboard.quit_dwim",
        "Leave multiple cursors (a region first), else close the prompt, else deactivate the region and quit. \
         With a true argument, remove extra cursors and keep the primary selection. While a request waits with \
         this key in its notice, deactivate the region or, without one, take the request back instead of quitting.",
        Handler::Sync(quit_dwim),
    ).with_flags(CmdFlags::SELECTION_VARIANT))?;
    Ok(())
}
