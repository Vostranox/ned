// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua definitions follow the language manifest except for `inherit` and `indent`.
//! Rollback restores both the language registry and the affected mode settings.

use std::path::Path;
use std::sync::Arc;

use mlua::{Lua, LuaSerdeExt, Table};
use ned_base::{ErrorKind, Kinded};
use ned_core::keymap::places::Wanted;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::languages::{self, DefineExtras};

use super::refuse_unknown;
use super::view::buffer_of;
use crate::error;

const FIELDS: [&str; 15] = [
    "display_name",
    "files",
    "interpreters",
    "first_line",
    "sniff",
    "injection",
    "injectable",
    "errors",
    "skip",
    "grammar",
    "queries",
    "fontify",
    "formatter",
    "inherit",
    "indent",
];

const INDENT_FIELDS: [&str; 3] = ["offset", "tab_width", "use_tabs"];

fn manifest(lua: &Lua, spec: &Table) -> mlua::Result<String> {
    let mut json: serde_json::Value = lua.from_value(mlua::Value::Table(spec.clone()))?;
    if let Some(map) = json.as_object_mut() {
        map.remove("inherit");
        map.remove("indent");
    }
    let invalid = |err: &dyn std::fmt::Display| error::raise(lua, ErrorKind::InvalidArgument, err);
    let table = toml::Table::try_from(json).map_err(|err| invalid(&err))?;
    toml::to_string(&table).map_err(|err| invalid(&err))
}

fn extras(lua: &Lua, spec: &Table) -> mlua::Result<DefineExtras> {
    let mut extras = DefineExtras {
        inherit: spec.get("inherit")?,
        ..DefineExtras::default()
    };
    if let Some(indent) = spec.get::<Option<Table>>("indent")? {
        refuse_unknown(lua, &indent, &INDENT_FIELDS, "language `indent`")?;
        extras.offset = indent.get("offset")?;
        extras.tab_width = indent.get("tab_width")?;
        extras.use_tabs = indent.get("use_tabs")?;
    }
    Ok(extras)
}

fn define(lua: &Lua, (name, spec): (String, Table)) -> mlua::Result<()> {
    refuse_unknown(lua, &spec, &FIELDS, &format!("language `{name}`"))?;
    let manifest = manifest(lua, &spec)?;
    let extras = extras(lua, &spec)?;
    let needs = extras
        .inherit
        .iter()
        .map(|l| (Wanted::Language, l.clone()))
        .collect();
    crate::unit::after_names(lua, needs, None, move |lua| {
        let defined = super::update(lua, |cx, shared| {
            let ed = cx.editor();
            let (registry, id) = languages::define(languages::languages(ed), &name, &manifest, &extras)?;
            let (unit, class) = shared.units.owner(ed);
            languages::install_definition(&mut Registrar::new(ed, unit, class), registry, id);
            Ok::<_, ned_core::command::CmdError>(())
        })?;
        defined.map_err(|err| error::raise(lua, err.kind(), err))?;
        Ok(super::modal::Registration::new(|_| {}))
    })?;
    crate::unit::resolve_names(lua)
}

fn get(lua: &Lua, name: String) -> mlua::Result<Option<Table>> {
    let def = super::update(lua, |cx, _| {
        let all = languages::languages(cx.editor());
        all.by_name(&name).and_then(|id| all.get(id))
    })?;
    let Some(def) = def else {
        return Ok(None);
    };
    let table = lua.create_table()?;
    table.set("name", &*def.name)?;
    table.set("display_name", &*def.display_name)?;
    let strings = |items: &[Arc<str>]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    table.set("files", strings(&def.detect.files))?;
    table.set("interpreters", strings(&def.detect.interpreters))?;
    table.set("grammar", def.grammar.as_ref().map(|g| g.name.to_string()))?;
    table.set("injection", def.injection.as_deref())?;
    table.set("formatter", def.formatter.as_deref())?;
    table.set("syntactic", def.fontify.syntactic)?;
    Ok(Some(table))
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Vec<String>> {
    let mut names = super::update(lua, |cx, _| {
        languages::languages(cx.editor())
            .iter()
            .map(|def| def.name.to_string())
            .collect::<Vec<_>>()
    })?;
    names.sort();
    Ok(names)
}

fn detect(lua: &Lua, (path, head): (String, Option<String>)) -> mlua::Result<Option<String>> {
    super::update(lua, |cx, _| {
        let all = languages::languages(cx.editor());
        let path = Path::new(&path);
        let id = match &head {
            Some(head) => all.for_file_head(path, head),
            None => all.for_file(path, ""),
        };
        id.and_then(|id| all.get(id)).map(|def| def.name.to_string())
    })
}

fn of(lua: &Lua, buf: mlua::Value) -> mlua::Result<Option<String>> {
    let buffer = buffer_of(lua, &buf)?;
    let core = super::core(lua)?;
    let buffer = buffer.or_else(|| super::buffer::focused(&core));
    super::update(lua, |cx, _| {
        languages::language_def(cx.editor(), buffer?).map(|def| def.name.to_string())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "language", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("language")?;
        ns.set("define", lua.create_function(define)?)?;
        ns.set("get", lua.create_function(get)?)?;
        ns.set("list", lua.create_function(list)?)?;
        ns.set("detect", lua.create_function(detect)?)?;
        ns.set("of", lua.create_function(of)?)
    })
}

pub const STUBS: &str = r#"
fn ned.language.define(name: string, spec: table) -- Define or redefine a language: a manifest's fields (files, interpreters, first_line, sniff, injection, injectable, errors, skip, grammar, queries, fontify, formatter) plus inherit and indent = {offset, tab_width, use_tabs}.
fn ned.language.get(name: string): table|nil -- A language's name, display_name, files, interpreters, grammar, injection, formatter and syntactic (whether the syntax table fontifies it).
fn ned.language.list(): string[] -- Every language's name, sorted.
fn ned.language.detect(path: string, head?: string): string|nil -- The language a file is detected as, by its name and the head of its text.
fn ned.language.of(buf?: ned.Buffer): string|nil -- The buffer's language (its major mode's, or the nearest parent's).
"#;
