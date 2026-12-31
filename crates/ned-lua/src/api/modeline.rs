// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `render` runs under a shared borrow, so it may only read. `on_click` may change the editor.

use std::rc::Rc;
use std::sync::Arc;

use mlua::{Function, Lua, MetaMethod, Table, UserData, UserDataMethods};
use ned_base::ErrorKind;
use ned_core::redisplay::modeline::{self, Dep};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::ScriptFn;
use ned_core::view::frame::metrics_of_view;

use super::view::view_of;
use crate::callable::{Convention, LuaFn};
use crate::error;
use crate::vm::Shared;

/// Check the generation so removal can't delete a later definition of the same name.
struct SegmentHandle {
    name: Arc<str>,
    generation: u64,
}

impl UserData for SegmentHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |lua, this, ()| {
            let (name, generation) = (Arc::clone(&this.name), this.generation);
            super::update(lua, move |cx, _| {
                modeline::remove_segment(cx.editor(), &name, generation)
            })
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            Ok(format!("Segment({})", this.name))
        });
    }
}

/// After the first render, a window reuses the segment until a dependency fires.
fn segment(lua: &Lua, spec: Table) -> mlua::Result<SegmentHandle> {
    let bad = |message: String| error::raise(lua, ErrorKind::InvalidArgument, message);
    let name: String = spec
        .get::<Option<String>>("name")?
        .ok_or_else(|| bad("ned.modeline.segment needs a name".to_owned()))?;
    let render: Function = spec
        .get::<Option<Function>>("render")?
        .ok_or_else(|| bad(format!("segment `{name}` needs a render function")))?;
    let deps: Vec<String> = spec.get::<Option<Vec<String>>>("deps")?.unwrap_or_default();
    let on_click: Option<Function> = spec.get("on_click")?;
    let shared = Shared::of(lua)?;
    let render = Rc::new(LuaFn::new(&shared, render, Convention::Plain));
    let on_click = on_click.map(|f| Rc::new(LuaFn::new(&shared, f, Convention::Plain)) as Rc<dyn ScriptFn>);
    let defined = super::update(lua, |cx, shared| {
        let parsed = deps
            .iter()
            .map(|dep| modeline::parse_dep(cx.editor(), dep))
            .collect::<Result<Vec<Dep>, String>>()?;
        let (unit, class) = shared.units.owner(cx.editor());
        Ok::<_, String>(modeline::define_segment(
            &mut Registrar::new(cx.editor(), unit, class),
            &name,
            render,
            &parsed,
            on_click,
        ))
    })?;
    let generation = defined.map_err(|message| bad(format!("segment `{name}`: {message}")))?;
    shared.units.count(|r| r.hooks += 1);
    Ok(SegmentHandle {
        name: Arc::from(name),
        generation,
    })
}

fn format(lua: &Lua, view: mlua::Value) -> mlua::Result<Option<String>> {
    let view = view_of(lua, &view)?;
    super::update(lua, |cx, _| {
        let ed = cx.editor();
        let view = view.or_else(|| super::view::focused(ed))?;
        // Cell width depends on the frame's `font.size`.
        let metrics = metrics_of_view(cx, view);
        modeline::format(cx.editor(), view, &metrics)
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "modeline", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("modeline")?;
        ns.set("segment", lua.create_function(segment)?)?;
        ns.set("format", lua.create_function(format)?)?;
        Ok(())
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.modeline.segment(spec: {name: string, deps?: string[], render: fun(view: ned.View): any, on_click?: fun(view: ned.View, button: string)}): ned.Handle -- A Lua mode-line segment; `render` may only read, `on_click` runs on a press.
fn ned.modeline.format(view?: ned.View): string|nil -- The mode line as shown for a window.
"#;
