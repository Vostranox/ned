// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua tab indices start at 1. Unnamed tabs follow the selected window's buffer name.
//! `recent` puts the current tab last.

use mlua::{AnyUserData, Lua, Table};
use ned_base::{ErrorKind, FrameId};
use ned_core::editor::Editor;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::tab::{self, TabError};

use super::buffer::Buffer;
use crate::error;

fn frame(lua: &Lua, ed: &Editor) -> mlua::Result<FrameId> {
    ed.focused_frame()
        .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "no frame"))
}

fn index_of(lua: &Lua, ed: &Editor, frame: FrameId, which: &mlua::Value) -> mlua::Result<usize> {
    let f = ed
        .frames
        .get(frame)
        .ok_or_else(|| error::raise_model(lua, &TabError::NoTab))?;
    let index = match which {
        mlua::Value::Nil => Some(f.current),
        mlua::Value::Integer(i) => usize::try_from(*i).ok().and_then(|i| i.checked_sub(1)),
        mlua::Value::String(name) => tab::named(ed, frame, &name.to_string_lossy()),
        _ => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                "a tab is an index or a name",
            ));
        }
    };
    index
        .filter(|i| *i < f.tabs.len())
        .ok_or_else(|| error::raise_model(lua, &TabError::NoTab))
}

type Entry = (usize, String, bool);

fn entry(lua: &Lua, (i, name, current): Entry) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("index", i + 1)?;
    t.set("name", name)?;
    t.set("current", current)?;
    Ok(t)
}

fn entries(ed: &Editor, frame: FrameId, order: impl Iterator<Item = usize>) -> Vec<Entry> {
    let Some(f) = ed.frames.get(frame) else {
        return Vec::new();
    };
    order
        .filter_map(|i| {
            f.tabs
                .get(i)
                .map(|t| (i, tab::name(ed, t).to_string(), i == f.current))
        })
        .collect()
}

fn listed(lua: &Lua, pick: impl FnOnce(&Editor, FrameId) -> Vec<Entry>) -> mlua::Result<Vec<Table>> {
    let core = super::core(lua)?;
    let picked = core
        .read(|r| {
            let ed = r.editor();
            ed.focused_frame()
                .map(|frame| pick(ed, frame))
                .unwrap_or_default()
        })
        .map_err(|err| super::reentrant(lua, err))?;
    picked.into_iter().map(|e| entry(lua, e)).collect()
}

fn current(lua: &Lua, (): ()) -> mlua::Result<Option<Table>> {
    let current = listed(lua, |ed, frame| {
        let current = ed.frames.get(frame).map_or(0, |f| f.current);
        entries(ed, frame, std::iter::once(current))
    })?;
    Ok(current.into_iter().next())
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Vec<Table>> {
    listed(lua, |ed, frame| {
        let count = ed.frames.get(frame).map_or(0, |f| f.tabs.len());
        entries(ed, frame, 0..count)
    })
}

fn recent(lua: &Lua, (): ()) -> mlua::Result<Vec<Table>> {
    listed(lua, |ed, frame| {
        let order = tab::by_recency(ed, frame).into_iter().map(|(i, _)| i);
        entries(ed, frame, order)
    })
}

fn new(lua: &Lua, spec: Option<Table>) -> mlua::Result<usize> {
    let name = super::field::<String>(spec.as_ref(), "name")?;
    let buffer = super::field::<AnyUserData>(spec.as_ref(), "buffer")?;
    let buffer = buffer.map(|b| b.borrow::<Buffer>().map(|b| b.id())).transpose()?;
    super::update(lua, |cx, _| {
        let ed = cx.editor();
        let frame = frame(lua, ed)?;
        if buffer.is_some_and(|b| ed.buffers.get(b).is_none()) {
            return Err(error::raise(lua, ErrorKind::NotFound, "the buffer was killed"));
        }
        let shown = buffer
            .or_else(|| ed.buffers.find(ned_core::buffer::kind::SCRATCH, "scratch"))
            .or_else(|| ed.buffers.iter().next().map(|(id, _)| id))
            .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "no buffer to show"))?;
        tab::new_tab(ed, frame, name.as_deref(), shown)
            .map(|i| i + 1)
            .map_err(|err| error::raise_model(lua, &err))
    })?
}

fn on_tab(
    lua: &Lua,
    which: &mlua::Value,
    op: impl FnOnce(&mut Editor, FrameId, usize) -> Result<(), TabError>,
) -> mlua::Result<()> {
    super::update(lua, |cx, _| {
        let ed = cx.editor();
        let frame = frame(lua, ed)?;
        let index = index_of(lua, ed, frame, which)?;
        op(ed, frame, index).map_err(|err| error::raise_model(lua, &err))
    })?
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "tab", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("tab")?;
        ns.set("current", lua.create_function(current)?)?;
        ns.set("list", lua.create_function(list)?)?;
        ns.set("recent", lua.create_function(recent)?)?;
        ns.set("new", lua.create_function(new)?)?;
        ns.set(
            "select",
            lua.create_function(|lua, which: mlua::Value| on_tab(lua, &which, tab::select_tab))?,
        )?;
        ns.set(
            "close",
            lua.create_function(|lua, which: mlua::Value| on_tab(lua, &which, tab::close_tab))?,
        )?;
        ns.set(
            "close_others",
            lua.create_function(|lua, ()| {
                super::update(lua, |cx, _| {
                    let ed = cx.editor();
                    if let Some(frame) = ed.focused_frame() {
                        tab::close_other_tabs(ed, frame);
                    }
                })
            })?,
        )?;
        ns.set(
            "rename",
            lua.create_function(|lua, (name, which): (String, mlua::Value)| {
                on_tab(lua, &which, |ed, frame, i| tab::rename_tab(ed, frame, i, &name))
            })?,
        )?;
        ns.set(
            "history",
            lua.create_function(|lua, way: String| {
                let back = match way.as_str() {
                    "back" => true,
                    "forward" => false,
                    other => {
                        return Err(error::raise(
                            lua,
                            ErrorKind::InvalidArgument,
                            format!("history goes back or forward, not `{other}`"),
                        ));
                    }
                };
                super::update(lua, |cx, _| {
                    let ed = cx.editor();
                    let frame = frame(lua, ed)?;
                    let walked = if back {
                        tab::history_back(ed, frame)
                    } else {
                        tab::history_forward(ed, frame)
                    };
                    walked.map_err(|err| error::raise_model(lua, &err))
                })?
            })?,
        )
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.tab.current(): {index: integer, name: string, current: boolean}|nil -- The current tab.
fn ned.tab.list(): {index: integer, name: string, current: boolean}[] -- The tabs.
fn ned.tab.recent(): {index: integer, name: string, current: boolean}[] -- The tabs, most recently used first.
fn ned.tab.new(opts?: {name?: string, buffer?: ned.Buffer}): integer -- Opens a tab right of the current one.
fn ned.tab.select(tab: integer|string) -- Selects a tab by index or name.
fn ned.tab.close(tab?: integer|string) -- Closes a tab.
fn ned.tab.close_others() -- Closes every other tab.
fn ned.tab.rename(name: string, tab?: integer|string) -- Renames a tab; "" names it after its buffer again.
fn ned.tab.history(direction: "back"|"forward") -- Walks the tab's layout history.
"#;
