// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Dispatch advice in Lua so wrapped functions can yield. Replace the entire chain
//! on changes so calls in progress keep their original advice.

use std::rc::Rc;

use mlua::{Function, Lua, Table};
use ned_base::ErrorKind;
use ned_core::registry::{RegisterError, Registrar};

use super::refuse_unknown;
use crate::error;
use crate::vm::Shared;

const HOWS: [&str; 6] = [
    "before",
    "after",
    "around",
    "override",
    "filter_args",
    "filter_return",
];

const FIELDS: [&str; 7] = [
    "before",
    "after",
    "around",
    "override",
    "filter_args",
    "filter_return",
    "priority",
];

const CHUNK: &str = "=ned.advice";

const CHAINS: &str = "ned.advice.chains";

/// Weak keys let replaced dispatchers be collected.
const DISPATCHERS: &str = "ned.advice.dispatchers";

const DISPATCHER: &str = "ned.advice.dispatcher";

/// LuaJIT lacks `table.pack` and `table.unpack`.
const DISPATCH: &str = r#"
local chains = ...
local pack = table.pack or function(...)
  return { n = select('#', ...), ... }
end
local unpack = table.unpack or unpack
return function(slot, original)
  return function(...)
    local entries = chains[slot]
    if entries == nil then
      return original(...)
    end
    local function call(i, ...)
      local e = entries[i]
      if not e then
        return original(...)
      end
      local how, f = e.how, e.fn
      if how == "before" then
        f(...)
        return call(i + 1, ...)
      elseif how == "after" then
        local results = pack(call(i + 1, ...))
        f(...)
        return unpack(results, 1, results.n)
      elseif how == "around" then
        return f(function(...) return call(i + 1, ...) end, ...)
      elseif how == "override" then
        return f(...)
      elseif how == "filter_args" then
        return call(i + 1, f(...))
      else
        return f(call(i + 1, ...))
      end
    end
    return call(1, ...)
  end
end
"#;

fn slot(module: &str, name: &str) -> String {
    format!("{module}\0{name}")
}

fn module_table(lua: &Lua, module: &str) -> mlua::Result<Table> {
    let require: Function = lua.globals().get("require")?;
    match require.call::<mlua::Value>(module)? {
        mlua::Value::Table(table) => Ok(table),
        _ => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("module {module} is no table of functions"),
        )),
    }
}

/// Reloading a module can replace its table, so check the current function for a dispatcher.
fn install_dispatcher(lua: &Lua, module: &str, name: &str, table: &Table) -> mlua::Result<()> {
    let current = match table.get::<mlua::Value>(name)? {
        mlua::Value::Function(f) => f,
        _ => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("module {module} has no function {name}"),
            ));
        }
    };
    let dispatchers: Table = lua.named_registry_value(DISPATCHERS)?;
    let key = slot(module, name);
    if let Some(info) = dispatchers.raw_get::<Option<Table>>(&current)?
        && info.raw_get::<String>("slot")? == key
    {
        return Ok(());
    }
    let make: Function = lua.named_registry_value(DISPATCHER)?;
    let dispatcher: Function = make.call((key.as_str(), current.clone()))?;
    let info = lua.create_table()?;
    info.raw_set("slot", key)?;
    info.raw_set("original", current)?;
    dispatchers.raw_set(&dispatcher, info)?;
    table.set(name, dispatcher)
}

fn chain(lua: &Lua, slot: &str) -> mlua::Result<Vec<Table>> {
    let chains: Table = lua.named_registry_value(CHAINS)?;
    match chains.raw_get::<Option<Table>>(slot)? {
        Some(entries) => entries.sequence_values::<Table>().collect(),
        None => Ok(Vec::new()),
    }
}

fn set_chain(lua: &Lua, slot: &str, entries: &[Table]) -> mlua::Result<()> {
    let chains: Table = lua.named_registry_value(CHAINS)?;
    if entries.is_empty() {
        return chains.raw_set(slot, mlua::Nil);
    }
    let list = lua.create_table_with_capacity(entries.len(), 0)?;
    for entry in entries {
        list.raw_push(entry.clone())?;
    }
    chains.raw_set(slot, list)
}

