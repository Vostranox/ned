// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned.*` bindings convert arguments before borrowing the editor and results after releasing
//! it to keep Lua calls outside the borrow.

pub mod advice;
pub mod anchor;
pub mod buffer;
pub mod clipboard;
pub mod cmd;
pub mod command;
pub mod decor;
pub mod diagnostics;
pub mod env;
pub mod face;
pub mod filetype;
pub mod frame;
pub mod fs;
pub mod help;
pub mod history;
pub mod input;
pub mod jump;
pub mod kbd_macro;
pub mod keymap;
pub mod kill;
pub mod language;
pub mod list;
pub mod locus;
pub mod lua;
pub mod menu;
pub mod message;
pub mod modal;
pub mod mode;
pub mod modeline;
pub mod notify;
pub mod on;
pub mod option;
pub mod perf;
pub mod popup;
pub mod project;
pub mod prompt;
pub mod save_batch;
pub mod section;
pub mod session;
pub mod side;
pub mod space;
pub mod spawn;
pub mod store;
pub mod syntax;
pub mod tab;
pub mod test;
pub mod theme;
pub mod timer;
pub mod ui;
pub mod view;
pub mod window;

use std::path::Path;
use std::sync::Arc;

use mlua::{Lua, Table};
use ned_base::{ErrorKind, Kinded};
use ned_core::cx::{Cx, Reentrant};
use ned_core::registry::{RegisterError, Registrar};

use crate::error::{self, AsyncOutsideTask};
use crate::interrupt::TaskCtx;
pub(crate) use crate::module::core;
use crate::vm::{Shared, Vm};

/// A class must precede the namespaces that extend it.
pub(crate) const STUBS: &[&str] = &[
    buffer::STUBS,
    view::STUBS,
    window::STUBS,
    side::STUBS,
    frame::STUBS,
    tab::STUBS,
    space::STUBS,
    popup::STUBS,
    command::STUBS,
    keymap::STUBS,
    cmd::STUBS,
    modal::STUBS,
    mode::STUBS,
    filetype::STUBS,
    language::STUBS,
    syntax::STUBS,
    on::STUBS,
    option::STUBS,
    face::STUBS,
    theme::STUBS,
    modeline::STUBS,
    prompt::STUBS,
    message::STUBS,
    notify::STUBS,
    list::STUBS,
    section::STUBS,
    menu::STUBS,
    locus::STUBS,
    decor::STUBS,
    clipboard::STUBS,
    jump::STUBS,
    kill::STUBS,
    kbd_macro::STUBS,
    advice::STUBS,
    crate::plugin::STUBS,
];

pub(crate) fn install_with(
    reg: &mut Registrar<'_>,
    namespace: &str,
    add: impl FnOnce(&Vm) -> mlua::Result<()>,
) -> Result<(), RegisterError> {
    let vm = Vm::of_registrar(reg)?;
    add(&vm).map_err(|err| RegisterError::Invalid(Arc::from(format!("ned.{namespace}: {err}"))))
}

pub(crate) fn update<R>(lua: &Lua, f: impl FnOnce(&mut Cx<'_>, &Shared) -> R) -> mlua::Result<R> {
    let shared = Shared::of(lua)?;
    let core = shared.core()?;
    core.update(|cx| f(cx, &shared))
        .map_err(|err| reentrant(lua, err))
}

pub(crate) fn reentrant(lua: &Lua, err: Reentrant) -> mlua::Error {
    error::raise(lua, ErrorKind::Reentrant, err)
}

pub(crate) fn refused(lua: &Lua, err: RegisterError) -> mlua::Error {
    error::raise(lua, err.kind(), err)
}

/// A path as Lua sees it: with `/` separators on every system.
pub(crate) fn path_string(path: &Path) -> String {
    ned_platform::path::shown(path).into_owned()
}

/// How an error names the table field `key`, without running Lua code.
pub(crate) fn field_name(key: &mlua::Value) -> String {
    match key {
        mlua::Value::String(name) => name.to_string_lossy(),
        mlua::Value::Integer(index) => index.to_string(),
        other => format!("<{}>", other.type_name()),
    }
}

pub(crate) fn calling_task(lua: &Lua) -> mlua::Result<TaskCtx> {
    Shared::of(lua)?
        .running
        .task()
        .ok_or_else(|| mlua::Error::external(AsyncOutsideTask))
}

/// A spawned task can share the invocation but outlive it. Offering quit on its
/// child token would keep the entire command tree listening for later quits.
fn command_interrupt(core: &ned_core::AsyncCx, cancel: &ned_base::CancelToken) -> Option<impl Drop + use<>> {
    core.invocation()
        .filter(|inv| inv.cancel.same(cancel))
        .and_then(|_| core.keep_interruptible(cancel))
}

pub(crate) fn field<T: mlua::FromLua>(opts: Option<&Table>, name: &str) -> mlua::Result<Option<T>> {
    opts.map(|t| t.get::<Option<T>>(name))
        .transpose()
        .map(Option::flatten)
}

pub(crate) fn refuse_unknown(lua: &Lua, spec: &Table, known: &[&str], what: &str) -> mlua::Result<()> {
    for pair in spec.pairs::<mlua::Value, mlua::Value>() {
        let (key, _) = pair?;
        let listed = key
            .as_string()
            .is_some_and(|name| known.iter().any(|k| name.as_bytes().as_ref() == k.as_bytes()));
        if !listed {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!(
                    "{what}: unknown field `{}` (it reads {})",
                    field_name(&key),
                    known.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

/// The namespaces register in their own modules.
pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
