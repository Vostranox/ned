// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Rollback must preserve later definitions and skip caps whose owners have closed.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use mlua::{Lua, Table};
use ned_base::ErrorKind;
use ned_core::registry::{RegisterError, Registrar};
use ned_store::{HISTORY_LIMIT, HistoryValue, StoreService};

use crate::error;
use crate::unit::SlotOwners;
use crate::vm::Shared;

#[derive(Default)]
struct Defined {
    caps: RefCell<HashMap<String, usize>>,
    owners: SlotOwners<String, Option<usize>>,
}

impl Defined {
    fn of(lua: &Lua) -> mlua::Result<Rc<Defined>> {
        lua.app_data_ref::<Rc<Defined>>()
            .map(|d| Rc::clone(&d))
            .ok_or_else(|| mlua::Error::runtime("ned.history is not installed"))
    }
}

fn store(lua: &Lua) -> mlua::Result<StoreService> {
    Ok(super::core(lua)?.services().store.clone())
}

fn checked(lua: &Lua, api: &str, name: &str) -> mlua::Result<()> {
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'));
    if valid {
        Ok(())
    } else {
        Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("{api}: {name:?} is not a history name"),
        ))
    }
}

fn define(lua: &Lua, (name, opts): (String, Option<Table>)) -> mlua::Result<()> {
    checked(lua, "ned.history.define", &name)?;
    let max = super::field::<usize>(opts.as_ref(), "max")?
        .unwrap_or(HISTORY_LIMIT)
        .clamp(1, HISTORY_LIMIT);
    let defined = Defined::of(lua)?;
    let unit = Shared::of(lua)?.units.recording();
    let previous = defined.caps.borrow().get(&name).copied();
    if let Some(unit) = unit {
        let (owned, key) = (Rc::downgrade(&defined), name.clone());
        super::update(lua, |cx, _| {
            defined.owners.record(name.clone(), unit, previous);
            cx.editor().units.record(
                unit,
                Box::new(move |_| {
                    let Some(defined) = owned.upgrade() else { return };
                    match defined.owners.restore(&key, unit) {
                        Some(Some(max)) => {
                            defined.caps.borrow_mut().insert(key, max);
                        }
                        Some(None) => {
                            defined.caps.borrow_mut().remove(&key);
                        }
                        None => {}
                    }
                }),
            );
        })?;
    } else {
        defined.owners.forget(&name);
    }
    defined.caps.borrow_mut().insert(name, max);
    Ok(())
}

fn add(lua: &Lua, (name, value): (String, String)) -> mlua::Result<()> {
    checked(lua, "ned.history.add", &name)?;
    store(lua)?.history_add(&name, HistoryValue::now(&value));
    Ok(())
}

fn get(lua: &Lua, name: String) -> mlua::Result<Vec<String>> {
    checked(lua, "ned.history.get", &name)?;
    let max = Defined::of(lua)?
        .caps
        .borrow()
        .get(&name)
        .copied()
        .unwrap_or(HISTORY_LIMIT);
    Ok(store(lua)?
        .history(&name)
        .into_iter()
        .take(max)
        .map(|entry| entry.value.to_string())
        .collect())
}

fn remove(lua: &Lua, (name, value): (String, String)) -> mlua::Result<()> {
    checked(lua, "ned.history.remove", &name)?;
    store(lua)?.history_remove(&name, &value);
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "history", |vm| {
        let lua = vm.lua();
        lua.set_app_data(Rc::new(Defined::default()));
        let history = vm.namespace("history")?;
        history.set("define", lua.create_function(define)?)?;
        history.set("add", lua.create_function(add)?)?;
        history.set("get", lua.create_function(get)?)?;
        history.set("remove", lua.create_function(remove)?)
    })
}
