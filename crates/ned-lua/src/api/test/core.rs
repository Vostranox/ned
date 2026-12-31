// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The driver gets `ned.test`. Only the editor VM gets the `ned.__test` fixtures.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mlua::{FromLuaMulti, IntoLua, IntoLuaMulti, Lua, Table, UserData, UserDataMethods, Variadic};
use ned_base::{CancelToken, ErrorKind};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;

use super::{PendingInterrupt, TestDriver};
use crate::api::timer;
use crate::error;
use crate::vm::{Shared, Vm};

pub(crate) fn add(lua: &Lua, t: &Table, driver: &Rc<dyn TestDriver>) -> mlua::Result<()> {
    let d = driver;
    add_fn(lua, t, d, "keys", |_, d, spec: String| {
        d.keys(&spec).map_err(mlua::Error::runtime)
    })?;
    add_fn(lua, t, d, "replay", |_, d, spec: String| {
        d.replay(&spec).map_err(mlua::Error::runtime)
    })?;
    add_fn(lua, t, d, "type", |_, d, text: String| {
        d.type_text(&text);
        Ok(())
    })?;
    add_fn(lua, t, d, "settle", |_, d, ()| {
        d.settle();
        Ok(())
    })?;
    add_fn(lua, t, d, "advance", |_, d, ms: f64| {
        d.advance(millis(ms)?);
        Ok(())
    })?;
    add_fn(lua, t, d, "interrupt", |_, d, ()| {
        d.interrupt();
        Ok(())
    })?;
    add_fn(lua, t, d, "interrupt_when_busy", |_, d, ms: f64| {
        Ok(Interrupt(d.interrupt_when_busy(millis(ms)?)))
    })?;
    // The mechanism is armed only when the core first enters Lua.
    t.set(
        "interrupt_mechanism",
        lua.create_function(|_, ()| {
            Ok(ned_platform::thread_signal::armed().map(|mechanism| mechanism.to_string()))
        })?,
    )?;
    add_fn(
        lua,
        t,
        d,
        "config",
        |_, d, (source, name): (mlua::LuaString, Option<String>)| {
            Ok(outcome(d.config(
                name.as_deref().unwrap_or("init.lua"),
                &source.as_bytes(),
            )))
        },
    )?;
    add_fn(lua, t, d, "scheme", |_, d, name: String| {
        d.scheme(&name).map_err(mlua::Error::runtime)
    })?;
    add_fn(
        lua,
        t,
        d,
        "file",
        |_, d, (path, contents): (String, mlua::LuaString)| {
            d.file(&path, &contents.as_bytes())
                .map(|written| crate::api::path_string(&written))
                .map_err(mlua::Error::runtime)
        },
    )?;
    add_fn(lua, t, d, "open", |_, d, path: String| {
        d.open(&path).map_err(mlua::Error::runtime)
    })?;
    add_fn(lua, t, d, "root", |_, d, ()| {
        Ok(crate::api::path_string(&d.root()))
    })?;
    add_fn(lua, t, d, "lua", |lua, d, code: String| {
        let value = d.lua(&code).map_err(mlua::Error::runtime)?;
        to_driver(lua, &value)
    })?;
    add_fn(lua, t, d, "buffer", |_, d, name: String| Ok(d.buffer(&name)))?;
    add_fn(lua, t, d, "screen", |_, d, ()| Ok(d.screen()))?;
    add_fn(lua, t, d, "echo", |_, d, ()| Ok(d.echo()))?;
    add_fn(lua, t, d, "expect_screen", |_, d, name: String| {
        d.expect_screen(&name).map_err(mlua::Error::runtime)
    })?;
    add_fn(lua, t, d, "hold_snapshots", |_, d, holding: bool| {
        d.hold_snapshots(holding);
        Ok(())
    })?;
    add_fn(lua, t, d, "record_cursor", |_, d, ()| {
        d.record_cursor();
        Ok(())
    })?;
    add_fn(lua, t, d, "cursor_lines", |_, d, ()| Ok(d.cursor_lines()))?;
    add_fn(lua, t, d, "record_screens", |_, d, ()| {
        d.record_screens();
        Ok(())
    })?;
    add_fn(lua, t, d, "screens", |_, d, ()| Ok(d.screens()))?;
    add_fn(lua, t, d, "record_rows", |_, d, ()| {
        d.record_rows();
        Ok(())
    })?;
    add_fn(lua, t, d, "row_hashes", |_, d, ()| Ok(d.row_hashes()))?;
    add_fn(lua, t, d, "publishes", |_, d, ()| Ok(d.publishes()))?;
    add_fn(lua, t, d, "wakeups", |_, d, ()| Ok(d.wakeups()))?;
    add_fn(
        lua,
        t,
        d,
        "ext",
        |lua, d, (area, call, args): (String, String, Variadic<mlua::Value>)| {
            let args = args.into_iter().map(from_driver).collect::<mlua::Result<_>>()?;
            let value = d.ext(&area, &call, args).map_err(mlua::Error::runtime)?;
            to_driver(lua, &value)
        },
    )
}

