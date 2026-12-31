// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Failed clipboard reads can fall back to cached text. The primary selection has no fallback.

use std::future::Future;
use std::sync::Arc;

use mlua::{Lua, Table};
use ned_base::ErrorKind;
use ned_core::clipboard::{self, ClipSelection, WriteOpts};
use ned_core::registry::{RegisterError, Registrar};

use super::field;
use crate::error;

fn selection_of(lua: &Lua, opts: Option<&Table>) -> mlua::Result<ClipSelection> {
    let name = field::<String>(opts, "selection")?;
    match name.as_deref() {
        None | Some("clipboard") => Ok(ClipSelection::Clipboard),
        Some("primary") => Ok(ClipSelection::Primary),
        Some(other) => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("ned.clipboard: unknown selection {other:?} (\"clipboard\" or \"primary\")"),
        )),
    }
}

fn read(lua: Lua, opts: Option<Table>) -> impl Future<Output = mlua::Result<Option<mlua::LuaString>>> {
    // Taken now, while the call runs: the future holds no borrow of the options.
    let ready = selection_of(&lua, opts.as_ref()).and_then(|selection| Ok((selection, super::core(&lua)?)));
    async move {
        let (selection, core) = ready?;
        let text = clipboard::read_text(&core, selection)
            .await
            .map_err(|err| super::reentrant(&lua, err))?;
        text.map(|text| lua.create_string(&*text)).transpose()
    }
}

/// Mark clipboard writes as our own so a later yank won't treat them as external text.
fn write(lua: &Lua, (text, opts): (mlua::LuaString, Option<Table>)) -> mlua::Result<()> {
    let selection = selection_of(lua, opts.as_ref())?;
    let exclude_from_history = field::<bool>(opts.as_ref(), "exclude_from_history")?.unwrap_or(false);
    let opts = WriteOpts {
        exclude_from_history,
        ..WriteOpts::default()
    };
    let text = Arc::from(&*text.to_str()?);
    super::update(lua, |cx, _| {
        clipboard::write_selection(cx, selection, text, opts);
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "clipboard", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("clipboard")?;
        ns.set("read", lua.create_async_function(read)?)?;
        ns.set("write", lua.create_function(write)?)?;
        Ok(())
    })
}

pub(crate) const STUBS: &str = r#"
afn ned.clipboard.read(opts?: {selection?: "clipboard"|"primary"}): string|nil -- The clipboard's text, waiting at most 400 ms for the clip thread.
fn ned.clipboard.write(text: string, opts?: {selection?: "clipboard"|"primary", exclude_from_history?: boolean}) -- Writes the clipboard, fire-and-forget.
"#;
