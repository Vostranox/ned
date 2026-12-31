// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Extensions run in separate processes to isolate crashes and avoid unstable ABIs
//! and unsafe library unloading.

pub mod host;
mod link;
mod methods;
mod output;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::ErrorKind;
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::command::Args;
use ned_core::edit::{Caps, Origin};
use ned_core::files::visit::resolve_path;
use ned_core::mode::activate;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::{DisplayAction, DisplayParams, display_buffer};
use ned_core::{CmdError, CmdResult, CommandDef, Cx, Handler, Invocation};
use ned_lua::LuaModule;
use ned_lua::mlua::{self, Lua, LuaSerdeExt, Table};
use ned_text::HistoryPolicy;

pub use self::host::{ExtensionSpec, Listed, State};
use crate::lua::raise;

pub const LIST_BUFFER: &str = "extensions";

const LIST_KIND: &str = "extensions";

const STUBS: &str = r#"
fn ned.extension.add(name: string, spec: {program: string, args?: string[], cwd?: string, options?: table<string, any>}) -- Adds an out-of-process extension: ned starts `program` once its server listens, keeps it running and stops it when the configuration that added it is rolled back; `options` sets its options by full name once it defines them.
fn ned.extension.list(): {name: string, state: "waiting"|"starting"|"running"|"restarting"|"failed", pid?: integer, restarts: integer, program: string, error?: string}[] -- The extensions, in the order they were added.
fn ned.extension.restart(name: string) -- Starts an extension again, a failed one included.
"#;

struct ExtensionModule;

impl LuaModule for ExtensionModule {
    fn name(&self) -> &'static str {
        "extension"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set("add", lua.create_function(add)?)?;
        table.set("list", lua.create_function(list)?)?;
        table.set("restart", lua.create_function(restart)?)
    }

    fn stubs(&self) -> &'static str {
        STUBS
    }
}

/// Resolve relative `cwd` from home and relative program paths containing a slash
/// from `cwd`, matching process launch.
fn add(lua: &Lua, (name, spec): (String, Table)) -> mlua::Result<()> {
    for pair in spec.pairs::<String, mlua::Value>() {
        let (field, _) = pair?;
        if !["program", "args", "cwd", "options"].contains(&field.as_str()) {
            return Err(raise(
                ErrorKind::InvalidArgument,
                format!("extension `{name}`: unknown field `{field}`"),
            ));
        }
    }
    let program: String = spec.get::<Option<String>>("program")?.ok_or_else(|| {
        raise(
            ErrorKind::InvalidArgument,
            format!("extension `{name}`: `program` is required"),
        )
    })?;
    let args: Vec<String> = spec.get::<Option<Vec<String>>>("args")?.unwrap_or_default();
    let home = ned_platform::dirs::home().unwrap_or_else(|| PathBuf::from("/"));
    let cwd = match spec.get::<Option<String>>("cwd")? {
        Some(cwd) => resolve_path(&home, Path::new(&cwd)),
        None => home,
    };
    let mut options = BTreeMap::new();
    if let Some(given) = spec.get::<Option<Table>>("options")? {
        for pair in given.pairs::<String, mlua::Value>() {
            let (option, value) = pair?;
            let value = lua.from_value::<serde_json::Value>(value).map_err(|err| {
                raise(
                    ErrorKind::InvalidArgument,
                    format!("extension `{name}`: option `{option}`: {err}"),
                )
            })?;
            options.insert(Arc::from(option), value);
        }
    }
    let spec = ExtensionSpec {
        name: Arc::from(name),
        program: PathBuf::from(program),
        args: args.into_iter().map(OsString::from).collect(),
        cwd,
        options,
    };
    let core = ned_lua::module::core(lua)?;
    let added = core
        .update(|cx| {
            let (owner, _) = ned_lua::module::owner(lua, cx.editor())?;
            Ok::<_, mlua::Error>(host::add(cx, spec, owner))
        })
        .map_err(|err| raise(ErrorKind::Internal, err))??;
    added.map_err(|message| raise(ErrorKind::Conflict, message))
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Vec<Table>> {
    let core = ned_lua::module::core(lua)?;
    let listed = core
        .update(|cx| host::list(cx.editor()))
        .map_err(|err| raise(ErrorKind::Internal, err))?;
    listed
        .into_iter()
        .map(|ext| {
            let row = lua.create_table()?;
            row.set("name", &*ext.name)?;
            row.set("state", ext.state.name())?;
            row.set("pid", ext.pid)?;
            row.set("restarts", ext.restarts)?;
            row.set("program", ned_platform::path::shown(&ext.program).as_ref())?;
            row.set("error", ext.error)?;
            Ok(row)
        })
        .collect()
}

fn restart(lua: &Lua, name: String) -> mlua::Result<()> {
    let core = ned_lua::module::core(lua)?;
    core.update(|cx| host::restart(cx, &name))
        .map_err(|err| raise(ErrorKind::Internal, err))?
        .map_err(|message| raise(ErrorKind::NotFound, message))
}

fn row(name: &str, state: &str, pid: &str, restarts: &str, program: &str) -> String {
    format!("{name:<16} {state:<11} {pid:>8} {restarts:>8}  {program}\n")
}

fn listing(listed: &[Listed]) -> String {
    let mut text = row("Extension", "State", "Pid", "Restarts", "Program");
    if listed.is_empty() {
        text.push_str("No extension: add one with ned.extension.add in init.lua.\n");
    }
    for ext in listed {
        let pid = ext.pid.map(|p| p.to_string()).unwrap_or_default();
        text.push_str(&row(
            &ext.name,
            ext.state.name(),
            &pid,
            &ext.restarts.to_string(),
            &ned_platform::path::shown(&ext.program),
        ));
        if let Some(error) = &ext.error {
            text.push_str(&format!("  last stop: {error}\n"));
        }
    }
    text
}

fn show_list(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let text = listing(&host::list(cx.editor()));
    let ed = cx.editor();
    let b = match ed.singleton(LIST_KIND) {
        Some(b) => b,
        None => {
            let b = ed.create_singleton(BufferSpec {
                history: HistoryPolicy::None,
                ..BufferSpec::new(LIST_BUFFER, BufferKind::Special).tool(LIST_KIND)
            });
            if let Some(page) = ned_core::mode::named(ed, "page") {
                activate::set_major(cx, b, page)?;
            }
            b
        }
    };
    let ed = cx.editor();
    ed.flush(b);
    let len = ed.buffers.get(b).map_or(0, |b| b.text().len());
    cx.edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(0..len, &text))
        .map_err(|e| CmdError::user(e.to_string()))?;
    let params = DisplayParams {
        select: true,
        ..DisplayParams::PLAIN
    };
    display_buffer(cx, b, DisplayAction::Other, params)
        .ok_or_else(|| CmdError::user("No window to show the extensions in"))?;
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_core::session::restore::register_singleton(reg, LIST_KIND);
    reg.command(CommandDef::anywhere(
        "extensions.list",
        "The out-of-process extensions: their state, process, restarts and program.\n\n\
         Each extension is a program `ned.extension.add` names in `init.lua`; a crashed one shows why it \
         last stopped under its line.",
        Handler::Sync(show_list),
    ))?;
    methods::install(reg)?;
    ned_lua::module::register(reg, ExtensionModule)
}
