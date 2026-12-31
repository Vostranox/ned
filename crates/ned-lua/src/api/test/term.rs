// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Check the engine before waiting for screen text. The null engine parses no output.
use std::rc::Rc;

use mlua::chunk::ChunkMode;
use mlua::{Lua, Table};
use ned_core::registry::{RegisterError, Registrar};

use super::TestDriver;

const TERM: &str = r#"
local t = ...
local function call(name)
  return function(...) return t.ext("term", name, ...) end
end
t.term = {}
for _, name in ipairs({ "engine", "screen", "marks", "wait_screen", "wait_exit", "type", "hold_route", "release", "watch_wakes",
                        "wakes", "watch_output", "wait_fitted", "pid", "group_alive", "wait_gone", "bytes", "wait_bytes" }) do
  t.term[name] = call(name)
end
"#;

pub(crate) fn add(lua: &Lua, t: &Table, _driver: &Rc<dyn TestDriver>) -> mlua::Result<()> {
    lua.load(TERM)
        .set_name("@ned/test/term")
        .set_mode(ChunkMode::Text)
        .call::<()>(t)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
