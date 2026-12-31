// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Conversions preserve shared tables. Cycles and tables beyond the copy limits cross
//! by reference because Lua's interrupt hook cannot interrupt Rust.

use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::Arc;

use mlua::serde::DeserializeOptions;
use mlua::{FromLua, IntoLua, Lua, LuaSerdeExt, MultiValue, RegistryKey, Table};
use ned_base::{BufferId, ColumnUnit, ErrorKind, FaceId, Payload, Pos, ViewId, WireId};
use ned_core::edit::commit::BufferChange;
use ned_core::editor::Editor;
use ned_core::option::{TAB_WIDTH, opt};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Handle, Value};

use crate::api::anchor::Anchor;
use crate::api::buffer::Buffer;
use crate::api::view::View;
use crate::callable::{Convention, Held, LuaFn};
use crate::error;
use crate::vm::Shared;

pub fn to_json(lua: &Lua, value: mlua::Value) -> mlua::Result<serde_json::Value> {
    use serde_json::Value as Json;

    let options = DeserializeOptions::new().detect_mixed_tables(true);
    let mut json: Json = lua.from_value_with(value.clone(), options)?;
    // mlua trusts the array metatable even after Lua adds keys. Keep that tag so an
    // empty array survives a round trip, but check the keys against the encoded length.
    let mlua::Value::Table(root) = value else {
        return Ok(json);
    };
    let mut pending = vec![(root, &json)];
    while let Some((table, encoded)) = pending.pop() {
        match encoded {
            Json::Array(items) => {
                for pair in table.pairs::<mlua::Value, mlua::Value>() {
                    let (key, child) = pair?;
                    let index = wire(&key)
                        .and_then(|n| usize::try_from(n).ok())
                        .and_then(|n| n.checked_sub(1));
                    let Some(item) = index.and_then(|i| items.get(i)) else {
                        return Err(error::failed(
                            ErrorKind::InvalidArgument,
                            "a JSON list has extra keys",
                        ));
                    };
                    if let mlua::Value::Table(child) = child {
                        pending.push((child, item));
                    }
                }
            }
            Json::Object(fields) => {
                for (name, item) in fields {
                    if (item.is_array() || item.is_object())
                        && let mlua::Value::Table(child) = table.raw_get::<mlua::Value>(name.as_str())?
                    {
                        pending.push((child, item));
                    }
                }
            }
            _ => {}
        }
    }
    // Lua tables have no key order. Keep journal records and API replies stable across runs.
    json.sort_all_objects();
    Ok(json)
}

/// Tables nested deeper than this cross by reference.
const MAX_DEPTH: usize = 32;

const MAX_ENTRIES: usize = 10_000;

pub(crate) fn to_lua(lua: &Lua, shared: &Shared, value: &Value) -> mlua::Result<mlua::Value> {
    ToLua {
        lua,
        shared,
        tables: HashMap::new(),
    }
    .value(value)
}

/// Reuse tables by address to avoid exponentially many copies of shared children.
struct ToLua<'a> {
    lua: &'a Lua,
    shared: &'a Shared,
    tables: HashMap<*const c_void, Table>,
}

impl ToLua<'_> {
    fn value(&mut self, value: &Value) -> mlua::Result<mlua::Value> {
        let lua = self.lua;
        match value {
            Value::Nil => Ok(mlua::Nil),
            Value::Bool(b) => Ok(mlua::Value::Boolean(*b)),
            Value::Int(i) => (*i).into_lua(lua),
            Value::Num(n) => Ok(mlua::Value::Number(*n)),
            Value::Str(s) => lua.create_string(&**s).map(mlua::Value::String),
            Value::List(items) => {
                let address = Rc::as_ptr(items).cast::<c_void>();
                if let Some(table) = self.tables.get(&address) {
                    return Ok(mlua::Value::Table(table.clone()));
                }
                let table = lua.create_table_with_capacity(items.len(), 0)?;
                self.tables.insert(address, table.clone());
                for (i, item) in items.iter().enumerate() {
                    table.raw_set(i + 1, self.value(item)?)?;
                }
                Ok(mlua::Value::Table(table))
            }
            Value::Map(map) => {
                let address = Rc::as_ptr(map).cast::<c_void>();
                if let Some(table) = self.tables.get(&address) {
                    return Ok(mlua::Value::Table(table.clone()));
                }
                let table = lua.create_table_with_capacity(0, map.len())?;
                self.tables.insert(address, table.clone());
                for (key, item) in map.iter() {
                    table.raw_set(&**key, self.value(item)?)?;
                }
                Ok(mlua::Value::Table(table))
            }
            Value::Handle(handle) => handle_to_lua(lua, handle),
            Value::Script(r) => Ok(self.shared.held.value(r).unwrap_or(mlua::Nil)),
        }
    }
}