fn add_fn<A, R>(
    lua: &Lua,
    t: &Table,
    driver: &Rc<dyn TestDriver>,
    name: &str,
    f: impl Fn(&Lua, &dyn TestDriver, A) -> mlua::Result<R> + 'static,
) -> mlua::Result<()>
where
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    let driver = Rc::clone(driver);
    t.set(
        name,
        lua.create_function(move |lua, args| f(lua, &*driver, args))?,
    )
}

fn millis(ms: f64) -> mlua::Result<Duration> {
    timer::millis(ms)
        .filter(|&d| Instant::now().checked_add(d).is_some())
        .ok_or_else(|| mlua::Error::runtime(format!("{ms:?} is not a duration in milliseconds")))
}

/// Return configuration errors as values so a scenario can check the failure and continue.
fn outcome(result: Result<(), String>) -> (bool, Option<String>) {
    match result {
        Ok(()) => (true, None),
        Err(message) => (false, Some(message)),
    }
}

/// A driver value as plain editor data for `t.ext`. Functions and userdata do not cross.
fn from_driver(value: mlua::Value) -> mlua::Result<Value> {
    Ok(match value {
        mlua::Value::Nil => Value::Nil,
        mlua::Value::Boolean(b) => Value::Bool(b),
        mlua::Value::Integer(i) => Value::Int(i),
        mlua::Value::Number(n) => Value::Num(n),
        mlua::Value::String(s) => Value::Str(Arc::from(s.to_str()?.as_ref())),
        mlua::Value::Table(table) => table_from_driver(&table)?,
        other => {
            return Err(mlua::Error::runtime(format!(
                "t.ext takes plain data, not a {}",
                other.type_name()
            )));
        }
    })
}

/// Inspect keys because Lua 5.4 and LuaJIT disagree on the length of tables with holes.
fn table_from_driver(table: &Table) -> mlua::Result<Value> {
    let mut list = BTreeMap::new();
    let mut other = None;
    for pair in table.pairs::<mlua::Value, mlua::Value>() {
        let (key, item) = pair?;
        if let mlua::Value::Integer(i) = key {
            list.insert(i, item);
        } else {
            let key = describe_key(&key);
            if other.as_ref().is_none_or(|first| key < *first) {
                other = Some(key);
            }
        }
    }
    if list.is_empty() {
        let mut map = BTreeMap::new();
        for pair in table.pairs::<String, mlua::Value>() {
            let (key, item) = pair?;
            map.insert(Arc::from(key), from_driver(item)?);
        }
        return Ok(Value::Map(Rc::new(map)));
    }
    let len = (1..).take_while(|i| list.contains_key(i)).count();
    let beyond = list.keys().find(|&&i| i < 1 || i.unsigned_abs() > len as u64);
    if let Some(key) = beyond.map(i64::to_string).or(other) {
        return Err(mlua::Error::runtime(format!(
            "t.ext takes a list without holes or a map: key {key} beside a list of {len}"
        )));
    }
    let items: mlua::Result<Vec<Value>> = list.into_values().map(from_driver).collect();
    Ok(Value::List(Rc::from(items?)))
}

