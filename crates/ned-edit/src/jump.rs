// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each jump takes effect even if a later step in the same count fails.
//! By default, stepping through history leaves marks alone and records no new jumps.

use ned_core::command::{ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::Cx;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::view::jumps;

fn steps(cx: &mut Cx<'_>, inv: &Invocation, args: &Args, forward: bool) -> CmdResult {
    let count = inv.prefix.numeric();
    let forward = forward == (count >= 0);
    let lookup = matches!(
        args.get(0),
        Some(ArgValue::Text(kind) | ArgValue::Value(Value::Str(kind))) if kind.as_ref() == "lookup"
    );
    let mut view = inv.view;
    for _ in 0..count.unsigned_abs() {
        view = if lookup {
            jumps::step_lookup(cx.editor(), view, forward)
        } else {
            jumps::step(cx.editor(), view, forward).map(|()| view)
        }
        .map_err(|err| CmdError::user(err.to_string()))?;
    }
    Ok(())
}

fn back(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    steps(cx, inv, args, false)
}

fn forward(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    steps(cx, inv, args, true)
}

fn clear(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let view = (!inv.prefix.is_given()).then_some(inv.view);
    jumps::clear(cx.editor(), view);
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "jump.back",
            "Go back to where the window's last navigation started; N times; a negative N goes forward.\n\n\
             With `args = { \"lookup\" }`, return to the start of the last symbol or file lookup. \
             Skip other moves and searches. If the lookup opened another window, return to the original \
             window when it is still open. Without arguments, include all jumps.",
            Handler::Sync(back),
        )
        .with_flags(CmdFlags::LOOKUP_VARIANT),
    )?;
    reg.command(
        CommandDef::anywhere(
            "jump.forward",
            "Go forward again to where jump.back left; N times; a negative N goes back.\n\n\
             With `args = { \"lookup\" }`, return to the place you left when going back from a symbol \
             or file lookup. Without arguments, include all jumps.",
            Handler::Sync(forward),
        )
        .with_flags(CmdFlags::LOOKUP_VARIANT),
    )?;
    reg.command(CommandDef::anywhere(
        "jump.clear",
        "Forget the window's jump history; with a prefix, every window's.",
        Handler::Sync(clear),
    ))?;
    Ok(())
}