pub(crate) fn args_to_lua(lua: &Lua, shared: &Shared, args: &[Value]) -> mlua::Result<MultiValue> {
    args.iter().map(|arg| to_lua(lua, shared, arg)).collect()
}

pub(crate) fn from_lua(shared: &Rc<Shared>, value: mlua::Value) -> mlua::Result<Value> {
    Converter {
        shared,
        tables: HashMap::new(),
        entries_left: MAX_ENTRIES,
    }
    .value(value, 0)
}

struct Converter<'a> {
    shared: &'a Rc<Shared>,
    /// `None` marks a table being copied. Seeing it again means a cycle.
    tables: HashMap<*const c_void, Option<Value>>,
    entries_left: usize,
}

impl Converter<'_> {
    fn value(&mut self, value: mlua::Value, depth: usize) -> mlua::Result<Value> {
        Ok(match value {
            mlua::Value::Nil => Value::Nil,
            mlua::Value::Boolean(b) => Value::Bool(b),
            mlua::Value::Integer(_) => value.as_i64().map_or(Value::Nil, Value::Int),
            mlua::Value::Number(n) => Value::Num(n),
            mlua::Value::String(s) => Value::Str(Arc::from(s.to_string_lossy())),
            mlua::Value::Table(table) => self.table(table, depth)?,
            mlua::Value::UserData(ref data) => match handle_of(data) {
                Some(handle) => Value::Handle(handle),
                None => held(self.shared, value),
            },
            mlua::Value::Function(func) => {
                let script = Rc::new(LuaFn::new(self.shared, func, Convention::Plain));
                Value::Script(self.shared.held.insert(Held::Function(script)))
            }
            other => held(self.shared, other),
        })
    }

    fn table(&mut self, table: Table, depth: usize) -> mlua::Result<Value> {
        let address = table.to_pointer();
        match self.tables.get(&address) {
            Some(Some(value)) => return Ok(value.clone()),
            Some(None) => return Ok(held(self.shared, mlua::Value::Table(table))),
            None => {}
        }
        // Counting stops past the budget: a huge table is not walked twice.
        let entries = table
            .pairs::<mlua::Value, mlua::Value>()
            .take(self.entries_left.saturating_add(1))
            .count();
        if depth >= MAX_DEPTH || entries > self.entries_left {
            return Ok(held(self.shared, mlua::Value::Table(table)));
        }
        self.entries_left -= entries;
        self.tables.insert(address, None);
        let value = self.copy(table, entries, depth)?;
        self.tables.insert(address, Some(value.clone()));
        Ok(value)
    }

    fn copy(&mut self, table: Table, entries: usize, depth: usize) -> mlua::Result<Value> {
        let len = table.raw_len();
        if entries == len {
            let mut items = Vec::with_capacity(len);
            for i in 1..=len {
                match table.raw_get::<mlua::Value>(i)? {
                    // A hole below the border: another key makes up the count (`table.pack`'s `n`), so the
                    // table is no sequence and crosses whole, by reference.
                    mlua::Nil => return Ok(held(self.shared, mlua::Value::Table(table))),
                    item => items.push(self.value(item, depth + 1)?),
                }
            }
            return Ok(Value::List(Rc::from(items)));
        }
        if len == 0 {
            let mut map = BTreeMap::new();
            for pair in table.pairs::<mlua::Value, mlua::Value>() {
                let (key, item) = pair?;
                let mlua::Value::String(key) = key else {
                    return Ok(held(self.shared, mlua::Value::Table(table.clone())));
                };
                map.insert(Arc::from(key.to_string_lossy()), self.value(item, depth + 1)?);
            }
            return Ok(Value::Map(Rc::new(map)));
        }
        Ok(held(self.shared, mlua::Value::Table(table)))
    }
}

fn handle_of(data: &mlua::AnyUserData) -> Option<Handle> {
    if let Ok(buffer) = data.borrow::<Buffer>() {
        return Some(Handle::Buffer(buffer.id()));
    }
    if let Ok(view) = data.borrow::<View>() {
        return Some(Handle::View(view.id()));
    }
    data.borrow::<Anchor>()
        .ok()
        .map(|anchor| Handle::Anchor(anchor.buffer(), anchor.id()))
}

fn held(shared: &Rc<Shared>, value: mlua::Value) -> Value {
    Value::Script(shared.held.insert(Held::Value(value)))
}

