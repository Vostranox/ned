// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A parked frame can be current when no frame is shown.

use mlua::{Lua, MetaMethod, Table, UserData, UserDataFields, UserDataMethods};
use ned_base::{ErrorKind, FrameId, WireId};
use ned_core::editor::Editor;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::frame::Frame as Model;

use crate::error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame(FrameId);

impl Frame {
    pub fn new(id: FrameId) -> Self {
        Frame(id)
    }

    pub fn id(&self) -> FrameId {
        self.0
    }
}

impl UserData for Frame {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("id", |_, this| Ok(this.0.to_wire()));
        fields.add_field_method_get("size", |lua, this| {
            let (w, h) = read(lua, this.0, |f| f.size_px)?;
            pair(lua, ("w", w), ("h", h))
        });
        fields.add_field_method_get("cells", |lua, this| {
            let core = super::core(lua)?;
            let metrics = core.services().metrics.load_full();
            let (cols, rows) = read(lua, this.0, |f| f.cells(f.metrics.as_deref().unwrap_or(&metrics)))?;
            pair(lua, ("cols", cols), ("rows", rows))
        });
        fields.add_field_method_get("focused", |lua, this| read(lua, this.0, |f| f.focused));
        fields.add_field_method_get("tab", |lua, this| read(lua, this.0, |f| f.current + 1));
        fields.add_field_method_get("tabs", |lua, this| read(lua, this.0, |f| f.tabs.len()));
        fields.add_field_method_get("echo_rows", |lua, this| read(lua, this.0, |f| f.echo.rows));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Eq, |_, this, other: mlua::Value| {
            Ok(matches!(other, mlua::Value::UserData(ud) if ud.borrow::<Frame>().is_ok_and(|f| f.0 == this.0)))
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            Ok(format!("Frame({})", this.0.to_wire()))
        });
    }
}

fn pair(lua: &Lua, a: (&str, u32), b: (&str, u32)) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set(a.0, a.1)?;
    t.set(b.0, b.1)?;
    Ok(t)
}

fn read<R>(lua: &Lua, id: FrameId, f: impl FnOnce(&Model) -> R) -> mlua::Result<R> {
    let core = super::core(lua)?;
    core.read(|r| r.editor().frames.get(id).map(f))
        .map_err(|err| super::reentrant(lua, err))?
        .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "the frame was closed"))
}

fn focused(ed: &Editor) -> Option<Frame> {
    ed.focused_frame().map(Frame)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "frame", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("frame")?;
        ns.set(
            "current",
            lua.create_function(|lua, ()| {
                let core = super::core(lua)?;
                core.read(|r| focused(r.editor()))
                    .map_err(|err| super::reentrant(lua, err))
            })?,
        )?;
        ns.set(
            "list",
            lua.create_function(|lua, ()| {
                let core = super::core(lua)?;
                core.read(|r| r.editor().frames.keys().map(Frame).collect::<Vec<_>>())
                    .map_err(|err| super::reentrant(lua, err))
            })?,
        )
    })
}

pub(crate) const STUBS: &str = r#"
class ned.Frame -- An OS window.
field ned.Frame.id: integer
field ned.Frame.size: {w: integer, h: integer} -- In pixels.
field ned.Frame.cells: {cols: integer, rows: integer}
field ned.Frame.focused: boolean
field ned.Frame.tab: integer -- The current tab's index.
field ned.Frame.tabs: integer -- How many tabs it has.
field ned.Frame.echo_rows: integer
fn ned.frame.current(): ned.Frame|nil -- The focused frame.
fn ned.frame.list(): ned.Frame[] -- Every frame.
"#;
