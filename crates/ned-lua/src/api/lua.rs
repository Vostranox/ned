// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `heap` reports KiB and excludes bulk data held in Rust.

use mlua::{Lua, Table, Value};
use ned_base::ErrorKind;
use ned_core::editor::StartupInfo;
use ned_core::registry::{RegisterError, Registrar};
use ned_platform::dirs::Dirs;

use crate::error;
use crate::vm::Shared;

fn heap(lua: &Lua, (): ()) -> mlua::Result<f64> {
    Ok(lua.used_memory() as f64 / 1024.0)
}

/// A test thread waits for Lua to reach `test_signal`.
#[cfg(feature = "test-hooks")]
static TEST_SIGNALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(feature = "test-hooks")]
pub fn test_signals() -> u64 {
    TEST_SIGNALS.load(std::sync::atomic::Ordering::Acquire)
}

/// Use an atomic increment so the signal needs no syscall on an audited thread.
#[cfg(feature = "test-hooks")]
fn test_signal(_: &Lua, (): ()) -> mlua::Result<()> {
    TEST_SIGNALS.fetch_add(1, std::sync::atomic::Ordering::Release);
    Ok(())
}

fn dir(dirs: &Dirs, name: &str) -> Option<String> {
    let path = match name {
        "config" => dirs.config(),
        "state" => dirs.state(),
        "data" => dirs.data(),
        "cache" => dirs.cache(),
        "runtime" => dirs.runtime(),
        _ => return None,
    };
    Some(super::path_string(path))
}

fn dirs(lua: &Lua) -> mlua::Result<Option<Dirs>> {
    super::core(lua)?
        .read(|r| r.editor().ext.get::<Dirs>().cloned())
        .map_err(|err| super::reentrant(lua, err))
}

fn index_by_name(lua: &Lua, get: fn(&Lua, &str) -> mlua::Result<Value>) -> mlua::Result<mlua::Function> {
    lua.create_function(move |lua, (_, key): (Table, Value)| {
        match key.as_string().and_then(|name| name.to_str().ok()) {
            Some(name) => get(lua, &name),
            None => Ok(Value::Nil),
        }
    })
}

fn facts(lua: &Lua, what: &'static str, get: fn(&Lua, &str) -> mlua::Result<Value>) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    let meta = lua.create_table()?;
    meta.set("__index", index_by_name(lua, get)?)?;
    meta.set(
        "__newindex",
        lua.create_function(move |lua, _: mlua::MultiValue| -> mlua::Result<()> {
            Err(error::raise(
                lua,
                ErrorKind::ReadOnly,
                format!("{what} is read-only"),
            ))
        })?,
    )?;
    table.set_metatable(Some(meta))?;
    Ok(table)
}

fn dirs_field(lua: &Lua, key: &str) -> mlua::Result<Value> {
    match dirs(lua)?.and_then(|dirs| dir(&dirs, key)) {
        Some(path) => Ok(Value::String(lua.create_string(path)?)),
        None => Ok(Value::Nil),
    }
}

fn startup_field(lua: &Lua, key: &str) -> mlua::Result<Value> {
    let info = || -> mlua::Result<StartupInfo> {
        Ok(super::core(lua)?
            .read(|r| r.editor().ext.get::<StartupInfo>().copied().unwrap_or_default())
            .unwrap_or_default())
    };
    match key {
        "phase" => Ok(Value::String(lua.create_string(Shared::of(lua)?.units.phase())?)),
        "safe" => Ok(Value::Boolean(info()?.safe)),
        "bare" => Ok(Value::Boolean(info()?.bare)),
        _ => Ok(Value::Nil),
    }
}

const NED_FACTS: [&str; 3] = ["appname", "os", "version"];

/// Namespace installers probe missing fields. Avoid borrowing the editor for those lookups.
fn ned_field(lua: &Lua, key: &str) -> mlua::Result<Value> {
    let fact = match key {
        "os" => std::env::consts::OS.to_owned(),
        "version" => env!("CARGO_PKG_VERSION").to_owned(),
        "appname" => match dirs(lua)? {
            Some(dirs) => dirs.app().to_owned(),
            None => return Ok(Value::Nil),
        },
        _ => return Ok(Value::Nil),
    };
    Ok(Value::String(lua.create_string(fact)?))
}

fn set_ned_field(lua: &Lua, (ned, key, value): (Table, Value, Value)) -> mlua::Result<()> {
    if let Some(name) = key.as_string().and_then(|name| name.to_str().ok())
        && NED_FACTS.contains(&&*name)
    {
        return Err(error::raise(
            lua,
            ErrorKind::ReadOnly,
            format!("ned.{name} is read-only"),
        ));
    }
    ned.raw_set(key, value)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "lua", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("lua")?;
        ns.set("heap", lua.create_function(heap)?)?;
        #[cfg(feature = "test-hooks")]
        ns.set("test_signal", lua.create_function(test_signal)?)?;
        vm.set("dirs", facts(lua, "ned.dirs", dirs_field)?)?;
        vm.set("startup", facts(lua, "ned.startup", startup_field)?)?;
        let ned: Table = lua.globals().get("ned")?;
        let meta = lua.create_table()?;
        meta.set("__index", index_by_name(lua, ned_field)?)?;
        meta.set("__newindex", lua.create_function(set_ned_field)?)?;
        ned.set_metatable(Some(meta))
    })
}