fn handle_to_lua(lua: &Lua, handle: &Handle) -> mlua::Result<mlua::Value> {
    let (kind, id) = match handle {
        Handle::Buffer(b) => return Buffer::new(*b).into_lua(lua),
        Handle::View(v) => return View::new(*v).into_lua(lua),
        Handle::Anchor(b, a) => return Anchor::borrowed(*b, *a).into_lua(lua),
        Handle::Payload(payload) => {
            return match payload.downcast_ref::<BufferChange>() {
                Some(change) => change_to_lua(lua, change),
                None => kind_table(lua, "payload", None),
            };
        }
        Handle::Frame(id) => ("frame", id.to_wire()),
        Handle::Job(id) => ("job", id.to_wire()),
        Handle::Task(id) => ("task", id.to_wire()),
        Handle::Timer(id) => ("timer", id.to_wire()),
        Handle::Terminal(id) => ("terminal", id.to_wire()),
        Handle::Prompt(id) => ("prompt", id.to_wire()),
        Handle::Session(id) => ("session", id.to_wire()),
    };
    kind_table(lua, kind, Some(id))
}

fn kind_table(lua: &Lua, kind: &str, id: Option<u64>) -> mlua::Result<mlua::Value> {
    let table = lua.create_table()?;
    table.set("kind", kind)?;
    table.set("id", id)?;
    Ok(mlua::Value::Table(table))
}

