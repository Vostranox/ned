// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Blocking reads are allowed only during startup and charged to the running load unit.
//! User code cannot load C modules or bytecode.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use mlua::{Function, IntoLuaMulti, Lua, MultiValue, Table};
use ned_base::ErrorKind;
use ned_core::registry::{RegisterError, Registrar};

use crate::vm::Shared;
use crate::{error, require};

const REMOVED: &[(&str, &[&str])] = &[
    (
        "os",
        &["execute", "exit", "remove", "rename", "tmpname", "setlocale"],
    ),
    (
        "io",
        &[
            "popen", "read", "write", "input", "output", "tmpfile", "stdin", "stdout", "stderr",
        ],
    ),
];

const DEBUG_KEPT: [&str; 2] = ["traceback", "getinfo"];

const HANDLE_READS: [(&str, &str); 2] = [("read", "file:read"), ("seek", "file:seek")];

pub(crate) fn apply(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<()> {
    remove_unsafe(lua)?;
    strip_debug(lua)?;
    text_only_loading(lua)?;
    startup_only_files(lua, shared)?;
    startup_only_handles(lua, shared)?;
    startup_only_search(lua, shared)?;
    print_to_messages(lua)?;
    require::apply(lua, shared)
}

/// A full stdout pipe could block the core. Use the log if a callback holds the editor.
fn print_to_messages(lua: &Lua) -> mlua::Result<()> {
    let tostring: Function = lua.globals().get("tostring")?;
    let print = lua.create_function(move |lua, args: MultiValue| {
        let mut line = String::new();
        for (i, arg) in args.into_iter().enumerate() {
            if i > 0 {
                line.push('\t');
            }
            line.push_str(&tostring.call::<mlua::LuaString>(arg)?.to_string_lossy());
        }
        let line: Arc<str> = Arc::from(line);
        let logged = Arc::clone(&line);
        if crate::api::update(lua, move |cx, _| cx.editor().messages.push(line)).is_err() {
            tracing::info!(target: "ned_lua", "print: {logged}");
        }
        Ok(())
    })?;
    lua.globals().set("print", print)
}

fn remove_unsafe(lua: &Lua) -> mlua::Result<()> {
    let globals = lua.globals();
    for (library, names) in REMOVED {
        let table: Table = globals.get(*library)?;
        for name in *names {
            table.set(*name, mlua::Nil)?;
        }
    }
    globals.set("dofile", mlua::Nil)?;
    globals.set("loadfile", mlua::Nil)
}

/// Strips `debug` to `traceback` and `getinfo` in place: `package.loaded.debug`, which `require "debug"`
/// returns, is the same table.
fn strip_debug(lua: &Lua) -> mlua::Result<()> {
    let debug: Table = lua.globals().get("debug")?;
    let names = debug
        .pairs::<mlua::Value, mlua::Value>()
        .map(|pair| pair.map(|(name, _)| name))
        .collect::<mlua::Result<Vec<_>>>()?;
    for name in names {
        let kept = name
            .as_string()
            .is_some_and(|name| DEBUG_KEPT.iter().any(|kept| *name.as_bytes() == *kept.as_bytes()));
        if !kept {
            debug.raw_set(name, mlua::Nil)?;
        }
    }
    Ok(())
}

fn text_only_loading(lua: &Lua) -> mlua::Result<()> {
    let globals = lua.globals();
    let load: Function = globals.get("load")?;
    globals.set("load", text_only(lua, load)?)?;
    #[cfg(feature = "luajit")]
    // LuaJIT's `loadstring` detects bytecode by itself; `load` covers what it is for.
    globals.set("loadstring", mlua::Nil)?;
    Ok(())
}

fn startup_only_files(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<()> {
    let io: Table = lua.globals().get("io")?;
    let open: Function = io.get("open")?;
    io.set("open", startup_only_open(lua, shared, open)?)?;
    let lines: Function = io.get("lines")?;
    let lines = startup_only_lines(lua, shared, "io.lines", lines)?;
    io.set("lines", needs_file(lua, "io.lines", lines)?)?;
    let close: Function = io.get("close")?;
    // With no argument, `io.close` would close the process's standard output.
    io.set("close", needs_file(lua, "io.close", close)?)
}

/// File handles can outlive the startup unit that opened them.
fn startup_only_handles(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<()> {
    let handle: Table = lua.named_registry_value("FILE*")?;
    let methods: Table = handle.raw_get("__index")?;
    for (method, name) in HANDLE_READS {
        let read: Function = methods.raw_get(method)?;
        methods.raw_set(method, startup_only(lua, shared, name, read)?)?;
    }
    let lines: Function = methods.raw_get("lines")?;
    methods.raw_set("lines", startup_only_lines(lua, shared, "file:lines", lines)?)
}

fn startup_only_search(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<()> {
    let package: Table = lua.globals().get("package")?;
    package.set("loadlib", mlua::Nil)?;
    let searchpath: Function = package.get("searchpath")?;
    package.set(
        "searchpath",
        startup_only(lua, shared, "package.searchpath", searchpath)?,
    )
}

/// Forces `load` to use text mode because malformed bytecode can crash PUC Lua.
fn text_only(lua: &Lua, load: Function) -> mlua::Result<Function> {
    lua.create_function(move |lua, args: MultiValue| {
        let mut args = args.into_vec();
        if let Some(mode) = args.get(2).and_then(mlua::Value::as_string)
            && !mode.to_string_lossy().contains('t')
        {
            return (mlua::Nil, "binary chunks are not allowed").into_lua_multi(lua);
        }
        if args.len() < 3 {
            args.resize(3, mlua::Nil);
        }
        args[2] = mlua::Value::String(lua.create_string("t")?);
        load.call::<MultiValue>(MultiValue::from_vec(args))
    })
}

fn timed(shared: &Shared, f: &Function, args: MultiValue) -> mlua::Result<MultiValue> {
    let started = Instant::now();
    let result = f.call::<MultiValue>(args);
    shared.units.account_io(started.elapsed());
    result
}

fn startup_only(lua: &Lua, shared: &Rc<Shared>, name: &'static str, f: Function) -> mlua::Result<Function> {
    let shared = Rc::clone(shared);
    lua.create_function(move |lua, args: MultiValue| {
        if !shared.units.startup() {
            return Err(after_startup(lua, name));
        }
        timed(&shared, &f, args)
    })
}

/// Guard the returned iterator too. It can outlive startup.
fn startup_only_lines(
    lua: &Lua,
    shared: &Rc<Shared>,
    name: &'static str,
    lines: Function,
) -> mlua::Result<Function> {
    let shared = Rc::clone(shared);
    lua.create_function(move |lua, args: MultiValue| {
        if !shared.units.startup() {
            return Err(after_startup(lua, name));
        }
        let mut results = timed(&shared, &lines, args)?.into_vec();
        if let Some(mlua::Value::Function(iterator)) = results.first().cloned() {
            results[0] = mlua::Value::Function(startup_only(lua, &shared, name, iterator)?);
        }
        Ok(MultiValue::from_vec(results))
    })
}

/// Without a file argument Lua would use a standard stream.
fn needs_file(lua: &Lua, name: &'static str, f: Function) -> mlua::Result<Function> {
    lua.create_function(move |lua, args: MultiValue| {
        if args.front().is_none_or(mlua::Value::is_nil) {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("{name} needs a file: the standard streams are not available"),
            ));
        }
        f.call::<MultiValue>(args)
    })
}

fn startup_only_open(lua: &Lua, shared: &Rc<Shared>, open: Function) -> mlua::Result<Function> {
    let shared = Rc::clone(shared);
    lua.create_function(move |lua, (path, mode): (mlua::Value, Option<String>)| {
        if !shared.units.startup() {
            return Err(after_startup(lua, "io.open"));
        }
        let mode = mode.unwrap_or_else(|| "r".to_owned());
        if !mode.starts_with('r') || mode.contains('+') {
            return Err(error::raise(
                lua,
                ErrorKind::PermissionDenied,
                format!("io.open: startup files may only read (mode {mode:?})"),
            ));
        }
        timed(&shared, &open, (path, mode).into_lua_multi(lua)?)
    })
}

fn after_startup(lua: &Lua, name: &str) -> mlua::Error {
    error::raise(
        lua,
        ErrorKind::Unsupported,
        format!("{name} works only while startup files load; use ned.fs"),
    )
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
