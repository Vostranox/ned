// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Submit the commit message before `wait_process` so Git can exit.
use std::rc::Rc;

use mlua::chunk::ChunkMode;
use mlua::{Lua, Table};
use ned_core::registry::{RegisterError, Registrar};

use super::TestDriver;

const API: &str = r#"
local t = ...
local function call(name)
  return function(...) return t.ext("api", name, ...) end
end
t.api = {}
for _, name in ipairs({ "start", "client", "close", "call", "try", "send", "poll", "wait", "cancel", "spawn",
                        "process", "wait_process", "sessions", "wait_session", "wait_screen", "wait_toast",
                        "audit", "startup_idle" }) do
  t.api[name] = call(name)
end
"#;

pub(crate) fn add(lua: &Lua, t: &Table, _driver: &Rc<dyn TestDriver>) -> mlua::Result<()> {
    lua.load(API)
        .set_name("@ned/test/api")
        .set_mode(ChunkMode::Text)
        .call::<()>(t)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
