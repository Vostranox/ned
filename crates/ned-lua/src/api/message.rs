// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use mlua::{FromLua, Function, Lua, MultiValue, Table};
use ned_core::keymap::describe::KeyNames;
use ned_core::registry::{RegisterError, Registrar};

/// Key references expand before formatting so arguments stay literal. In a format string,
/// `substitute_format` escapes percent signs in the expanded keys.
fn message(lua: &Lua, mut args: MultiValue) -> mlua::Result<()> {
    let formatted = args.len() > 1;
    if !formatted {
        let value = args.pop_front().unwrap_or(mlua::Nil);
        let string = lua
            .globals()
            .get::<Function>("tostring")?
            .call::<mlua::LuaString>(value)?;
        args.push_front(mlua::Value::String(string));
    }
    if let Some(mlua::Value::String(fmt)) = args.front_mut() {
        let template = fmt.to_str()?;
        if template.contains("\\[") || template.contains("\\<") {
            let core = super::core(lua)?;
            let expanded = core
                .read(|r| {
                    let mut keys = KeyNames::focused(r, &core);
                    if formatted {
                        keys.substitute_format(&template).into_owned()
                    } else {
                        keys.substitute(&template).into_owned()
                    }
                })
                .map_err(|err| super::reentrant(lua, err))?;
            *fmt = lua.create_string(expanded)?;
        }
    }
    let text = if formatted {
        let string: Table = lua.globals().get("string")?;
        string.get::<Function>("format")?.call::<String>(args)?
    } else {
        String::from_lua(args.pop_front().unwrap_or(mlua::Nil), lua)?
    };
    super::update(lua, |cx, _| cx.editor().message_literal(text))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "message", |vm| {
        vm.set("message", vm.lua().create_function(message)?)
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.message(fmt: string, ...: any) -- Shows a message in the echo area and `Messages`.
"#;
