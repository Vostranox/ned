// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::rc::Rc;

use mlua::chunk::ChunkMode;
use mlua::{Lua, Table};
use ned_core::registry::{RegisterError, Registrar};

use super::TestDriver;

const LSP: &str = r#"
local t = ...
local function call(name)
  return function(...) return t.ext("lsp", name, ...) end
end
t.lsp = {}
for _, name in ipairs({ "server", "start", "status", "open", "sync", "text", "request", "events", "log",
                        "stop" }) do
  t.lsp[name] = call(name)
end
"#;

pub(crate) fn add(lua: &Lua, t: &Table, _driver: &Rc<dyn TestDriver>) -> mlua::Result<()> {
    lua.load(LSP)
        .set_name("@ned/test/lsp")
        .set_mode(ChunkMode::Text)
        .call::<()>(t)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
