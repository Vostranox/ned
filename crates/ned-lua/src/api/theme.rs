// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua theme tables omit the theme file's `[theme]` header.

use mlua::{Lua, LuaSerdeExt, Table};
use ned_base::ErrorKind;
use ned_core::face::check::{self, Report};
use ned_core::face::{self, ThemeOrigin, theme};
use ned_core::registry::{RegisterError, Registrar};

use crate::error;

fn define(lua: &Lua, (name, table): (String, mlua::Value)) -> mlua::Result<()> {
    let table: theme::ThemeTable = lua
        .from_value(table)
        .map_err(|err| error::raise(lua, ErrorKind::InvalidArgument, format!("theme {name}: {err}")))?;
    let def =
        theme::from_table(&name, table).map_err(|err| error::raise(lua, ErrorKind::InvalidArgument, err))?;
    super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        face::define_theme(&mut Registrar::new(cx.editor(), unit, class), def);
    })
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Vec<String>> {
    super::core(lua)?
        .read(|r| {
            face::theme_names(r.editor())
                .iter()
                .map(ToString::to_string)
                .collect()
        })
        .map_err(|err| super::reentrant(lua, err))
}

/// Bind the configured theme if none is bound yet.
fn current(lua: &Lua, (): ()) -> mlua::Result<Option<String>> {
    super::update(lua, |cx, _| {
        let ed = cx.editor();
        face::realizer(ed);
        face::current_theme(ed).map(|name| name.to_string())
    })
}

const TEXT_FILE: &str = "theme.toml";

/// A newline distinguishes theme file contents from a theme name.
fn check_theme(lua: &Lua, theme: String) -> mlua::Result<Table> {
    let report = super::core(lua)?
        .read(|r| {
            let ed = r.editor();
            if theme.contains('\n') {
                return Ok(check::check(ed, &theme, TEXT_FILE));
            }
            let missing = || (ErrorKind::NotFound, format!("No theme named {theme}"));
            match face::theme_origin(ed, &theme) {
                Some((ThemeOrigin::Builtin, _)) => {
                    let source = face::builtin_source(&theme).unwrap_or_default();
                    Ok(check::check(ed, source, &face::builtin_file(&theme)))
                }
                Some((ThemeOrigin::Defined, _)) => face::defined_theme(ed, &theme)
                    .map(|def| check::check_defined(ed, def))
                    .ok_or_else(missing),
                None => Err(missing()),
            }
        })
        .map_err(|err| super::reentrant(lua, err))?
        .map_err(|r| error::raise_refusal(lua, r))?;
    report_table(lua, &report)
}

fn report_table(lua: &Lua, report: &Report) -> mlua::Result<Table> {
    let findings = lua.create_table()?;
    for finding in &report.findings {
        let row = lua.create_table()?;
        row.set("line", finding.line)?;
        row.set("level", finding.level.name())?;
        row.set("message", finding.message.as_str())?;
        findings.push(row)?;
    }
    let table = lua.create_table()?;
    table.set("passes", report.passes())?;
    table.set("findings", findings)?;
    Ok(table)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "theme", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("theme")?;
        ns.set("define", lua.create_function(define)?)?;
        ns.set("list", lua.create_function(list)?)?;
        ns.set("current", lua.create_function(current)?)?;
        ns.set("check", lua.create_function(check_theme)?)?;
        Ok(())
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.theme.define(name: string, theme: table) -- Defines a theme from a table shaped like a theme file.
fn ned.theme.list(): string[] -- The themes.
fn ned.theme.current(): string -- The bound theme.
fn ned.theme.check(theme: string): {passes: boolean, findings: {line?: integer, level: string, message: string}[]} -- Checks a theme by name or a theme file's text.
"#;
