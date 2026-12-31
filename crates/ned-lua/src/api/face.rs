// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A theme can replace a face definition. User overrides still take precedence.
//! Definitions, overrides and remaps belong to the running load unit and roll back with it.

use mlua::{Lua, LuaSerdeExt, Table};
use ned_base::{ErrorKind, FaceId, UnitId, ViewId};
use ned_core::editor::Editor;
use ned_core::face::spec::{FaceDesc, FaceEntry};
use ned_core::face::{self, FaceSpec};
use ned_core::registry::{RegisterError, Registrar};

use super::view::view_of;
use crate::convert::face_id;
use crate::error;
use crate::unit::SlotOwners;

/// The face each load replaced, keyed by window and source face.
type Remaps = SlotOwners<(ViewId, FaceId), FaceId>;

fn desc(lua: &Lua, name: &str, spec: mlua::Value) -> mlua::Result<FaceDesc> {
    let entry: FaceEntry = lua
        .from_value(spec)
        .map_err(|err| error::raise(lua, ErrorKind::InvalidArgument, format!("face `{name}`: {err}")))?;
    FaceDesc::parse(entry).map_err(|message| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("face `{name}`: {message}"),
        )
    })
}

fn bound(ed: &mut Editor, desc: FaceDesc) -> FaceSpec {
    desc.bind(|inherited| face::ensure_face(ed, inherited))
}

fn define(lua: &Lua, (name, spec): (String, mlua::Value)) -> mlua::Result<()> {
    let desc = desc(lua, &name, spec)?;
    crate::module::registrar(lua, |reg| {
        let spec = bound(reg.editor(), desc);
        reg.face(&name, spec);
    })
}

fn set(lua: &Lua, (name, spec): (String, mlua::Value)) -> mlua::Result<()> {
    let desc = desc(lua, &name, spec)?;
    crate::module::registrar(lua, |reg| {
        let spec = bound(reg.editor(), desc);
        face::set_override(reg, &name, spec);
    })
}

fn reset(lua: &Lua, name: String) -> mlua::Result<bool> {
    super::update(lua, |cx, _| {
        let ed = cx.editor();
        ed.reg
            .faces
            .id(&name)
            .is_some_and(|id| face::reset_override(ed, id))
    })
}

fn get(lua: &Lua, name: String) -> mlua::Result<Option<Table>> {
    let looked = super::update(lua, |cx, _| {
        let ed = cx.editor();
        let id = ed.reg.faces.id(&name)?;
        face::face_style(ed, id)
    })?;
    let Some((style, extend)) = looked else {
        return Ok(None);
    };
    let t = lua.create_table()?;
    t.set("fg", style.fg.to_string())?;
    t.set("bg", style.bg.map(|c| c.to_string()))?;
    t.set("weight", style.weight)?;
    t.set("italic", style.italic)?;
    t.set("size", style.size_pct)?;
    t.set("extend", extend)?;
    if let Some((kind, color)) = style.underline {
        let underline = lua.create_table()?;
        underline.set("style", format!("{kind:?}").to_lowercase())?;
        underline.set("color", color.to_string())?;
        t.set("underline", underline)?;
    }
    t.set("overline", style.overline.map(|c| c.to_string()))?;
    t.set("strike", style.strike.map(|c| c.to_string()))?;
    t.set("pill", style.pill.map(|c| c.to_string()))?;
    if let Some((color, width)) = style.boxed {
        let boxed = lua.create_table()?;
        boxed.set("width", width)?;
        boxed.set("color", color.to_string())?;
        t.set("box", boxed)?;
    }
    t.set("icon", style.icon.map(|shape| shape.name()))?;
    Ok(Some(t))
}

/// All views share `default`. Change it with `set`.
fn remap(lua: &Lua, (view, from, to): (mlua::Value, String, Option<String>)) -> mlua::Result<()> {
    let view = view_of(lua, &view)?;
    let missing = || {
        let target = to.as_deref().map_or_else(String::new, |t| format!(", {t}"));
        (
            ErrorKind::NotFound,
            format!("no such view or face ({from}{target})"),
        )
    };
    super::update(lua, |cx, shared| {
        let ed = cx.editor();
        let view = view.or_else(|| super::view::focused(ed)).ok_or_else(missing)?;
        let from_id = face_id(ed, &from).ok_or_else(missing)?;
        let to_id = match &to {
            Some(name) => face_id(ed, name).ok_or_else(missing)?,
            None => from_id,
        };
        let remap = &mut ed.views.get_mut(view).ok_or_else(missing)?.face_remap;
        if from == "default" && to_id != from_id {
            return Err((
                ErrorKind::InvalidArgument,
                "face `default` cannot be remapped in one view".to_owned(),
            ));
        }
        let previous = remap.map(from_id);
        remap.set(from_id, to_id);
        record_remap(ed, shared.units.recording(), view, from_id, previous);
        face::invalidate(ed);
        Ok(())
    })?
    .map_err(|r| error::raise_refusal(lua, r))
}

/// A later remap outside a load survives every rollback. A hook can write on every event, so
/// consecutive writes by the same load share one inverse.
fn record_remap(ed: &mut Editor, unit: Option<UnitId>, view: ViewId, from: FaceId, previous: FaceId) {
    let slot = (view, from);
    let remaps = ed.ext.get_or_default::<Remaps>();
    let Some(unit) = unit.filter(|&id| ed.units.is_open(id)) else {
        remaps.forget(&slot);
        return;
    };
    if remaps.holds(&slot, unit) {
        return;
    }
    remaps.record(slot, unit, previous);
    ed.units.record(
        unit,
        Box::new(move |cx| {
            let ed = cx.editor();
            if let Some(previous) = ed.ext.get_or_default::<Remaps>().restore(&slot, unit)
                && let Some(window) = ed.views.get_mut(view)
            {
                window.face_remap.set(from, previous);
                face::invalidate(ed);
            }
        }),
    );
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "face", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("face")?;
        ns.set("define", lua.create_function(define)?)?;
        ns.set("set", lua.create_function(set)?)?;
        ns.set("reset", lua.create_function(reset)?)?;
        ns.set("get", lua.create_function(get)?)?;
        ns.set("remap", lua.create_function(remap)?)?;
        Ok(())
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.face.define(name: string, spec: table) -- Defines or restyles a face.
fn ned.face.set(name: string, spec: table) -- The user's override, on top of the theme.
fn ned.face.reset(name: string): boolean -- Removes the override.
fn ned.face.get(name: string): table|nil -- What the face looks like now.
fn ned.face.remap(view: ned.View|nil, from: string, to: string|nil) -- Draws `from` as `to` in one view; nil removes the remap. `default` cannot be remapped.
"#;
