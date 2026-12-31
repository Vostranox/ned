// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Screenshots use the frame's own size, so a `size` override is refused.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use mlua::{Function, Lua, Table};
use ned_base::ErrorKind;
use ned_core::redisplay::shot::{Screenshots, screenshot_frame};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::frame::font_choice;

use super::calling_task;
use super::refuse_unknown;
use crate::error;

fn set_group(lua: &Lua, group: &str, values: Table) -> mlua::Result<()> {
    let set: Function = lua
        .globals()
        .get::<Table>("ned")?
        .get::<Table>("opt")?
        .get("set")?;
    let batch = lua.create_table()?;
    batch.set(group, values)?;
    set.call(batch)
}

fn font(lua: &Lua, values: Table) -> mlua::Result<()> {
    set_group(lua, "font", values)
}

fn frame(lua: &Lua, values: Table) -> mlua::Result<()> {
    set_group(lua, "frame", values)
}

fn metrics(lua: &Lua, (): ()) -> mlua::Result<Table> {
    let core = super::core(lua)?;
    let table = core.services().metrics.load();
    let metrics = lua.create_table_with_capacity(0, 4)?;
    metrics.set("cell_w", table.cell_w)?;
    metrics.set("cell_h", table.cell_h)?;
    metrics.set("baseline", table.baseline)?;
    metrics.set("scale", table.scale)?;
    Ok(metrics)
}

fn screenshot(lua: Lua, spec: Table) -> impl Future<Output = mlua::Result<Table>> {
    let setup = (|| {
        refuse_unknown(&lua, &spec, &["path"], "ned.ui.screenshot")?;
        let path = PathBuf::from(spec.get::<String>("path")?);
        let task = calling_task(&lua)?;
        let shot = task
            .core
            .update(|cx| {
                let service = cx.editor().ext.get::<Screenshots>().cloned();
                let font = font_choice(cx.editor());
                service.map(|service| (service, screenshot_frame(cx), font))
            })
            .map_err(|err| super::reentrant(&lua, err))?
            .ok_or_else(|| {
                error::raise(
                    &lua,
                    ErrorKind::Unsupported,
                    "ned.ui.screenshot: this editor cannot draw",
                )
            })?;
        match shot {
            (service, Some((snapshot, scale)), font) => Ok((service, snapshot, scale, font, path)),
            (_, None, _) => Err(error::raise(
                &lua,
                ErrorKind::NotFound,
                "ned.ui.screenshot: no frame to draw",
            )),
        }
    })();
    async move {
        let (service, snapshot, scale, font, path) = setup?;
        let (w, h) = (service.0)(Arc::new(snapshot), scale, font, path.clone())
            .await
            .map_err(|err| {
                mlua::Error::external(error::ApiError {
                    kind: ErrorKind::of_io(&err),
                    message: format!("ned.ui.screenshot: {}: {err}", path.display()),
                })
            })?;
        let size = lua.create_table_with_capacity(0, 2)?;
        size.set("w", w)?;
        size.set("h", h)?;
        Ok(size)
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "ui", |vm| {
        let lua = vm.lua();
        let ui = vm.namespace("ui")?;
        ui.set("font", lua.create_function(font)?)?;
        ui.set("frame", lua.create_function(frame)?)?;
        ui.set("metrics", lua.create_function(metrics)?)?;
        ui.set("screenshot", lua.create_async_function(screenshot)?)
    })
}