fn drop_advice(lua: &Lua, slot: &str, drop: impl Fn(&Table) -> mlua::Result<bool>) -> mlua::Result<bool> {
    let entries = chain(lua, slot)?;
    let mut kept = Vec::with_capacity(entries.len());
    for entry in entries.iter() {
        if !drop(entry)? {
            kept.push(entry.clone());
        }
    }
    if kept.len() == entries.len() {
        return Ok(false);
    }
    set_chain(lua, slot, &kept)?;
    Ok(true)
}

/// Rolls back a unit's advice without removing the function's dispatcher.
fn forget(shared: &Shared, slot: &str, advice: &Table) {
    let gone = shared
        .lua()
        .and_then(|lua| drop_advice(&lua, slot, |entry| Ok(entry == advice)));
    if let Err(err) = gone {
        tracing::debug!(target: "ned_lua", "rolling back advice: {err}");
    }
}

fn add(lua: &Lua, (module, name, spec): (String, String, Table)) -> mlua::Result<()> {
    refuse_unknown(lua, &spec, &FIELDS, "ned.advice.add")?;
    let mut given = Vec::new();
    for how in HOWS {
        if let Some(f) = spec.get::<Option<Function>>(how)? {
            given.push((how, f));
        }
    }
    let (Some((how, func)), None) = (given.pop(), given.pop()) else {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "a piece of advice needs exactly one of before, after, around, override, filter_args and \
             filter_return",
        ));
    };
    let priority = spec.get::<Option<i64>>("priority")?.unwrap_or(0);
    let table = module_table(lua, &module)?;
    install_dispatcher(lua, &module, &name, &table)?;
    let advice = lua.create_table_with_capacity(0, 3)?;
    advice.raw_set("how", how)?;
    advice.raw_set("fn", func)?;
    advice.raw_set("priority", priority)?;
    // Higher priority wraps lower. Newest wins ties.
    let slot = slot(&module, &name);
    let mut entries = chain(lua, &slot)?;
    let mut at = entries.len();
    for (i, entry) in entries.iter().enumerate() {
        if entry.raw_get::<i64>("priority")? <= priority {
            at = i;
            break;
        }
    }
    entries.insert(at, advice.clone());
    set_chain(lua, &slot, &entries)?;
    let shared = Shared::of(lua)?;
    if let Some(unit) = shared.units.recording() {
        let owner = Rc::clone(&shared);
        super::update(lua, |cx, _| {
            cx.editor()
                .units
                .record(unit, Box::new(move |_| forget(&owner, &slot, &advice)));
        })?;
    }
    Ok(())
}

/// Restore the original only if the field still holds this slot's dispatcher.
fn remove(lua: &Lua, (module, name, func): (String, String, Function)) -> mlua::Result<bool> {
    let slot = slot(&module, &name);
    let removed = drop_advice(lua, &slot, |entry| {
        Ok(entry
            .raw_get::<Option<Function>>("fn")?
            .is_some_and(|f| f == func))
    })?;
    if removed && chain(lua, &slot)?.is_empty() {
        let table = module_table(lua, &module)?;
        let dispatchers: Table = lua.named_registry_value(DISPATCHERS)?;
        if let mlua::Value::Function(current) = table.raw_get::<mlua::Value>(name.as_str())?
            && let Some(info) = dispatchers.raw_get::<Option<Table>>(current)?
            && info.raw_get::<String>("slot")? == slot
        {
            table.raw_set(name, info.raw_get::<Function>("original")?)?;
        }
    }
    Ok(removed)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "advice", |vm| {
        let lua = vm.lua();
        let chains = lua.create_table()?;
        lua.set_named_registry_value(CHAINS, &chains)?;
        let dispatchers = lua.create_table()?;
        let weak_keys = lua.create_table()?;
        weak_keys.raw_set("__mode", "k")?;
        dispatchers.set_metatable(Some(weak_keys))?;
        lua.set_named_registry_value(DISPATCHERS, dispatchers)?;
        let make: Function = lua.load(DISPATCH).set_name(CHUNK).call(chains)?;
        lua.set_named_registry_value(DISPATCHER, make)?;
        let advice: Table = vm.namespace("advice")?;
        advice.set("add", lua.create_function(add)?)?;
        advice.set("remove", lua.create_function(remove)?)
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.advice.add(module: string, name: string, spec: {before?: function, after?: function, around?: function, override?: function, filter_args?: function, filter_return?: function, priority?: integer}) -- Wrap function `name` of module `module`; the higher `priority` is the outer advice.
fn ned.advice.remove(module: string, name: string, fn: function): boolean -- Remove the advice `fn` from function `name` of module `module`.
"#;
