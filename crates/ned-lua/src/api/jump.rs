// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua jumps share the command window's history with the navigation commands.

use mlua::Lua;
use ned_core::cx::Cx;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::jumps::{self, JumpError};

use crate::error;

fn jump(lua: &Lua, op: fn(&mut Cx<'_>) -> Result<(), JumpError>) -> mlua::Result<()> {
    super::update(lua, |cx, _| op(cx))?.map_err(|err| error::raise_model(lua, &err))
}

fn back(cx: &mut Cx<'_>) -> Result<(), JumpError> {
    let view = cx
        .core()
        .invocation()
        .map(|inv| inv.view)
        .or_else(|| super::view::focused(cx.editor()))
        .ok_or(JumpError::NoWindow)?;
    jumps::step(cx.editor(), view, false)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "jump", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("jump")?;
        ns.set(
            "push",
            lua.create_function(|lua, ()| jump(lua, jumps::push_here))?,
        )?;
        ns.set("back", lua.create_function(|lua, ()| jump(lua, back))?)?;
        Ok(())
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.jump.push() -- Records the focused window's point in the jump list before a jump away.
fn ned.jump.back() -- Returns to the newest recorded place.
"#;
