// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use mlua::Lua;
use ned_base::ErrorKind;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::side::{self, Side};

use super::view::View;
use crate::error;

/// The lowest slot wins when several windows share a side.
fn on_side(lua: &Lua, name: String) -> mlua::Result<Option<View>> {
    let side = Side::named(&name).ok_or_else(|| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("unknown side `{name}` (it is left, right, bottom or top)"),
        )
    })?;
    let core = super::core(lua)?;
    core.read(|r| side::window_on(r.editor(), side).map(View::new))
        .map_err(|err| super::reentrant(lua, err))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "window", |vm| {
        let ns = vm.namespace("window")?;
        ns.set("side", vm.lua().create_function(on_side)?)
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.window.side(side: "left"|"right"|"bottom"|"top"): ned.View|nil -- The tab's window on a side, nil without one.
"#;
