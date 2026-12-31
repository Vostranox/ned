// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Feature crates register `ned.<name>` namespaces during installation.

use std::any::Any;
use std::sync::Arc;

use mlua::{Lua, Table};
use ned_base::UnitId;
use ned_core::keymap::places::{self, Wanted};
use ned_core::registry::{LuaModuleErased, RegisterError, Registrar};
use ned_core::{AsyncCx, Editor};

use crate::vm::{Shared, Vm};

pub trait LuaModule: 'static {
    /// The namespace under `ned.` (`"terminal"` for `ned.terminal`).
    fn name(&self) -> &'static str;

    /// Use [`core()`] for editor access. Convert arguments before borrowing the editor
    /// and results after releasing it. Never call Lua under the borrow.
    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()>;

    /// The namespace's LuaLS annotations (the format of `api::*::STUBS`), for `cargo xtask stubs`.
    fn stubs(&self) -> &'static str {
        ""
    }
}

struct Registered {
    name: &'static str,
    module: Box<dyn LuaModule>,
}

impl LuaModuleErased for Registered {
    fn name(&self) -> &'static str {
        self.name
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub(crate) fn stubs(ed: &Editor) -> Vec<&'static str> {
    modules(ed)
        .map(|module| module.stubs())
        .filter(|stubs| !stubs.is_empty())
        .collect()
}

pub fn register(reg: &mut Registrar<'_>, module: impl LuaModule) -> Result<(), RegisterError> {
    let name = module.name();
    let vm = Vm::of_registrar(reg)?;
    let invalid = |err: mlua::Error| RegisterError::Invalid(Arc::from(format!("ned.{name}: {err}")));
    let ned: Table = vm.lua().globals().get("ned").map_err(invalid)?;
    let in_vm = !ned.raw_get::<mlua::Value>(name).map_err(invalid)?.is_nil();
    let in_registry = reg.editor().reg.lua_modules.iter().any(|m| m.name() == name);
    if in_vm || in_registry {
        return Err(RegisterError::Duplicate {
            what: "Lua namespace",
            name: Arc::from(format!("ned.{name}")),
        });
    }
    let table = vm.lua().create_table().map_err(invalid)?;
    module.build(vm.lua(), &table).map_err(invalid)?;
    ned.raw_set(name, &table).map_err(invalid)?;
    let unit = reg.unit();
    reg.editor().units.record(
        unit,
        Box::new(move |_| {
            if ned.raw_get::<Table>(name).is_ok_and(|current| current == table) {
                let _ = ned.raw_remove(name);
            }
        }),
    );
    reg.lua_module(Box::new(Registered {
        name,
        module: Box::new(module),
    }));
    Ok(())
}

pub fn modules(ed: &Editor) -> impl Iterator<Item = &dyn LuaModule> {
    ed.reg
        .lua_modules
        .iter()
        .filter_map(|m| m.as_any().downcast_ref::<Registered>())
        .map(|r| r.module.as_ref())
}

pub fn core(lua: &Lua) -> mlua::Result<AsyncCx> {
    Shared::of(lua)?.core()
}

/// Calls outside tasks must never wait.
pub fn in_task(lua: &Lua) -> mlua::Result<bool> {
    Ok(Shared::of(lua)?.running.task().is_some())
}

pub fn task_cancel(lua: &Lua) -> mlua::Result<ned_base::CancelToken> {
    Ok(crate::api::calling_task(lua)?.cancel)
}

/// Raises `cancelled` if the task is cancelled before or during the wait.
pub async fn cancellable<T>(
    cancel: &ned_base::CancelToken,
    wait: impl Future<Output = T>,
) -> mlua::Result<T> {
    cancel.check().map_err(crate::error::from_kinded)?;
    ned_core::command::cancellable(cancel, wait)
        .await
        .map_err(crate::error::from_kinded)
}

/// Registrations roll back with the active load unit. Without one, use the deferred
/// callback's unit if still open, then the VM's unit.
pub fn owner(lua: &Lua, ed: &mut Editor) -> mlua::Result<(UnitId, ned_core::OwnerClass)> {
    Ok(Shared::of(lua)?.units.owner(ed))
}

pub fn registrar<R>(lua: &Lua, f: impl FnOnce(&mut Registrar<'_>) -> R) -> mlua::Result<R> {
    crate::api::update(lua, |cx, shared| {
        let ed = cx.editor();
        let (unit, class) = shared.units.owner(ed);
        let mut reg = Registrar::new(ed, unit, class);
        f(&mut reg)
    })
}

/// Generated menus can supply their template before their first visit. Reading one
/// can call Lua, so do it outside the editor borrow used for the name checks.
pub(crate) fn prepare_menu(lua: &Lua, place: &str) -> mlua::Result<()> {
    if let Some(name) = place.strip_prefix(places::MENU_PREFIX)
        && !crate::api::update(lua, |cx, _| Wanted::Place.exists(cx.editor(), place))?
    {
        let _ = ned_core::menu::edit::templates(&crate::api::core(lua)?, Some(name));
    }
    Ok(())
}

/// Notes a name the running script wrote. It may be defined later, so it is looked up when
/// loading ends, or at once when nothing loads. An unknown one is reported with file and line.
pub fn mention(lua: &Lua, wanted: Wanted, names: &[&str]) -> mlua::Result<()> {
    if matches!(wanted, Wanted::Place | Wanted::Situation) {
        for name in names {
            prepare_menu(lua, name)?;
        }
    }
    let at = crate::api::keymap::written_at(lua)?;
    note_names(lua, |ed, unit| {
        for name in names {
            places::mention(ed, unit, wanted, name, Arc::clone(&at));
        }
    })
}

/// Notes the places a doc names as `\<place>`.
pub fn mention_in_doc(lua: &Lua, doc: &str) -> mlua::Result<()> {
    if !doc.contains("\\<") {
        return Ok(());
    }
    mention(lua, Wanted::Place, &places::in_doc(doc).collect::<Vec<_>>())
}

pub(crate) fn note_names(lua: &Lua, note: impl FnOnce(&mut Editor, UnitId)) -> mlua::Result<()> {
    crate::api::update(lua, |cx, shared| {
        let ed = cx.editor();
        let (unit, class) = shared.units.owner(ed);
        note(ed, unit);
        if shared.units.running().is_none() {
            crate::unit::report_keymap_warnings(ed, unit, class);
        }
    })
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
