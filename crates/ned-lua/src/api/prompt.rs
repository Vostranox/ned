// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Prompts share the calling command's input gate. Aborting a prompt raises `quit`,
//! while cancelling its task raises `cancelled`.

use std::sync::Arc;

use mlua::{Lua, Table};
use ned_base::ErrorKind;
use ned_core::AsyncCx;
use ned_core::command::{ArgSpec, ArgValue, CmdError, Initial, SourceSpec};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};

use super::buffer::Buffer;
use super::field;
use crate::error;

type SpecOf = fn(&Lua, &mlua::Value) -> mlua::Result<(ArgSpec, Option<String>)>;

struct Call {
    core: AsyncCx,
    asker: Asker,
    spec: ArgSpec,
    label: Option<String>,
}

fn fields(lua: &Lua, arg: &mlua::Value, what: &str) -> mlua::Result<(String, Option<Table>)> {
    match arg {
        mlua::Value::String(s) => Ok((s.to_string_lossy(), None)),
        mlua::Value::Table(t) => Ok((
            t.get::<Option<String>>("prompt")?.unwrap_or_default(),
            Some(t.clone()),
        )),
        mlua::Value::Nil => Ok((String::new(), None)),
        _ => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("ned.prompt.{what} takes a prompt or a table"),
        )),
    }
}

/// Capture the token and invocation while the calling task's segment is running.
fn call(lua: &Lua, spec: ArgSpec, label: Option<String>) -> mlua::Result<Call> {
    let task = super::calling_task(lua)?;
    let core = task.core;
    let asker = Asker::for_task(&core, task.cancel)
        .map_err(|err| super::reentrant(lua, err))?
        .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "no frame to prompt in"))?;
    Ok(Call {
        core,
        asker,
        spec,
        label,
    })
}

async fn answer(lua: &Lua, call: mlua::Result<Call>) -> mlua::Result<(AsyncCx, ArgValue)> {
    let call = call?;
    let answer = prompt::ask(&call.core, call.asker, &call.spec, call.label.as_deref()).await;
    answer
        .map(|value| (call.core, value))
        .map_err(|err| lua_error(lua, &err))
}

fn lua_error(lua: &Lua, err: &CmdError) -> mlua::Error {
    match err {
        CmdError::Cancelled => error::cancelled(),
        other => error::raise_model(lua, other),
    }
}

fn text_of(value: ArgValue) -> String {
    match value {
        ArgValue::Text(text) => text.to_string(),
        ArgValue::Path(path) => super::path_string(&path),
        ArgValue::Char(c) => c.to_string(),
        ArgValue::Keys(keys) => keys.to_string(),
        other => format!("{other:?}"),
    }
}

fn add<R: mlua::IntoLua + 'static>(
    lua: &Lua,
    ns: &Table,
    name: &'static str,
    spec: SpecOf,
    convert: fn(&Lua, &AsyncCx, ArgValue) -> mlua::Result<R>,
) -> mlua::Result<()> {
    let f = lua.create_async_function(move |lua: Lua, arg: mlua::Value| {
        let started = spec(&lua, &arg).and_then(|(spec, label)| call(&lua, spec, label));
        async move {
            let (core, value) = answer(&lua, started).await?;
            convert(&lua, &core, value)
        }
    })?;
    ns.set(name, f)
}

fn text_spec(lua: &Lua, arg: &mlua::Value) -> mlua::Result<(ArgSpec, Option<String>)> {
    let (prompt, t) = fields(lua, arg, "text")?;
    let masked = field::<bool>(t.as_ref(), "masked")?.unwrap_or(false);
    let initial = match (masked, field::<String>(t.as_ref(), "initial")?) {
        (true, Some(_)) => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                "a masked prompt starts empty: it takes no `initial`",
            ));
        }
        // Masked input must stay out of both prompt history and the keystroke log.
        (true, None) => Initial::Masked,
        (false, initial) => initial.map_or(Initial::Empty, |s| Initial::Text(Arc::from(s))),
    };
    let history = field::<String>(t.as_ref(), "history")?.map(Arc::from);
    Ok((
        ArgSpec::Text {
            prompt: Arc::from(prompt),
            history,
            initial,
        },
        None,
    ))
}

fn file_spec(lua: &Lua, arg: &mlua::Value, dir_only: bool) -> mlua::Result<(ArgSpec, Option<String>)> {
    let (prompt, t) = fields(lua, arg, if dir_only { "dir" } else { "file" })?;
    Ok((
        ArgSpec::File {
            prompt: Arc::from(prompt),
            must_exist: field::<bool>(t.as_ref(), "must_exist")?.unwrap_or(false),
            dir_only,
        },
        None,
    ))
}

fn buffer_spec(lua: &Lua, arg: &mlua::Value) -> mlua::Result<(ArgSpec, Option<String>)> {
    let (prompt, t) = fields(lua, arg, "buffer")?;
    Ok((
        ArgSpec::Buffer {
            prompt: Arc::from(prompt),
            must_exist: field::<bool>(t.as_ref(), "must_exist")?.unwrap_or(false),
        },
        None,
    ))
}

fn command_spec(lua: &Lua, arg: &mlua::Value) -> mlua::Result<(ArgSpec, Option<String>)> {
    let (prompt, _) = fields(lua, arg, "command")?;
    Ok((
        ArgSpec::Command {
            query: ned_core::command::CommandQuery::All,
            prompt: Arc::from(prompt),
        },
        None,
    ))
}

