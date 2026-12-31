// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `current()` returns the selected window even while a prompt has focus.

use mlua::{Lua, Table, UserData, UserDataMethods};
use ned_base::ErrorKind;
use ned_core::editor::Editor;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::config::{self, WindowConfig};
use ned_core::view::ops::{self, WindowError};

use super::view::{View, view_of, view_or_current};
use crate::error;

#[derive(Clone, Debug)]
pub struct Config(WindowConfig);

impl UserData for Config {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("buffers", |_, this, ()| {
            Ok(this
                .0
                .buffers()
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>())
        });
    }
}

fn selected(ed: &Editor) -> Option<ned_base::ViewId> {
    ops::selected(ed, ed.focused_frame()?)
}

fn current(lua: &Lua, (): ()) -> mlua::Result<Option<View>> {
    let core = super::core(lua)?;
    core.read(|r| selected(r.editor()).map(View::new))
        .map_err(|err| super::reentrant(lua, err))
}

fn list(lua: &Lua, _opts: Option<Table>) -> mlua::Result<Vec<View>> {
    let core = super::core(lua)?;
    core.read(|r| {
        let ed = r.editor();
        ed.focused_frame()
            .and_then(|f| ed.frames.get(f))
            .and_then(|f| f.tab())
            .map(|t| t.windows().into_iter().map(View::new).collect())
            .unwrap_or_default()
    })
    .map_err(|err| super::reentrant(lua, err))
}

/// The cycle skips other windows marked `no_other_window` and includes an open prompt last.
fn other(lua: &Lua, n: Option<i64>) -> mlua::Result<Option<View>> {
    super::update(lua, |cx, _| {
        let ed = cx.editor();
        let frame = ed.focused_frame()?;
        ops::other(ed, frame, n.unwrap_or(1)).map(View::new)
    })
}

fn balance(lua: &Lua, (): ()) -> mlua::Result<()> {
    super::update(lua, |cx, _| {
        let ed = cx.editor();
        if let Some(frame) = ed.focused_frame() {
            ops::balance(ed, frame);
        }
    })
}

fn rotate(lua: &Lua, (): ()) -> mlua::Result<()> {
    super::update(lua, |cx, _| {
        let ed = cx.editor();
        if let Some(frame) = ed.focused_frame() {
            ops::rotate(ed, frame);
        }
    })
}

fn delete_others(lua: &Lua, view: mlua::Value) -> mlua::Result<()> {
    let view = window_or_selected(lua, &view)?;
    let done = super::update(lua, |cx, _| ops::delete_others(cx.editor(), view))?;
    done.map_err(|err| error::raise_model(lua, &err))
}

fn swap(lua: &Lua, (a, b): (mlua::Value, mlua::Value)) -> mlua::Result<()> {
    let (Some(a), Some(b)) = (view_of(lua, &a)?, view_of(lua, &b)?) else {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "swap takes two windows",
        ));
    };
    let done = super::update(lua, |cx, _| ops::swap(cx.editor(), a, b))?;
    done.map_err(|err| error::raise_model(lua, &err))
}

/// Quit keeps the buffer alive and may show the previous buffer in the same window.
fn quit(lua: &Lua, view: mlua::Value) -> mlua::Result<()> {
    let view = window_or_selected(lua, &view)?;
    let done = super::update(lua, |cx, _| ops::quit(cx.editor(), view))?;
    done.map_err(|err| error::raise_model(lua, &err))
}

fn window_or_selected(lua: &Lua, value: &mlua::Value) -> mlua::Result<ned_base::ViewId> {
    if value.is_nil() {
        let core = super::core(lua)?;
        return core
            .read(|r| selected(r.editor()))
            .map_err(|err| super::reentrant(lua, err))?
            .ok_or_else(|| error::raise_model(lua, &WindowError::NoWindow));
    }
    view_or_current(lua, value)
}

fn config_of(lua: &Lua, (): ()) -> mlua::Result<Config> {
    let core = super::core(lua)?;
    core.read(|r| {
        let ed = r.editor();
        let tab = ed
            .focused_frame()
            .and_then(|f| ed.frames.get(f))
            .and_then(|f| f.tab())?;
        Some(Config(WindowConfig::of_tab(ed, tab)))
    })
    .map_err(|err| super::reentrant(lua, err))?
    .ok_or_else(|| error::raise_model(lua, &WindowError::NoWindow))
}

fn restore(lua: &Lua, cfg: mlua::AnyUserData) -> mlua::Result<bool> {
    let cfg = cfg.borrow::<Config>()?.0.clone();
    super::update(lua, |cx, _| {
        let ed = cx.editor();
        ed.focused_frame()
            .is_some_and(|frame| config::restore_current(ed, frame, &cfg))
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "window", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("window")?;
        ns.set("current", lua.create_function(current)?)?;
        ns.set("list", lua.create_function(list)?)?;
        ns.set("other", lua.create_function(other)?)?;
        ns.set("balance", lua.create_function(balance)?)?;
        ns.set("rotate", lua.create_function(rotate)?)?;
        ns.set("delete_others", lua.create_function(delete_others)?)?;
        ns.set("swap", lua.create_function(swap)?)?;
        ns.set("quit", lua.create_function(quit)?)?;
        ns.set("config", lua.create_function(config_of)?)?;
        ns.set("restore", lua.create_function(restore)?)
    })
}

pub(crate) const STUBS: &str = r#"
class ned.WindowConfig -- A tab's recorded layout.
fn ned.window.current(): ned.View|nil -- The selected window.
fn ned.window.list(opts?: table): ned.View[] -- The tab's windows in tree order, the popup last.
fn ned.window.other(n?: integer): ned.View|nil -- Selects the `n`th next window.
fn ned.window.balance() -- Makes the windows the same size.
fn ned.window.rotate() -- Rotates the window layout.
fn ned.window.delete_others(view?: ned.View) -- Keeps only `view`.
fn ned.window.swap(a: ned.View, b: ned.View) -- Swaps two windows together with their buffers.
fn ned.window.quit(view?: ned.View) -- Quits a window without killing its buffer.
fn ned.window.config(): ned.WindowConfig -- The tab's layout.
fn ned.window.restore(config: ned.WindowConfig): boolean -- Shows a recorded layout again.
"#;
