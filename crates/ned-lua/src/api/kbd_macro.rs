// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Report errors in `macros.lua` without raising them so one bad macro can't roll back the others.

use mlua::{FromLua, Lua, LuaSerdeExt, Table};
use ned_base::ErrorKind;
use ned_core::command::CmdError;
use ned_core::command::kbd_macro::{self as macros, KbdMacro, MACROS_FILE, MacroSource, Shortcut};
use ned_core::registry::{RegisterError, Registrar};

use super::{field, refuse_unknown};
use crate::error;
use crate::vm::Shared;

const DEFINE: [&str; 1] = ["key"];

fn define(lua: &Lua, (name, keys, opts): (String, String, Option<Table>)) -> mlua::Result<()> {
    let what = format!("macro `{name}`");
    if let Some(opts) = &opts {
        refuse_unknown(lua, opts, &DEFINE, &what)?;
    }
    let shortcuts = match field::<mlua::Value>(opts.as_ref(), "key")? {
        Some(rows @ mlua::Value::Table(_)) => lua
            .from_value::<Vec<(String, String)>>(rows)?
            .into_iter()
            .map(|(map, keys)| Shortcut::new(&map, &keys))
            .collect(),
        Some(key) => vec![Shortcut::global(&String::from_lua(key, lua)?)],
        None => Vec::new(),
    };
    let defined = super::update(lua, |cx, shared| {
        let ed = cx.editor();
        let (unit, class) = shared.units.owner(ed);
        let saved = ed.units.get(unit).is_some_and(|u| &*u.name == MACROS_FILE);
        let source = if saved {
            MacroSource::Saved(&shortcuts)
        } else {
            MacroSource::Code
        };
        let result = KbdMacro::parse(&keys)
            .map_err(|err| (ErrorKind::InvalidArgument, format!("{what}: {err}")))
            .and_then(|parsed| {
                let reg = &mut Registrar::new(ed, unit, class);
                macros::define(reg, &name, &parsed, source).map_err(|err| error::refusal(&err))
            });
        let command = match result {
            Ok(id) => id,
            Err((_, message)) if saved => {
                ed.report_error(MACROS_FILE, &CmdError::user(format!("{what} skipped: {message}")));
                return Ok(false);
            }
            Err(err) => return Err(err),
        };
        let mut failed = Vec::new();
        for key in shortcuts {
            if let Err(err) = macros::bind(ed, command, key.clone(), class) {
                if !saved {
                    return Err(error::refusal(&err));
                }
                failed.push(format!("{} {}: {err}", key.map, key.keys));
            }
        }
        if !failed.is_empty() {
            let err = CmdError::user(format!("{what} not bound to {}", failed.join(", ")));
            ed.report_error(MACROS_FILE, &err);
        }
        Ok(true)
    })?;
    let defined = defined.map_err(|r| error::raise_refusal(lua, r))?;
    if defined {
        Shared::of(lua)?.units.count(|r| r.commands += 1);
    }
    Ok(())
}

fn last(lua: &Lua, (): ()) -> mlua::Result<Option<String>> {
    super::update(lua, |cx, _| macros::last(cx.editor()).map(|keys| keys.describe()))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "macro", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("macro")?;
        ns.set("define", lua.create_function(define)?)?;
        ns.set("last", lua.create_function(last)?)?;
        Ok(())
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.macro.define(name: string, keys: string, opts?: {key?: string|string[][]}) -- Defines `macro.<name>` to replay `keys`. The binding can be a global key or a list of `{map, key}` pairs.
fn ned.macro.last(): string|nil -- The last keyboard macro's keys as a key description, `nil` without one.
"#;
