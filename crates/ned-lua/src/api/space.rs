// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Killing a space leaves its buffers alive.
use mlua::{AnyUserData, Lua, Table};
use ned_base::{ErrorKind, FrameId};
use ned_core::editor::Editor;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::space::{self, SpaceError, SpaceId};

use super::buffer::Buffer;
use super::frame::Frame;
use super::modal::buffer_arg;
use crate::error;

/// `current` always refers to the focused frame, even when querying another frame.
type Entry = (String, bool, usize, Vec<String>);

fn entry_of(ed: &Editor, id: SpaceId) -> Option<Entry> {
    let name = space::name(ed, id)?.to_string();
    let current = ed.focused_frame().is_some_and(|f| space::space_of(ed, f) == id);
    let buffers = space::buffers(ed, id)
        .into_iter()
        .filter_map(|b| ed.buffers.get(b))
        .map(|b| b.name().to_string())
        .collect();
    Some((name, current, space::frames_showing(ed, id).len(), buffers))
}

fn table(lua: &Lua, (name, current, frames, buffers): Entry) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("name", name)?;
    t.set("current", current)?;
    t.set("frames", frames)?;
    t.set("buffers", buffers)?;
    Ok(t)
}

fn frame_arg(lua: &Lua, ed: &Editor, frame: Option<&AnyUserData>) -> mlua::Result<FrameId> {
    match frame {
        Some(frame) => {
            let id = frame.borrow::<Frame>()?.id();
            ed.frames
                .get(id)
                .map(|_| id)
                .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "the frame was closed"))
        }
        None => ed
            .focused_frame()
            .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "no frame")),
    }
}

fn space_arg(lua: &Lua, ed: &Editor, name: Option<&str>) -> mlua::Result<SpaceId> {
    match name {
        Some(name) => space::named(ed, name).ok_or_else(|| error::raise_model(lua, &SpaceError::NoSpace)),
        None => Ok(space::space_of(ed, frame_arg(lua, ed, None)?)),
    }
}

fn current(lua: &Lua, frame: Option<AnyUserData>) -> mlua::Result<Table> {
    let core = super::core(lua)?;
    let entry = core
        .read(|r| {
            let ed = r.editor();
            let id = space::space_of(ed, frame_arg(lua, ed, frame.as_ref())?);
            entry_of(ed, id).ok_or_else(|| error::raise_model(lua, &SpaceError::NoSpace))
        })
        .map_err(|err| super::reentrant(lua, err))??;
    table(lua, entry)
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Vec<Table>> {
    let core = super::core(lua)?;
    let entries = core
        .read(|r| {
            let ed = r.editor();
            space::ids(ed)
                .into_iter()
                .filter_map(|id| entry_of(ed, id))
                .collect::<Vec<_>>()
        })
        .map_err(|err| super::reentrant(lua, err))?;
    entries.into_iter().map(|e| table(lua, e)).collect()
}

fn switch(lua: &Lua, (name, frame): (String, Option<AnyUserData>)) -> mlua::Result<()> {
    super::update(lua, |cx, _| {
        let ed = cx.editor();
        let frame = frame_arg(lua, ed, frame.as_ref())?;
        let to = match space::named(ed, &name) {
            Some(id) => id,
            None => space::create(ed, &name).map_err(|err| error::raise_model(lua, &err))?,
        };
        space::switch(ed, frame, to).map_err(|err| error::raise_model(lua, &err))
    })?
}

fn on_space(
    lua: &Lua,
    name: Option<String>,
    op: impl FnOnce(&mut Editor, SpaceId) -> Result<(), SpaceError>,
) -> mlua::Result<()> {
    super::update(lua, |cx, _| {
        let ed = cx.editor();
        let id = space_arg(lua, ed, name.as_deref())?;
        op(ed, id).map_err(|err| error::raise_model(lua, &err))
    })?
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "space", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("space")?;
        ns.set("current", lua.create_function(current)?)?;
        ns.set("list", lua.create_function(list)?)?;
        ns.set("switch", lua.create_function(switch)?)?;
        ns.set(
            "rename",
            lua.create_function(|lua, (name, which): (String, Option<String>)| {
                on_space(lua, which, |ed, id| space::rename(ed, id, &name))
            })?,
        )?;
        ns.set(
            "kill",
            lua.create_function(|lua, which: Option<String>| on_space(lua, which, space::kill))?,
        )?;
        ns.set(
            "add_buffer",
            lua.create_function(|lua, (buf, which): (Option<AnyUserData>, Option<String>)| {
                let b = buffer_arg(lua, buf)?;
                on_space(lua, which, |ed, id| space::add_buffer(ed, id, b).map(drop))
            })?,
        )?;
        ns.set(
            "remove_buffer",
            lua.create_function(|lua, (buf, which): (Option<AnyUserData>, Option<String>)| {
                let b = buffer_arg(lua, buf)?;
                on_space(lua, which, |ed, id| space::remove_buffer(ed, id, b))
            })?,
        )?;
        ns.set(
            "move_buffer",
            lua.create_function(|lua, (buf, to): (AnyUserData, String)| {
                let b = buf.borrow::<Buffer>()?.id();
                on_space(lua, None, |ed, from| {
                    let to = space::named_or_create(ed, &to)?;
                    space::move_buffer(ed, from, to, b)
                })
            })?,
        )
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.space.current(frame?: ned.Frame): {name: string, current: boolean, frames: integer, buffers: string[]} -- The frame's space (the focused frame's by default).
fn ned.space.list(): {name: string, current: boolean, frames: integer, buffers: string[]}[] -- The spaces, in the order they were made.
fn ned.space.switch(name: string, frame?: ned.Frame) -- Shows the space of that name in the frame, making it when no space has it.
fn ned.space.rename(name: string, space?: string) -- Renames a space (the focused frame's by default).
fn ned.space.kill(space?: string) -- Kills a space; its buffers stay.
fn ned.space.add_buffer(buffer?: ned.Buffer, space?: string) -- Adds a buffer (the current one by default) to a space.
fn ned.space.remove_buffer(buffer?: ned.Buffer, space?: string) -- Takes a buffer out of a space without killing it.
fn ned.space.move_buffer(buffer: ned.Buffer, to: string) -- Moves a buffer from the focused frame's space to another, making that space when no space has its name.
"#;
