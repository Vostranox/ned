// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each part belongs to one selection. `get(0)` starts at the current yank, which can be older
//! than the newest kill.

use std::sync::Arc;

use mlua::{Lua, Table};
use ned_base::ErrorKind;
use ned_core::kill::{self, KillEntry};
use ned_core::registry::{RegisterError, Registrar};

use crate::error;

fn new(lua: &Lua, (text, opts): (mlua::Value, Option<Table>)) -> mlua::Result<()> {
    let parts = parts_of(lua, text)?;
    let rect = match opts {
        Some(opts) => opts.get::<Option<bool>>("rect")?.unwrap_or(false),
        None => false,
    };
    let entry = KillEntry {
        parts: parts.into_iter().collect(),
        spans: None,
        rect,
    };
    super::update(lua, |cx, _| kill::kill_new(cx, entry))
}

fn parts_of(lua: &Lua, value: mlua::Value) -> mlua::Result<Vec<Arc<str>>> {
    let refused = || {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "ned.kill.new takes a string or a non-empty list of strings",
        )
    };
    match value {
        mlua::Value::String(text) => Ok(vec![Arc::from(&*text.to_str()?)]),
        mlua::Value::Table(list) => {
            let parts = list
                .sequence_values::<mlua::LuaString>()
                .map(|part| Ok(Arc::from(&*part?.to_str()?)))
                .collect::<mlua::Result<Vec<Arc<str>>>>()
                .map_err(|_| refused())?;
            if parts.is_empty() {
                return Err(refused());
            }
            Ok(parts)
        }
        _ => Err(refused()),
    }
}

fn append(lua: &Lua, (text, before): (mlua::LuaString, Option<bool>)) -> mlua::Result<()> {
    let text = Arc::from(&*text.to_str()?);
    super::update(lua, |cx, _| {
        kill::kill_append(cx, text, before.unwrap_or(false));
    })
}

fn get(lua: &Lua, n: Option<i64>) -> mlua::Result<(Option<mlua::LuaString>, Option<Vec<mlua::LuaString>>)> {
    let n = usize::try_from(n.unwrap_or(0)).map_err(|_| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "ned.kill.get takes a count of 0 or more",
        )
    })?;
    let entry = super::core(lua)?
        .read(|r| r.editor().kill.get(n).cloned())
        .map_err(|err| super::reentrant(lua, err))?;
    let Some(entry) = entry else {
        return Ok((None, None));
    };
    let parts = entry
        .parts
        .iter()
        .map(|part| lua.create_string(&**part))
        .collect::<mlua::Result<Vec<_>>>()?;
    Ok((Some(lua.create_string(&*entry.joined())?), Some(parts)))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "kill", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("kill")?;
        ns.set("new", lua.create_function(new)?)?;
        ns.set("append", lua.create_function(append)?)?;
        ns.set("get", lua.create_function(get)?)
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.kill.new(text: string|string[], opts?: {rect?: boolean}) -- Adds a kill to the ring. A list gives one part per selection.
fn ned.kill.append(text: string, before?: boolean) -- Appends `text` to the newest kill (`before` prepends).
fn ned.kill.get(n?: integer): string|nil, string[]|nil -- The kill `n` places older than the one a yank inserts: its text and parts.
"#;
