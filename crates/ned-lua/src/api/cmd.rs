// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! `ned.cmd` resolves handles on lookup so a misspelled command fails while loading
//! the key file. Owned placeholders have handles too.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use mlua::{AnyUserData, Function, Lua, MetaMethod, Table, UserData, UserDataFields, UserDataMethods};
use ned_base::ErrorKind;
use ned_core::command::Prefix;
use ned_core::editor::Editor;
use ned_core::keymap::Binding;
use ned_core::keymap::describe::KeyNames;
use ned_core::keymap::map::{CommandCall, PrefixScale};
use ned_core::lua_syntax::field_name;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use std::collections::HashSet;

use super::refuse_unknown;
use crate::convert;
use crate::error::{self, ApiError};
use crate::vm::Shared;

#[derive(Default)]
struct Namespaces {
    commands: usize,
    paths: HashSet<Arc<str>>,
}

impl Namespaces {
    fn contains(ed: &mut Editor, path: &str) -> bool {
        let commands = ed.reg.commands.len();
        let stale = ed.ext.get::<Namespaces>().is_none_or(|n| n.commands != commands);
        if stale {
            let mut paths = HashSet::new();
            for (_, def) in ed.reg.commands.iter() {
                let name = &*def.name;
                for (at, _) in name.match_indices('.') {
                    paths.insert(Arc::from(&name[..at]));
                }
            }
            ed.ext.insert(Namespaces { commands, paths });
        }
        ed.ext.get::<Namespaces>().is_some_and(|n| n.paths.contains(path))
    }
}