fn change_to_lua(lua: &Lua, change: &BufferChange) -> mlua::Result<mlua::Value> {
    let table = lua.create_table()?;
    table.set("buffer", Buffer::new(change.buffer))?;
    table.set("version", change.version.0)?;
    table.set("origin", change.origin.label())?;
    Ok(mlua::Value::Table(table))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Unit {
    Byte,
    /// Unicode scalar values (the default).
    Char,
    Utf16,
    Display,
}

impl Unit {
    pub(crate) fn named(name: &str) -> Option<Unit> {
        match name {
            "byte" => Some(Unit::Byte),
            "char" => Some(Unit::Char),
            "utf16" => Some(Unit::Utf16),
            "display" => Some(Unit::Display),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Unit::Byte => "byte",
            Unit::Char => "char",
            Unit::Utf16 => "utf16",
            Unit::Display => "display",
        }
    }

    fn column_unit(self, ed: &Editor, b: BufferId) -> ColumnUnit {
        match self {
            Unit::Byte => ColumnUnit::Byte,
            Unit::Char => ColumnUnit::Char,
            Unit::Utf16 => ColumnUnit::Utf16,
            Unit::Display => ColumnUnit::Display {
                tab: tab_width(ed, b),
            },
        }
    }
}

fn tab_width(ed: &Editor, b: BufferId) -> u32 {
    let view = ed.view_showing(b).unwrap_or_default();
    opt(ed, TAB_WIDTH, b, view).max(1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LuaPos {
    Byte(Pos),
    /// Both indices start at zero. Lua lines start at one.
    LineCol {
        line: u32,
        col: u32,
        unit: Unit,
    },
}

impl LuaPos {
    /// Line and column clamp to the line. Callers must check byte offsets.
    pub(crate) fn resolve(self, ed: &Editor, b: BufferId) -> Option<Pos> {
        match self {
            LuaPos::Byte(p) => Some(p),
            LuaPos::LineCol { line, col, unit } => {
                let text = ed.buffers.get(b)?.text();
                Some(text.from_line_col(line, col, unit.column_unit(ed, b)))
            }
        }
    }
}

impl FromLua for LuaPos {
    fn from_lua(value: mlua::Value, lua: &Lua) -> mlua::Result<Self> {
        let bad = |what: String| error::raise(lua, ErrorKind::InvalidArgument, what);
        match value {
            mlua::Value::Integer(i) => Pos::try_from(i)
                .map(LuaPos::Byte)
                .map_err(|_| bad(format!("{i} is not a byte offset"))),
            mlua::Value::Number(n) => byte_offset(n)
                .map(LuaPos::Byte)
                .ok_or_else(|| bad(format!("{n} is not a byte offset"))),
            mlua::Value::Table(t) => {
                let line: i64 = t
                    .get::<Option<i64>>("line")?
                    .ok_or_else(|| bad("a position table needs `line`".into()))?;
                let col: i64 = t.get::<Option<i64>>("col")?.unwrap_or(0);
                let unit = match t.get::<Option<String>>("unit")? {
                    Some(name) => Unit::named(&name).ok_or_else(|| {
                        bad(format!(
                            "unknown column unit `{name}` (byte, char, utf16, display)"
                        ))
                    })?,
                    None => Unit::Char,
                };
                let line = line_index(line)
                    .ok_or_else(|| bad(format!("line {line} is not a line (lines count from 1)")))?;
                let col = u32::try_from(col).map_err(|_| {
                    bad(if col < 0 {
                        format!("column {col} is negative")
                    } else {
                        format!("column {col} exceeds {}", u32::MAX)
                    })
                })?;
                Ok(LuaPos::LineCol { line, col, unit })
            }
            other => Err(bad(format!(
                "a position is a byte offset or a {{line, col}} table, not a {}",
                other.type_name()
            ))),
        }
    }
}

pub(crate) fn line_index(line: i64) -> Option<u32> {
    line.checked_sub(1).and_then(|l| u32::try_from(l).ok())
}

fn byte_offset(n: f64) -> Option<Pos> {
    const SAFE_INTEGER_LIMIT: f64 = 9_007_199_254_740_992.0;
    // A position beyond `u32` saturates in the derived structures; the text bounds it far below `2^53`.
    (n >= 0.0 && n.fract() == 0.0 && n < SAFE_INTEGER_LIMIT).then_some(n as Pos)
}

pub(crate) fn line_col(ed: &Editor, b: BufferId, p: Pos, unit: Unit) -> Option<(u32, u32)> {
    let text = ed.buffers.get(b)?.text();
    let (line, col) = text.to_line_col(p, unit.column_unit(ed, b));
    Some((line + 1, col))
}

pub(crate) fn position_table(lua: &Lua, (line, col): (u32, u32), unit: Unit) -> mlua::Result<Table> {
    let table = lua.create_table_with_capacity(0, 3)?;
    table.raw_set("line", line)?;
    table.raw_set("col", col)?;
    table.raw_set("unit", unit.name())?;
    Ok(table)
}

/// Span and decoration data stay in the Lua registry until the editor drops them.
pub(crate) struct LuaData(RegistryKey);

impl LuaData {
    pub(crate) fn payload(lua: &Lua, value: mlua::Value) -> mlua::Result<Payload> {
        Ok(Arc::new(LuaData(lua.create_registry_value(value)?)))
    }

    /// Editor-created data reads back as `true`. Lua data must belong to this VM.
    pub(crate) fn value(lua: &Lua, payload: &Payload) -> mlua::Result<mlua::Value> {
        match payload.downcast_ref::<LuaData>() {
            Some(data) => lua.registry_value(&data.0),
            None => Ok(mlua::Value::Boolean(true)),
        }
    }
}

pub(crate) fn face_id(ed: &Editor, name: &str) -> Option<FaceId> {
    ed.reg.faces.id(name)
}

/// A rolled-back face's name may now refer to a different face.
pub(crate) fn face_name(ed: &Editor, id: FaceId) -> Option<Arc<str>> {
    ed.reg.faces.name_of(id).cloned()
}

/// A wire id as Lua passes it: a non-negative integer (a float on LuaJIT).
pub(crate) fn wire(value: &mlua::Value) -> Option<u64> {
    match *value {
        mlua::Value::Integer(i) => u64::try_from(i).ok(),
        mlua::Value::Number(n) => byte_offset(n).and_then(|n| u64::try_from(n).ok()),
        _ => None,
    }
}

pub(crate) fn view_id(value: &mlua::Value) -> Option<ViewId> {
    match value {
        mlua::Value::UserData(data) => data.borrow::<View>().ok().map(|v| v.id()),
        mlua::Value::Integer(_) | mlua::Value::Number(_) => wire(value).and_then(ViewId::from_wire),
        mlua::Value::Table(t) => t
            .raw_get::<mlua::Value>("id")
            .ok()
            .and_then(|id| wire(&id))
            .and_then(ViewId::from_wire),
        _ => None,
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_base::ScriptRef;

    use super::*;
    use crate::vm::Vm;

    #[test]
    fn a_shared_child_becomes_one_table_however_often_it_recurs() {
        let vm = Vm::new().expect("a VM");
        let mut value = Value::Int(1);
        for _ in 0..40 {
            value = Value::List(Rc::from(vec![value.clone(), value]));
        }
        let converted = to_lua(vm.lua(), vm.shared(), &value).expect("to Lua");
        let mlua::Value::Table(top) = converted else {
            panic!("a table");
        };
        let (first, second): (Table, Table) =
            (top.raw_get(1).expect("first"), top.raw_get(2).expect("second"));
        assert_eq!(first, second, "one table for the shared child");
    }

    #[test]
    fn lua_owned_values_cross_by_reference_and_come_back_the_same() {
        let vm = Vm::new().expect("a VM");
        let shared = vm.shared();
        let table: mlua::Value = vm
            .lua()
            .load("return setmetatable({ 1, x = 2 }, {})")
            .eval()
            .expect("a table");
        let Value::Script(held) = from_lua(shared, table.clone()).expect("converted") else {
            panic!("a mixed table is held by reference");
        };
        let back = to_lua(vm.lua(), shared, &Value::Script(held.clone())).expect("back");
        assert_eq!(back, table);
        let func: mlua::Value = vm.lua().load("return function() end").eval().expect("a function");
        let Value::Script(script) = from_lua(shared, func).expect("converted") else {
            panic!("a function is held by reference");
        };
        assert!(shared.held.function(&script).is_some());
        assert!(shared.held.function(&held).is_none(), "a table is no function");
        let stale: ScriptRef = script.clone();
        drop(script);
        drop(stale);
        assert_eq!(
            shared.held.collect(),
            1,
            "the last clone released the function once"
        );
        assert_eq!(shared.held.len(), 1, "the table is still held");
    }

    fn eval(vm: &Vm, code: &str) -> mlua::Value {
        vm.lua()
            .load(code)
            .eval()
            .unwrap_or_else(|e| panic!("{code}: {e}"))
    }

    #[test]
    fn a_table_that_contains_itself_crosses_by_reference_where_it_recurs() {
        let vm = Vm::new().expect("a VM");
        let shared = vm.shared();
        let module = eval(
            &vm,
            "local M = { name = 'm' } M.__index = M M.mt = { __index = M } return M",
        );
        let Value::Map(map) = from_lua(shared, module.clone()).expect("converted") else {
            panic!("a table with string keys is a map");
        };
        assert_eq!(map.get("name"), Some(&Value::from("m")));
        let Some(Value::Script(itself)) = map.get("__index") else {
            panic!("the module recurs by reference");
        };
        let back = to_lua(vm.lua(), shared, &Value::Script(itself.clone())).expect("back");
        assert_eq!(back, module);
        let Some(Value::Map(mt)) = map.get("mt") else {
            panic!("the metatable is plain data");
        };
        assert!(matches!(mt.get("__index"), Some(Value::Script(_))));
    }

    #[test]
    fn a_shared_table_is_copied_once() {
        let vm = Vm::new().expect("a VM");
        let shared_twice = eval(
            &vm,
            "local t = { 1 } for _ = 1, 30 do t = { a = t, b = t } end return t",
        );
        let Value::Map(top) = from_lua(vm.shared(), shared_twice).expect("converted") else {
            panic!("a map");
        };
        let (Some(Value::Map(a)), Some(Value::Map(b))) = (top.get("a"), top.get("b")) else {
            panic!("both keys hold the copy of one table");
        };
        assert!(Rc::ptr_eq(a, b));
    }

    #[test]
    fn a_conversion_copies_a_bounded_number_of_entries() {
        let vm = Vm::new().expect("a VM");
        let big = eval(&vm, "local t = {} for i = 1, 20000 do t[i] = i end return t");
        assert!(
            matches!(from_lua(vm.shared(), big).expect("converted"), Value::Script(_)),
            "a table past the budget crosses by reference"
        );
        let small = eval(&vm, "local t = {} for i = 1, 100 do t[i] = i end return t");
        assert!(
            matches!(from_lua(vm.shared(), small).expect("converted"), Value::List(items) if items.len() == 100)
        );
    }

    #[test]
    fn a_table_with_holes_crosses_whole_by_reference() {
        let vm = Vm::new().expect("a VM");
        let shared = vm.shared();
        for code in [
            // What `table.pack('a', nil, 'c')` makes (LuaJIT has no `table.pack`).
            "return { 'a', nil, 'c', n = 3 }",
            "return { 1, nil, 3, x = 7 }",
            "local t = { 1, 2, 3 } t[2] = nil t.x = 7 return t",
        ] {
            let table = eval(&vm, code);
            let Value::Script(held) = from_lua(shared, table.clone()).expect("converted") else {
                panic!("{code}: a table with holes and other keys is held by reference");
            };
            let back = to_lua(vm.lua(), shared, &Value::Script(held)).expect("back");
            assert_eq!(
                back, table,
                "{code}: the same table comes back, every key with it"
            );
        }
        let list = eval(&vm, "return { 'a', 'b' }");
        assert_eq!(
            from_lua(shared, list).expect("converted"),
            Value::List(Rc::from(vec![Value::from("a"), Value::from("b")])),
            "a sequence is still a list"
        );
    }
}
