// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use ned_core::keymap::places::Wanted;
use ned_core::registry::{RegisterError, Registrar};
use ned_lua::LuaModule;
use ned_lua::mlua::{self, Lua, Table};

use super::table::{self, Origin, Snippet};
use crate::lua::{failed, invalid};

struct SnippetModule;

impl LuaModule for SnippetModule {
    fn name(&self) -> &'static str {
        "snippet"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set("define", lua.create_function(define)?)?;
        table.set("list", lua.create_function(list)?)?;
        Ok(())
    }

    fn stubs(&self) -> &'static str {
        r#"
fn ned.snippet.define(spec: {key: string, body: string, mode?: string, doc?: string}) -- Defines a snippet: `\<snippet-trigger>\[snippet.expand]` right after `key` expands `body` (the LSP snippet syntax: `$1`, `${1:default}`, `${1|a,b|}`, `$0`). Set `mode` to a mode (including derived modes) or a language. Omit it for every buffer. Replaces a snippet with the same mode and key.
fn ned.snippet.list(): {key: string, body: string, mode?: string, doc?: string}[] -- The snippets that apply in the current buffer, the nearest mode's for each key.
"#
    }
}

fn define(lua: &Lua, spec: Table) -> mlua::Result<()> {
    let text = |field: &str| -> mlua::Result<Option<Arc<str>>> {
        Ok(spec.get::<Option<String>>(field)?.map(Arc::from))
    };
    let (Some(key), Some(body)) = (text("key")?, text("body")?) else {
        return Err(invalid("ned.snippet.define: `key` and `body` are required"));
    };
    if !table::valid_key(&key) {
        return Err(invalid(
            "ned.snippet.define: a key is a non-empty word without blanks",
        ));
    }
    let mode = text("mode")?;
    if let Some(mode) = &mode {
        ned_lua::module::mention(lua, Wanted::ModeOrLanguage, &[mode])?;
    }
    let snippet = Snippet {
        key,
        mode,
        body,
        doc: text("doc")?,
        origin: Origin::Lua,
    };
    ned_lua::module::registrar(lua, |reg| table::define(reg, snippet))
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Table> {
    let core = ned_lua::module::core(lua)?;
    let snippets = core
        .read(|r| {
            let ed = r.editor();
            let view = ed.focused_frame().and_then(|f| ed.focused_view(f));
            let buffer = view.and_then(|v| ed.views.get(v)).map(|v| v.buffer);
            buffer.map(|b| table::applying(ed, b)).unwrap_or_default()
        })
        .map_err(failed)?;
    let out = lua.create_table()?;
    for (i, s) in snippets.iter().enumerate() {
        let row = lua.create_table()?;
        row.set("key", &*s.key)?;
        row.set("body", &*s.body)?;
        row.set("mode", s.mode.as_deref())?;
        row.set("doc", s.doc.as_deref())?;
        out.set(i + 1, row)?;
    }
    Ok(out)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_lua::module::register(reg, SnippetModule)
}
