// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use mlua::{Function, Lua, Table};
use ned_base::{CommandId, ErrorKind, UnitId};
use ned_core::keymap::describe::KeyNames;
use ned_core::mode::ModeKind;
use ned_core::option::def;
use ned_core::registry::{Defs, RegisterError, Registrar};
use ned_core::{CmdFlags, CommandDef, Handler};

use crate::error;

/// Owned placeholders are lazy command stubs. Unowned ones reserve names, even after rollback.
/// An alias counts only while its target does.
pub(crate) fn is_defined(commands: &Defs<CommandId, CommandDef>, def: &CommandDef) -> bool {
    let mut def = def;
    // The bound guards against cycles in a broken registry.
    for _ in 0..commands.len() {
        let Handler::Alias(alias) = &def.handler else {
            return !(def.flags.contains(CmdFlags::PLACEHOLDER) && def.owner == UnitId::default());
        };
        match commands.get(alias.target) {
            Some(target) => def = target,
            None => return false,
        }
    }
    false
}

fn command(lua: &Lua, name: &str) -> mlua::Result<Option<Table>> {
    let core = super::core(lua)?;
    let found = core
        .read(|r| {
            let ed = r.editor();
            let commands = &ed.reg.commands;
            let def = commands
                .get(commands.id(name)?)
                .filter(|def| is_defined(commands, def))?;
            let flags: Vec<String> = def
                .flags
                .iter_names()
                .map(|(flag, _)| flag.to_ascii_lowercase())
                .collect();
            Some((
                KeyNames::focused(r, &core).substitute(&def.doc).into_owned(),
                flags,
            ))
        })
        .map_err(|err| super::reentrant(lua, err))?;
    let Some((doc, flags)) = found else {
        return Ok(None);
    };
    let table = lua.create_table()?;
    table.set("kind", "command")?;
    table.set("name", name)?;
    table.set("doc", doc)?;
    table.set("flags", flags)?;
    Ok(Some(table))
}

fn mode(lua: &Lua, name: &str) -> mlua::Result<Option<Table>> {
    let found = super::core(lua)?
        .read(|r| {
            let modes = &r.editor().reg.modes;
            let def = modes.get(modes.id(name)?)?;
            let parent = def.parent.and_then(|p| modes.get(p)).map(|p| p.name.to_string());
            let kind = match def.kind {
                ModeKind::Major => "major",
                ModeKind::Minor { .. } => "minor",
            };
            Some((kind, parent, def.lighter.as_deref().map(str::to_owned)))
        })
        .map_err(|err| super::reentrant(lua, err))?;
    let Some((kind, parent, lighter)) = found else {
        return Ok(None);
    };
    let table = lua.create_table()?;
    table.set("kind", "mode")?;
    table.set("name", name)?;
    table.set("type", kind)?;
    table.set("parent", parent)?;
    table.set("lighter", lighter)?;
    Ok(Some(table))
}

fn face(lua: &Lua, name: &str) -> mlua::Result<Option<Table>> {
    let known = super::core(lua)?
        .read(|r| r.editor().reg.faces.id(name).is_some())
        .map_err(|err| super::reentrant(lua, err))?;
    if !known {
        return Ok(None);
    }
    let table = lua.create_table()?;
    table.set("kind", "face")?;
    table.set("name", name)?;
    Ok(Some(table))
}

fn option(lua: &Lua, name: &str) -> mlua::Result<Option<Table>> {
    let known = super::core(lua)?
        .read(|r| {
            let ed = r.editor();
            ed.reg
                .options
                .id(name)
                .is_some_and(|id| def::live(ed, id).is_some())
        })
        .map_err(|err| super::reentrant(lua, err))?;
    if !known {
        return Ok(None);
    }
    let info: Function = lua
        .globals()
        .get::<Table>("ned")?
        .get::<Table>("option")?
        .get("info")?;
    let table: Option<Table> = info.call(name)?;
    if let Some(table) = &table {
        table.set("kind", "option")?;
        table.set("name", name)?;
    }
    Ok(table)
}

fn describe(lua: &Lua, (kind, name): (String, String)) -> mlua::Result<Option<Table>> {
    match kind.as_str() {
        "command" => command(lua, &name),
        "option" => option(lua, &name),
        "mode" => mode(lua, &name),
        "face" => face(lua, &name),
        other => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("ned.help.describe: unknown kind {other:?} (command, option, mode, face)"),
        )),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "help", |vm| {
        let lua = vm.lua();
        let help = vm.namespace("help")?;
        help.set("describe", lua.create_function(describe)?)
    })
}
