// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keys routed through the core must produce the same bytes as the UI bypass.
//! Releases follow their presses even after focus moves.

use std::sync::Arc;

use ned_base::{BufferId, InputSeq};
use ned_core::command::StaticPlace;
use ned_core::command::args::{ArgValue, Args};
use ned_core::command::invocation::{Invocation, InvokeOrigin};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::waits;
use ned_core::value::Value;
use ned_core::{CmdError, CmdResult, CommandDef, Cx, Handler};
use ned_display::KeyInput;

use crate::manager;
use crate::record::TerminalShared;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Typed {
    /// A physical key, or a tap when there is no press number.
    Key(KeyInput),
    /// The end of a physical press, after any queued repeats.
    Release(InputSeq),
    /// IME commits bypass key encoding even when the program requests every key.
    Text(Arc<str>),
}

pub(crate) fn text_arg(args: &Args, i: usize) -> Option<Arc<str>> {
    match args.0.get(i)? {
        ArgValue::Text(text) | ArgValue::Value(Value::Str(text)) => Some(Arc::clone(text)),
        _ => None,
    }
}

pub(crate) fn typed(inv: &Invocation, args: &Args) -> Option<Typed> {
    if let Some(press) = &inv.press {
        return Some(pressed(press, inv.origin == InvokeOrigin::Key));
    }
    if let Some(text) = text_arg(args, 0) {
        return Some(text_press(&text));
    }
    single_press(&inv.keys.keys().last()?.to_string()).map(Typed::Key)
}

/// Replays have no release and a script may forward a press after its release.
fn pressed(press: &KeyInput, held: bool) -> Typed {
    match press.text.as_deref() {
        Some(text) if press.is_text_only() => Typed::Text(Arc::from(text)),
        _ => {
            let mut key = press.clone();
            if !held {
                key.press = InputSeq::ZERO;
                key.repeat = false;
            }
            Typed::Key(key)
        }
    }
}

/// The US-layout press that types the one character `text`, else the text itself.
fn text_press(text: &str) -> Typed {
    let mut chars = text.chars();
    let press = match (chars.next(), chars.next()) {
        (Some(' '), None) => single_press("SPC"),
        (Some(_), None) => single_press(text),
        _ => None,
    };
    press.map_or_else(|| Typed::Text(Arc::from(text)), Typed::Key)
}

fn single_press(spec: &str) -> Option<KeyInput> {
    let mut presses = KeyInput::try_spec(spec).ok()?;
    (presses.len() == 1).then(|| presses.remove(0))
}

pub(crate) fn deliver(shared: &TerminalShared, typed: &Typed) -> Result<(), ned_proc::JobError> {
    match typed {
        Typed::Key(key) => shared.send_input_key(key, false).map(drop),
        Typed::Release(press) => shared.send_release(*press).map(drop),
        Typed::Text(text) => shared.send_typed_text(text),
    }
}

/// While typing is queued, the notice's cancel key must still work.
fn send_typed(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    manager::live(cx.editor(), inv.buffer)?;
    if let Some(key) = inv.keys.keys().last().filter(|_| inv.typed)
        && manager::holds_typing(cx.editor(), inv.buffer)
        && waits::names(cx.editor(), inv.frame, *key)
        && waits::take(cx, inv.frame)
    {
        return Err(CmdError::Cancelled);
    }
    if let Some(typed) = typed(inv, args) {
        manager::type_into(cx.editor(), inv.buffer, typed)?;
    }
    Ok(())
}

pub fn send_keys(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let spec = text_arg(args, 0).ok_or_else(|| CmdError::user("terminal.send needs the keys to send"))?;
    send_spec(cx, inv.buffer, &spec)
}

pub(crate) fn send_spec(cx: &mut Cx<'_>, buffer: BufferId, spec: &str) -> CmdResult {
    manager::live(cx.editor(), buffer)?;
    let keys = KeyInput::try_spec(spec).map_err(|err| CmdError::user(err.to_string()))?;
    for key in keys {
        manager::type_into(cx.editor(), buffer, Typed::Key(key))?;
    }
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        "terminal.send_typed",
        "In a terminal (`terminal.switch`): send the key just typed to the terminal's program, encoded for \
         its key mode.",
        Handler::Sync(send_typed),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_input_methods_commit_is_text_however_short() {
        assert_eq!(
            pressed(&KeyInput::text_only("日"), true),
            Typed::Text(Arc::from("日"))
        );
        assert_eq!(
            pressed(&KeyInput::text_only("日本"), true),
            Typed::Text(Arc::from("日本"))
        );
        let mut a = KeyInput::spec("A").remove(0);
        a.press = InputSeq(9);
        assert_eq!(
            pressed(&a, true),
            Typed::Key(a.clone()),
            "a typed key stays a key"
        );
        assert_eq!(
            pressed(&a, false),
            Typed::Key(KeyInput::spec("A").remove(0)),
            "a replayed one is not held"
        );
    }
}
