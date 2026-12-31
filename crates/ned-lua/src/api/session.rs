// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Session recipes run between editor turns and cannot suspend. A `nil` save result omits
//! the buffer from the session.

use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{Either, select};
use mlua::{Function, Lua, Table};
use ned_base::{ErrorKind, Kinded};
use ned_core::cx::AsyncCx;
use ned_core::keymap::places::Wanted;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::session::doc::SessionDoc;
use ned_core::session::recipe::{self, BufferRecipe, RestoreFuture, Restoring, Saver, value_from_json};
use ned_core::session::{record, restore};
use ned_core::value::{Handle, ScriptFn, Value};

use super::calling_task;
use super::modal::Registration;
use crate::callable::{Convention, LuaFn};
use crate::vm::Shared;
use crate::{convert, error};

fn lua_restore(f: Rc<dyn ScriptFn>) -> recipe::RestoreFn {
    Rc::new(move |core: AsyncCx, what: Restoring| -> RestoreFuture {
        let f = Rc::clone(&f);
        Box::pin(async move {
            match f.call(&core, vec![value_from_json(&what.data)]) {
                Ok(Value::Handle(Handle::Buffer(b))) => Ok(b),
                Ok(_) => Err("the recipe's restore returned no buffer".to_owned()),
                Err(err) => Err(err.to_string()),
            }
        })
    })
}

/// Highest priority wins among matching recipes. A tie goes to the latest definition.
fn define(lua: &Lua, (mode, spec): (String, Table)) -> mlua::Result<Registration> {
    super::refuse_unknown(lua, &spec, &["save", "restore"], "ned.session.recipe")?;
    let save: Function = spec.get("save")?;
    let restore: Function = spec.get("restore")?;
    crate::module::mention(lua, Wanted::MajorMode, &[&mode])?;

    let shared = Shared::of(lua)?;
    let save: Rc<dyn ScriptFn> = Rc::new(LuaFn::command(&shared, save, Convention::Plain)?);
    let restore: Rc<dyn ScriptFn> = Rc::new(LuaFn::command(&shared, restore, Convention::Plain)?);
    let kind: Arc<str> = Arc::from(mode.as_str());
    let claimed = Arc::clone(&kind);
    let recipe = BufferRecipe {
        kind,
        priority: 0,
        claims: Rc::new(move |ed, b| ed.reg.modes.name_of(b.major).is_some_and(|m| *m == claimed)),
        save: Saver::Script(save),
        restore: lua_restore(restore),
    };
    let id = super::update(lua, move |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        recipe::define_for_mode(&mut Registrar::new(cx.editor(), unit, class), recipe)
    })?;
    // Only this definition goes: a later one stays, an earlier one comes back.
    Ok(Registration::new(move |cx| recipe::remove(cx.editor(), id)))
}

fn recipes(lua: &Lua, (): ()) -> mlua::Result<Vec<String>> {
    let kinds = super::core(lua)?
        .read(|r| recipe::kinds(r.editor()))
        .map_err(|err| super::reentrant(lua, err))?;
    Ok(kinds.iter().map(ToString::to_string).collect())
}

fn doc_table(lua: &Lua, doc: &SessionDoc) -> mlua::Result<mlua::Value> {
    let json = serde_json::to_value(doc).map_err(mlua::Error::external)?;
    let shared = Shared::of(lua)?;
    convert::to_lua(lua, &shared, &value_from_json(&json))
}

fn capture(lua: &Lua, (): ()) -> mlua::Result<mlua::Value> {
    let core = super::core(lua)?;
    let captured = core
        .read(|r| record::capture(r.editor()))
        .map_err(|err| super::reentrant(lua, err))?;
    let doc = record::finish(&core, captured);
    doc_table(lua, &doc)
}

fn previous(lua: &Lua, (): ()) -> mlua::Result<mlua::Value> {
    let found = super::core(lua)?
        .read(|r| record::previous(r.editor()))
        .map_err(|err| super::reentrant(lua, err))?;
    match found {
        Some(doc) => doc_table(lua, &doc),
        None => Ok(mlua::Value::Nil),
    }
}

fn recorded(lua: &Lua, (): ()) -> mlua::Result<mlua::Value> {
    let doc = super::core(lua)?
        .services()
        .store
        .document::<SessionDoc>(ned_core::session::doc::DOC)
        .get();
    doc_table(lua, &doc)
}

async fn save(lua: Lua, (): ()) -> mlua::Result<bool> {
    let task = calling_task(&lua)?;
    record::save_now(&task.core, Some(&task.cancel))
        .await
        .map_err(|err| error::raise(&lua, err.kind(), err))
}

async fn restore_last(lua: Lua, (): ()) -> mlua::Result<String> {
    let task = calling_task(&lua)?;
    let found = record::restorable(&task.core)
        .await
        .map_err(|err| error::raise(&lua, err.kind(), err))?
        .ok_or_else(|| {
            error::raise(
                &lua,
                ErrorKind::NotFound,
                "ned.session.restore: no session to restore",
            )
        })?;
    // Check cancellation before polling a recipe that may be ready to start a process.
    let stop = std::pin::pin!(task.cancel.cancelled());
    let restoring = std::pin::pin!(restore::restore(&task.core, &found));
    match select(stop, restoring).await {
        Either::Left(_) => Err(error::cancelled()),
        Either::Right((result, _)) => result
            .map(|outcome| outcome.message())
            .map_err(|err| error::raise(&lua, err.kind(), err)),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "session", |vm| {
        let lua = vm.lua();
        let session = vm.namespace("session")?;
        session.set("recipe", lua.create_function(define)?)?;
        session.set("recipes", lua.create_function(recipes)?)?;
        session.set("capture", lua.create_function(capture)?)?;
        session.set("previous", lua.create_function(previous)?)?;
        session.set("recorded", lua.create_function(recorded)?)?;
        session.set("save", lua.create_async_function(save)?)?;
        session.set("restore", lua.create_async_function(restore_last)?)
    })
}
