// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! `t.git.wait` waits for Git to go idle, checkpoint decisions to finish and visible Git buffers to refresh.
use std::rc::Rc;

use mlua::chunk::ChunkMode;
use mlua::{Lua, Table};
use ned_core::registry::{RegisterError, Registrar};

use super::TestDriver;

const GIT: &str = r#"
local t = ...
local function call(name)
  return function(...) return t.ext("git", name, ...) end
end
t.git = {}
for _, name in ipairs({ "fixture", "fixture_step", "git", "open", "refresh", "status", "snapshot", "stage", "unstage",
                        "wait_idle", "lock", "unlock", "busy", "wait" }) do
  t.git[name] = call(name)
end
"#;

pub(crate) fn add(lua: &Lua, t: &Table, _driver: &Rc<dyn TestDriver>) -> mlua::Result<()> {
    lua.load(GIT)
        .set_name("@ned/test/git")
        .set_mode(ChunkMode::Text)
        .call::<()>(t)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