fn choose_spec(lua: &Lua, arg: &mlua::Value) -> mlua::Result<(ArgSpec, Option<String>)> {
    let (prompt, t) = fields(lua, arg, "choose")?;
    let items: Vec<String> = field(t.as_ref(), "items")?.unwrap_or_default();
    let items: Arc<[Arc<str>]> = items.into_iter().map(Arc::from).collect();
    Ok((
        ArgSpec::Choose {
            prompt: Arc::from(prompt),
            source: SourceSpec::Static(items),
        },
        None,
    ))
}

fn yes_no_spec(lua: &Lua, arg: &mlua::Value) -> mlua::Result<(ArgSpec, Option<String>)> {
    let (prompt, _) = fields(lua, arg, "yes_no")?;
    Ok((
        ArgSpec::YesNo {
            prompt: Arc::from(prompt),
        },
        None,
    ))
}

fn char_spec(lua: &Lua, arg: &mlua::Value) -> mlua::Result<(ArgSpec, Option<String>)> {
    let (prompt, _) = fields(lua, arg, "char")?;
    Ok((ArgSpec::Char, Some(prompt)))
}

fn key_spec(lua: &Lua, arg: &mlua::Value) -> mlua::Result<(ArgSpec, Option<String>)> {
    let (prompt, _) = fields(lua, arg, "key")?;
    Ok((ArgSpec::KeySeq, Some(prompt)))
}

fn as_text(_: &Lua, _: &AsyncCx, value: ArgValue) -> mlua::Result<String> {
    Ok(text_of(value))
}

fn as_bool(lua: &Lua, _: &AsyncCx, value: ArgValue) -> mlua::Result<bool> {
    match value {
        ArgValue::Bool(b) => Ok(b),
        other => Err(error::raise(
            lua,
            ErrorKind::Internal,
            format!("a yes-or-no prompt answered {other:?}"),
        )),
    }
}

fn as_buffer(lua: &Lua, _: &AsyncCx, value: ArgValue) -> mlua::Result<mlua::Value> {
    match value {
        ArgValue::Buffer(b) => mlua::IntoLua::into_lua(Buffer::new(b), lua),
        other => mlua::IntoLua::into_lua(text_of(other), lua),
    }
}

fn as_command(lua: &Lua, core: &AsyncCx, value: ArgValue) -> mlua::Result<String> {
    let ArgValue::Command(id) = value else {
        return Ok(text_of(value));
    };
    core.read(|r| r.editor().reg.commands.get(id).map(|d| d.name.to_string()))
        .map_err(|err| super::reentrant(lua, err))?
        .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, "the command was removed"))
}

/// A command started from a secret prompt must see empty input.
fn parent(lua: &Lua, (): ()) -> mlua::Result<Option<Table>> {
    let core = super::core(lua)?;
    let Some(inv) = core.invocation() else {
        return Ok(None);
    };
    let found = core
        .read(|r| {
            let ed = r.editor();
            let id = prompt::buffer::started_from(ed, Some(inv.id), inv.view)?;
            let depth = ed.prompts.get(id)?.depth;
            let input = if prompt::buffer::is_secret(ed, id) {
                String::new()
            } else {
                prompt::buffer::input(ed, id)?
            };
            Some((prompt::buffer::label(ed, id)?, input, depth))
        })
        .map_err(|err| super::reentrant(lua, err))?;
    let Some((label, input, depth)) = found else {
        return Ok(None);
    };
    let t = lua.create_table()?;
    t.set("label", label)?;
    t.set("input", input)?;
    t.set("depth", depth)?;
    Ok(Some(t))
}

fn resolve(lua: &Lua, (): ()) -> mlua::Result<bool> {
    let core = super::core(lua)?;
    let Some(inv) = core.invocation() else {
        return Ok(false);
    };
    core.update(|cx| prompt::launch::resolve_now(cx, inv.id))
        .map_err(|err| super::reentrant(lua, err))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "prompt", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("prompt")?;
        ns.set("parent", lua.create_function(parent)?)?;
        ns.set("resolve", lua.create_function(resolve)?)?;
        add(lua, &ns, "text", text_spec, as_text)?;
        add(lua, &ns, "file", |lua, arg| file_spec(lua, arg, false), as_text)?;
        add(lua, &ns, "dir", |lua, arg| file_spec(lua, arg, true), as_text)?;
        add(lua, &ns, "buffer", buffer_spec, as_buffer)?;
        add(lua, &ns, "command", command_spec, as_command)?;
        add(lua, &ns, "choose", choose_spec, as_text)?;
        add(lua, &ns, "yes_no", yes_no_spec, as_bool)?;
        add(lua, &ns, "char", char_spec, as_text)?;
        add(lua, &ns, "key", key_spec, as_text)
    })
}

pub(crate) const STUBS: &str = r#"
afn ned.prompt.text(spec: string|{prompt: string, history?: string, initial?: string, masked?: boolean}): string -- Reads a string; `masked`, a secret drawn as `*`s.
afn ned.prompt.file(spec: string|{prompt: string, must_exist?: boolean}): string -- Reads a file name.
afn ned.prompt.dir(spec: string|{prompt: string, must_exist?: boolean}): string -- Reads a directory name.
afn ned.prompt.buffer(spec: string|{prompt: string, must_exist?: boolean}): ned.Buffer|string -- Reads a buffer.
afn ned.prompt.command(spec?: string|{prompt: string}): ned.CommandName -- Reads a command name.
afn ned.prompt.choose(spec: {prompt: string, items: string[]}): string -- Reads one of `items`.
afn ned.prompt.yes_no(prompt: string): boolean -- Asks y or n.
afn ned.prompt.char(prompt: string): string -- Reads one character.
afn ned.prompt.key(prompt: string): string -- Reads a key sequence.
fn ned.prompt.parent(): {label: string, input: string, depth: integer}? -- The prompt the calling command was started from.
fn ned.prompt.resolve(): boolean -- Closes the calling launcher's prompt chain now.
"#;