enum Found {
    Command,
    Namespace,
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CmdHandle {
    pub(crate) name: Arc<str>,
    pub(crate) prefix: Option<PrefixScale>,
    pub(crate) args: Option<Arc<[Value]>>,
}

impl CmdHandle {
    pub(crate) fn binding(&self) -> Binding {
        Binding::Command(CommandCall {
            name: Arc::clone(&self.name),
            args: self.args.clone(),
            prefix: self.prefix,
            repeat: None,
        })
    }
}

impl UserData for CmdHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("name", |_, this| Ok(this.name.to_string()));
        fields.add_field_method_get("doc", |lua, this| {
            let core = super::core(lua)?;
            core.read(|r| {
                let ed = r.editor();
                let commands = &ed.reg.commands;
                let def = commands.id(&this.name).and_then(|id| commands.get(id))?;
                let line = def.doc.lines().next().unwrap_or_default();
                Some(KeyNames::focused(r, &core).substitute(line).into_owned())
            })
            .map_err(|err| super::reentrant(lua, err))
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("with", |lua, this, spec: Table| with(lua, this, &spec));
        methods.add_meta_method(MetaMethod::Index, |lua, this, key: String| {
            index(lua, &this.name, &key)
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            Ok(match (this.prefix, &this.args) {
                (None, None) => format!("ned.cmd.{}", this.name),
                _ => format!("ned.cmd.{}:with{{…}}", this.name),
            })
        });
        methods.add_meta_method(MetaMethod::Eq, |_, this, other: AnyUserData| {
            Ok(other.borrow::<CmdHandle>().is_ok_and(|other| *other == *this))
        });
    }
}

fn with(lua: &Lua, this: &CmdHandle, spec: &Table) -> mlua::Result<CmdHandle> {
    refuse_unknown(lua, spec, &["prefix", "args"], "handle:with")?;
    let mut call = this.clone();
    if let Some(prefix) = spec.get::<Option<mlua::Value>>("prefix")? {
        call.prefix = Some(super::command::prefix_scale_of(lua, prefix)?);
    }
    if let Some(args) = spec.get::<Option<Table>>("args")? {
        call.args = Some(super::command::script_values(lua, &args)?);
    }
    Ok(call)
}

fn index(lua: &Lua, path: &str, key: &str) -> mlua::Result<mlua::Value> {
    let full: Arc<str> = if path.is_empty() {
        Arc::from(key)
    } else {
        Arc::from(format!("{path}.{key}"))
    };
    let found = super::update(lua, |cx, _| {
        let ed = cx.editor();
        let commands = &ed.reg.commands;
        let defined = commands
            .id(&full)
            .and_then(|id| commands.get(id))
            .is_some_and(|def| super::help::is_defined(commands, def));
        if defined {
            Found::Command
        } else if Namespaces::contains(ed, &full) {
            Found::Namespace
        } else {
            Found::Unknown
        }
    })?;
    let value = match found {
        Found::Command => lua.create_userdata(CmdHandle {
            name: full,
            prefix: None,
            args: None,
        })?,
        Found::Namespace => {
            let space: Function = lua.named_registry_value(SPACE)?;
            return space.call(&*full);
        }
        Found::Unknown => {
            // The position is the indexing code's, past the namespaces' own `__index`.
            let at = error::caller_outside(lua, CHUNK);
            return Err(mlua::Error::external(ApiError::new(
                ErrorKind::NotFound,
                format!("{at}no command `{full}` (ned.cmd.{full})"),
            )));
        }
    };
    Ok(mlua::Value::UserData(value))
}

pub(crate) fn handle_of(value: &mlua::Value) -> Option<CmdHandle> {
    match value {
        mlua::Value::UserData(data) => data.borrow::<CmdHandle>().ok().map(|h| h.clone()),
        _ => None,
    }
}

pub(crate) const STUBS: &str = r#"
class ned.CmdHandle -- A command's handle (`ned.cmd.edit.kill_word`): a binding, and callable in a task as `handle{prefix, args}`.
field ned.CmdHandle.name: string -- The command's name.
field ned.CmdHandle.doc: string -- The first line of the command's documentation.
fn ned.CmdHandle:with(spec: {prefix?: integer|"C-u", args?: any[]}): ned.CmdHandle -- A call value for bindings: the arguments to pass and how the typed prefix argument is scaled (`prefix = -1` negates it).
"#;

pub fn stubs_file(ed: &Editor) -> String {
    let mut spaces: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (id, def) in ed.reg.commands.iter() {
        if ed.reg.commands.id(&def.name) != Some(id) || !super::help::is_defined(&ed.reg.commands, def) {
            continue;
        }
        let name = &*def.name;
        let (space, leaf) = name.rsplit_once('.').unwrap_or(("", name));
        let doc = def.doc.lines().next().unwrap_or_default();
        spaces
            .entry(space.to_owned())
            .or_default()
            .insert(leaf.to_owned(), format!("ned.CmdHandle # {doc}"));
        let mut path = space;
        while !path.is_empty() {
            let (parent, child) = path.rsplit_once('.').unwrap_or(("", path));
            spaces
                .entry(parent.to_owned())
                .or_default()
                .entry(child.to_owned())
                .or_insert_with(|| class_name(path));
            path = parent;
        }
    }
    let mut out = String::from(
        "---@meta\n-- The command handles of `ned.cmd`. Generated by `ned-editor --gen-meta` and `cargo \
         xtask stubs` from the registry: do not edit.\n",
    );
    for (space, fields) in &spaces {
        let _ = writeln!(out, "\n---@class {}", class_name(space));
        for (field, ty) in fields {
            let _ = writeln!(out, "---@field {} {ty}", field_name(field));
        }
    }
    out
}

fn class_name(path: &str) -> String {
    if path.is_empty() {
        "ned.cmd".to_owned()
    } else {
        format!("ned.cmd.{path}")
    }
}

const CHUNK: &str = "=ned.cmd";

const SPACE: &str = "ned.cmd.space";

/// Keep namespace tables empty so every lookup checks the registry's change count.
/// Never cache misses, which must report the current caller's line.
const SPACES: &str = r#"
local resolve, changes = ...
local spaces, seen, found_in = {}, changes(), {}
local function read_only()
  error("ned.cmd is read-only: define commands with ned.command.define", 2)
end
local function space(path)
  local found = spaces[path]
  if found == nil then
    found = setmetatable({}, {
      __index = function(_, key)
        local now = changes()
        if now ~= seen then
          seen, found_in = now, {}
        end
        local hits = found_in[path]
        if hits == nil then
          hits = {}
          found_in[path] = hits
        end
        local value = hits[key]
        if value == nil then
          value = resolve(path, key)
          hits[key] = value
        end
        return value
      end,
      __newindex = read_only,
      __tostring = function() return path == "" and "ned.cmd" or "ned.cmd." .. path end,
    })
    spaces[path] = found
  end
  return found
end
return space
"#;

/// Keep `__call` in Lua so the caller can yield while the command runs.
const CALL: &str = r#"
local call_of = ...
return function(handle, opts)
  opts = opts or {}
  for field in pairs(opts) do
    if field ~= "args" and field ~= "prefix" then
      error(("a command handle's call takes `args` and `prefix`, not `%s`"):format(tostring(field)), 2)
    end
  end
  local args, prefix = call_of(handle, opts.args, opts.prefix)
  return ned.command.run(handle.name, args, { prefix = prefix })
end
"#;

/// Explicit arguments replace the handle's defaults. Its prefix scale still applies.
fn call_of(
    lua: &Lua,
    (handle, args, prefix): (AnyUserData, Option<Table>, mlua::Value),
) -> mlua::Result<(Option<Table>, mlua::Value)> {
    let handle = handle.borrow::<CmdHandle>()?;
    let args = match (args, &handle.args) {
        (Some(given), _) => Some(given),
        (None, Some(kept)) => {
            let shared = Shared::of(lua)?;
            let table = lua.create_table_with_capacity(kept.len(), 0)?;
            for value in kept.iter() {
                table.push(convert::to_lua(lua, &shared, value)?)?;
            }
            Some(table)
        }
        (None, None) => None,
    };
    let prefix = match handle.prefix {
        None => prefix,
        Some(scale) => lua_prefix(lua, scale.apply(super::command::prefix_of(lua, prefix)?))?,
    };
    Ok((args, prefix))
}

fn lua_prefix(lua: &Lua, prefix: Prefix) -> mlua::Result<mlua::Value> {
    Ok(match prefix {
        Prefix::None => mlua::Value::Nil,
        Prefix::Number(n) => mlua::Value::Integer(n),
        Prefix::Minus => mlua::Value::String(lua.create_string("-")?),
        Prefix::Universal(_) => mlua::Value::Table(lua.create_sequence_from([prefix.numeric()])?),
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let counter = reg.editor().reg.commands.changes();
    super::install_with(reg, "cmd", |vm| {
        let lua = vm.lua();
        let call_of = lua.create_function(call_of)?;
        let call: Function = lua.load(CALL).set_name(CHUNK).call(call_of)?;
        let sample = lua.create_userdata(CmdHandle {
            name: Arc::from(""),
            prefix: None,
            args: None,
        })?;
        // Every handle shares its type's metatable.
        sample.metatable()?.set("__call", call)?;
        let resolve = lua.create_function(|lua, (path, key): (String, String)| index(lua, &path, &key))?;
        let changes = lua.create_function(move |_, ()| Ok(counter.get()))?;
        let space: Function = lua.load(SPACES).set_name(CHUNK).call((resolve, changes))?;
        lua.set_named_registry_value(SPACE, &space)?;
        vm.set("cmd", space.call::<Table>("")?)
    })
}
