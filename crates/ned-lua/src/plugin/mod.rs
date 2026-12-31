// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua plugin API. Before a breaking change, deprecate the old form for one minor version
//! and document the change in `docs/plugins/changelog.md`.

pub mod local;
pub mod manifest;

use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use mlua::{Lua, Table};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Invocation, SourceSpec,
};
use ned_core::cx::AsyncCx;
use ned_core::prompt::{Asker, ask_with_default};
use ned_core::registry::{RegisterError, Registrar};

use self::local::Packages;
use crate::vm::Vm;

/// Minor versions may only add to the Lua API.
pub const API_VERSION: &str = "1.0";

/// `dir-entries` depends on the dir feature being present.
pub const FEATURES: [&str; 3] = ["side-windows", "list-click", "pkg-dir"];

fn has(lua: &Lua, feature: String) -> mlua::Result<bool> {
    if FEATURES.contains(&feature.as_str()) {
        return Ok(true);
    }
    if feature == "dir-entries" {
        let dir = lua.globals().get::<Table>("ned")?.get::<Option<Table>>("dir")?;
        return Ok(
            dir.is_some_and(|d| matches!(d.get::<mlua::Value>("entries"), Ok(mlua::Value::Function(_))))
        );
    }
    Ok(false)
}

const SPEC_FIELDS: [&str; 5] = ["name", "dir", "opts", "config", "main"];

fn add(lua: &Lua, spec: Table) -> mlua::Result<()> {
    if let Some(dir) = spec.get::<Option<String>>("dir")? {
        crate::pkg::check_spec_fields(lua, &spec, &SPEC_FIELDS)?;
        local::add(lua, &spec, &dir)?;
    } else {
        crate::pkg::add(lua, &spec)?;
    }
    if let Ok(packages) = crate::pkg::Packages::of(lua)
        && let Some(cleaning) = packages.cleaning.take()
    {
        cleaning.cancel();
    }
    Ok(())
}

fn get(lua: &Lua, name: String) -> mlua::Result<Option<Table>> {
    let packages = Packages::of(lua)?;
    let found = packages
        .list
        .borrow()
        .iter()
        .find(|p| *p.name == *name)
        .map(|p| local::describe(lua, p, true))
        .transpose()?;
    match found {
        Some(local) => Ok(Some(local)),
        None => crate::pkg::info(lua, name),
    }
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Vec<Table>> {
    let packages = Packages::of(lua)?;
    let mut all = packages
        .list
        .borrow()
        .iter()
        .map(|p| local::describe(lua, p, false))
        .collect::<mlua::Result<Vec<_>>>()?;
    all.extend(crate::pkg::status(lua, ())?);
    Ok(all)
}

fn reload_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let vm = Vm::of(&core).ok_or_else(|| CmdError::user("no Lua VM"))?;
        let mut names = Packages::of(vm.lua())
            .map_err(|err| CmdError::user(err.to_string()))?
            .names();
        // A VM without `ned.pkg` has no git packages.
        let git = crate::pkg::Packages::of(vm.lua())
            .map(|p| p.names())
            .unwrap_or_default();
        for name in git {
            if !names.iter().any(|n| **n == *name) {
                names.push(Arc::from(name));
            }
        }
        let Some(first) = names.first().cloned() else {
            return Err(CmdError::user(
                "No packages (ned.pkg.add{dir = …} adds a local package)",
            ));
        };
        let spec = ArgSpec::Choose {
            prompt: Arc::from(format!("Reload package (default {first}): ")),
            source: SourceSpec::Static(names.into()),
        };
        let ArgValue::Text(name) = ask_with_default(&core, Asker::of(&inv), &spec, &first).await? else {
            return Ok(());
        };
        let name = if name.is_empty() { first } else { name };
        local::reload(&core, &name).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::api::install_with(reg, "pkg", |vm| {
        let lua = vm.lua();
        lua.set_app_data(Rc::new(Packages::default()));
        vm.set("api_version", API_VERSION)?;
        vm.set("has", lua.create_function(has)?)?;
        let ns = vm.namespace("pkg")?;
        ns.set("add", lua.create_function(add)?)?;
        ns.set("get", lua.create_function(get)?)?;
        ns.set("list", lua.create_function(list)?)?;
        Ok(())
    })?;
    reg.command(CommandDef::anywhere(
        "pkg.reload",
        "Reload a local or git package from its files. Its registrations and modules go, then it runs again.",
        Handler::Async(reload_command),
    ))?;
    Ok(())
}

pub(crate) const STUBS: &str = r#"
field ned.api_version: string -- The version of the Lua plugin API ("1.0").
fn ned.has(feature: "side-windows"|"list-click"|"pkg-dir"|"dir-entries"|string): boolean -- Whether this ned has a feature.
fn ned.pkg.add(spec: {[1]?: string, name?: string, dir: string, opts?: any, config?: fun(module: any, opts: any), main?: string}|{[1]: string, name?: string, version?: string, enabled?: boolean, deps?: string[], lazy?: {commands?: string[], modes?: string[], events?: string[], keys?: string[][]}, build?: string[], config?: fun(package: table)}) -- Adds a local package with `dir` or a Git or `file:` source at index 1.
fn ned.pkg.get(name: string): table|nil -- An added package, local or git, with its `opts` and `config`.
fn ned.pkg.list(): table[] -- Every added package, local ones first: name, dir, state, version, error (a local one's main, a git one's source and rev).
"#;
