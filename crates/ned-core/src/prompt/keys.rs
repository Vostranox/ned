// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Use the origin window's bindings. Preserve Shift when a motion extends the selection.

use futures_util::future::LocalBoxFuture;
use ned_display::{FnKey, Key, KeyCode, KeySeq, Mods};
use smallvec::SmallVec;

use super::buffer::{self, Kind};
use crate::command::StaticPlace;
use crate::command::args::{ArgValue, Args};
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::AsyncCx;
use crate::keymap::resolve::{self, LookupOpts, Outcome};
use crate::registry::{RegisterError, Registrar};

pub const KEY_MAP: &str = "question";

const READ_KEY: &str = "prompt.read_key";

pub(crate) fn install_map(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        READ_KEY,
        "In a key prompt (such as `help.describe_key`): answer with the key that ran it.",
        Handler::Async(read),
    ))?;
    Ok(())
}

/// Keep this free of waits so the dispatcher finishes it in the first poll.
fn read(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let typed = typed(&inv, &args).ok_or_else(|| CmdError::user("No key"))?;
        let reader = core.read(|r| buffer::key_reader(r.editor(), &inv))?;
        let (id, kind, mut keys, origin) = reader.ok_or_else(|| CmdError::user("Not in a key prompt"))?;
        match kind {
            Kind::Char => match char_of(ascii_of(typed)) {
                Some(c) => core.update(|cx| buffer::close(cx, id, Some(Ok(ArgValue::Char(c)))))?,
                None => core.update(|cx| buffer::tell(cx, id, "Non-character input-event"))?,
            },
            Kind::Key { sequence: false } => {
                core.update(|cx| {
                    if !buffer::trust_key(cx, id) {
                        let keys = KeySeq::Keys(SmallVec::from_elem(ascii_of(typed), 1));
                        buffer::close(cx, id, Some(Ok(ArgValue::Keys(keys))));
                    }
                })?;
            }
            Kind::Key { sequence: true } => {
                let mut typed_so_far = keys.clone();
                typed_so_far.push(typed);
                // Let the origin's bindings try their fallbacks before translating an unbound key.
                // Skip transients because they include the prompt's own map.
                let opts = LookupOpts {
                    transients: false,
                    ..LookupOpts::default()
                };
                let found = core.read(|r| {
                    // A menu stays open for key help. Its prefixes still apply even though
                    // the key reader above it must be left out of this lookup.
                    let mut found = crate::menu::engine::active_map(r.editor())
                        .filter(|&map| resolve::binds(r.editor(), map, typed_so_far[0]))
                        .and_then(|map| {
                            resolve::with_view(r, &core, origin, opts, |resolver| {
                                resolver.for_map(map).lookup(&typed_so_far)
                            })
                        })
                        .unwrap_or_else(|| resolve::lookup(r, &core, origin, &typed_so_far, opts));
                    if found.extends_selection(r.editor()) {
                        found.keys = KeySeq::Keys(typed_so_far);
                    }
                    found
                })?;
                let answer = match found.outcome {
                    Outcome::Prefix => {
                        core.update(|cx| {
                            buffer::read_prefix(cx, id, SmallVec::from_slice(found.keys.keys()))
                        })?;
                        return Ok(());
                    }
                    Outcome::Command(_) | Outcome::Unknown(_) => found.keys,
                    Outcome::Undefined | Outcome::Aborted => {
                        keys.push(ascii_of(typed));
                        KeySeq::Keys(keys)
                    }
                };
                core.update(|cx| buffer::close(cx, id, Some(Ok(ArgValue::Keys(answer)))))?;
            }
            _ => return Err(CmdError::user("Not in a key prompt")),
        }
        Ok(())
    })
}

/// Return, Tab and Escape already carry ASCII codes. Control chords stay distinct.
pub fn ascii_of(key: Key) -> Key {
    let code = match key.code() {
        KeyCode::Fn(FnKey::KpEnter) => KeyCode::Char('\r'),
        KeyCode::Fn(FnKey::Backspace) => KeyCode::Char('\u{7f}'),
        _ => return key,
    };
    Key::new(code, key.mods())
}

/// Input methods may supply text without a chord.
fn typed(inv: &Invocation, args: &Args) -> Option<Key> {
    inv.keys.keys().last().copied().or_else(|| match args.get(0) {
        Some(ArgValue::Text(text)) => text.chars().next().map(Key::char),
        _ => None,
    })
}

/// Only delimiter questions interpret control characters as cancellation.
pub fn delimiter(c: char) -> Result<char, CmdError> {
    if c.is_control() {
        Err(CmdError::Quit)
    } else {
        Ok(c)
    }
}

pub fn char_of(key: Key) -> Option<char> {
    let KeyCode::Char(c) = key.code() else {
        return None;
    };
    let mods = key.mods();
    if mods.is_empty() {
        return Some(c);
    }
    if mods == Mods::CTRL {
        let upper = c.to_ascii_uppercase();
        if ('@'..='_').contains(&upper) {
            return char::from_u32(u32::from(upper) - 0x40);
        }
    }
    None
}
