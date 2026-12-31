// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Process waits use wall-clock milliseconds, even with a manual editor clock.
//! `posix_shell` makes compilations use a POSIX shell even on Windows.

use std::rc::Rc;

use mlua::chunk::ChunkMode;
use mlua::{Lua, Table};
use ned_core::registry::{RegisterError, Registrar};

use super::TestDriver;

const PROC: &str = r#"
local t = ...
local function call(name)
  return function(...) return t.ext("proc", name, ...) end
end
t.proc = {}
for _, name in ipairs({ "run", "fixture", "pty", "spawn", "write", "close_stdin", "resize", "output", "wait_output",
                        "wait_exit", "terminate", "jobs", "zombies", "wait_idle", "posix_shell", "opener_script",
                        "script", "private" }) do
  t.proc[name] = call(name)
end
"#;

pub(crate) fn add(lua: &Lua, t: &Table, _driver: &Rc<dyn TestDriver>) -> mlua::Result<()> {
    lua.load(PROC)
        .set_name("@ned/test/proc")
        .set_mode(ChunkMode::Text)
        .call::<()>(t)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