fn describe_key(key: &mlua::Value) -> String {
    match key {
        mlua::Value::String(s) => format!("{:?}", s.to_string_lossy()),
        mlua::Value::Integer(i) => i.to_string(),
        mlua::Value::Number(n) => n.to_string(),
        other => other.type_name().to_owned(),
    }
}

fn to_driver(lua: &Lua, value: &Value) -> mlua::Result<mlua::Value> {
    match value {
        Value::Nil => Ok(mlua::Nil),
        Value::Bool(b) => Ok(mlua::Value::Boolean(*b)),
        Value::Int(i) => (*i).into_lua(lua),
        Value::Num(n) => Ok(mlua::Value::Number(*n)),
        Value::Str(s) => (&**s).into_lua(lua),
        Value::List(items) => {
            let table = lua.create_table()?;
            for (i, item) in items.iter().enumerate() {
                table.raw_set(i + 1, to_driver(lua, item)?)?;
            }
            Ok(mlua::Value::Table(table))
        }
        Value::Map(map) => {
            let table = lua.create_table()?;
            for (key, item) in map.iter() {
                table.raw_set(&**key, to_driver(lua, item)?)?;
            }
            Ok(mlua::Value::Table(table))
        }
        Value::Handle(handle) => format!("{handle:?}").into_lua(lua),
        Value::Script(r) => format!("{r:?}").into_lua(lua),
    }
}

struct Interrupt(Box<dyn PendingInterrupt>);

impl UserData for Interrupt {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("key", |_, this, ()| Ok(this.0.key().to_owned()));
        methods.add_method("fired", |_, this, ()| Ok(this.0.fired_at().is_some()));
        methods.add_method("ms", |_, this, ()| {
            Ok(this
                .0
                .fired_at()
                .map(|at| Instant::now().duration_since(at).as_secs_f64() * 1e3))
        });
    }
}

/// `stall` deliberately ignores cancellation.
pub fn install_fixtures(vm: &Vm) -> mlua::Result<()> {
    let fixtures = vm.namespace("__test")?;
    let lua = vm.lua();
    fixtures.set("scan", lua.create_function(scan)?)?;
    fixtures.set(
        "panic",
        lua.create_function(|_, message: String| -> mlua::Result<()> { panic!("{message}") })?,
    )?;
    fixtures.set(
        "stall",
        lua.create_async_function(|_, ()| std::future::pending::<mlua::Result<()>>())?,
    )
}

/// Match the cancellation polling interval of long editor operations.
const CHUNK: usize = 1024;

fn scan(lua: &Lua, ms: f64) -> mlua::Result<u64> {
    let limit = millis(ms)?;
    let shared = Shared::of(lua)?;
    let core = shared.core()?;
    let token = shared.running.task().map_or_else(
        || CancelToken::quit_scoped(&core.services().interrupt.quit),
        |task| task.cancel,
    );
    let started = Instant::now();
    let chunk = [0x5a_u8; CHUNK];
    let mut hash = 0_u64;
    let mut chunks = 0_u64;
    while started.elapsed() < limit {
        for byte in chunk {
            hash = hash.rotate_left(5) ^ u64::from(byte);
        }
        std::hint::black_box(hash);
        chunks += 1;
        if token.is_cancelled() {
            return Err(error::raise(
                lua,
                ErrorKind::Quit,
                format!("quit ({}) after {chunks} chunks", core.interrupt_key()),
            ));
        }
    }
    Ok(chunks)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
