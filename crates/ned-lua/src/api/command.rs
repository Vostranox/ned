// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Resolve arguments once for all selections. `run` can yield, but `each` cannot.
//! Nested commands share the outer invocation's undo node. Only the outer command
//! manages the input gate and records `last_command`.

use std::future::{Future, poll_fn};
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;

use mlua::{Function, Lua, Table};
use ned_base::{CommandId, ErrorKind, FrameId, Kinded, Pos, UnitId, ViewId};
use ned_core::command::def::Alias;
use ned_core::command::dispatch::{ResolvedCall, run_nested, run_outermost_with, with_script_error_data};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CommandDef, CommandKind, CommandPlace, DelSel, Handler,
    Initial, Invocation, InvokeOrigin, Prefix, SourceSpec,
};
use ned_core::keymap::describe::KeyNames;
use ned_core::keymap::map::PrefixScale;
use ned_core::keymap::places::Wanted;
use ned_core::keymap::{KeySeq, SlotKey};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Value};
use ned_core::view::ops::locate;
use ned_core::{AsyncCx, Editor};

use super::buffer::Buffer;
use super::modal::Registration;
use super::refuse_unknown;
use crate::callable::{Convention, Held, LuaFn};
use crate::convert;
use crate::error::{self, Refusal};
use crate::interrupt::TaskCtx;
use crate::vm::Shared;

const FLAGS: &[(&str, CmdFlags)] = &[
    ("keep_selection", CmdFlags::KEEP_SELECTION),
    ("keep_goal", CmdFlags::KEEP_GOAL),
    ("shift_select", CmdFlags::SHIFT_SELECT),
    ("requires_writable", CmdFlags::REQUIRES_WRITABLE),
    ("amalgamate", CmdFlags::AMALGAMATE),
    ("kill", CmdFlags::KILL),
    ("yank", CmdFlags::YANK),
    ("undo", CmdFlags::UNDO),
    ("no_repeat", CmdFlags::NO_REPEAT),
    ("no_history", CmdFlags::NO_HISTORY),
    ("mc_blocked", CmdFlags::MC_BLOCKED),
    ("agent_safe", CmdFlags::AGENT_SAFE),
    ("push_mark", CmdFlags::PUSH_MARK),
    ("background", CmdFlags::BACKGROUND),
    ("launcher", CmdFlags::LAUNCHER),
];

const SPEC: [&str; 10] = [
    "doc", "args", "modes", "states", "systems", "internal", "flags", "delsel", "run", "each",
];

/// `\[command.execute]` uses the first sentence as an annotation.
const DOC_LINE: usize = 80;

fn define(lua: &Lua, (name, spec): (String, Table)) -> mlua::Result<Registration> {
    refuse_unknown(lua, &spec, &SPEC, &format!("command `{name}`"))?;
    let bad = |message: String| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("command `{name}`: {message}"),
        )
    };
    let doc: String = spec
        .get::<Option<String>>("doc")?
        .ok_or_else(|| bad("a doc string is required".into()))?;
    check_doc(&doc).map_err(bad)?;
    let (func, convention) = match (
        spec.get::<Option<Function>>("run")?,
        spec.get::<Option<Function>>("each")?,
    ) {
        (Some(run), None) => (run, Convention::Command),
        (None, Some(each)) => (each, Convention::Each),
        (Some(_), Some(_)) => return Err(bad("give `run` or `each`, not both".into())),
        (None, None) => return Err(bad("a `run` or an `each` function is required".into())),
    };
    crate::module::mention_in_doc(lua, &doc)?;
    let shared = Shared::of(lua)?;
    let args = arg_specs(lua, &shared, spec.get("args")?)?;
    let flags = flags(lua, &spec)?;
    let delsel = delsel(lua, spec.get("delsel")?)?;
    let modes = spec.get::<Option<Vec<String>>>("modes")?;
    let states = spec.get::<Option<Vec<String>>>("states")?;
    let systems = spec
        .get::<Option<Vec<String>>>("systems")?
        .map(command_systems)
        .transpose()
        .map_err(bad)?;
    let internal = match spec.get::<mlua::Value>("internal")? {
        mlua::Value::Nil => false,
        mlua::Value::Boolean(value) => value,
        _ => return Err(bad("internal must be a boolean".into())),
    };
    let place: CommandPlace = match (modes, states, internal) {
        (None, None, false) => CommandPlace::Anywhere,
        (None, None, true) => CommandPlace::Internal,
        (Some(names), None, false) | (None, Some(names), false)
            if names.is_empty() || names.iter().any(|name| name.trim().is_empty()) =>
        {
            return Err(bad("a place needs at least one nonempty name".into()));
        }
        (Some(names), None, false) => {
            let written: Vec<&str> = names.iter().map(String::as_str).collect();
            crate::module::mention(lua, Wanted::Mode, &written)?;
            CommandPlace::Modes(names.into())
        }
        (None, Some(names), false) => {
            let written: Vec<&str> = names.iter().map(String::as_str).collect();
            crate::module::mention(lua, Wanted::Situation, &written)?;
            CommandPlace::States(names.into())
        }
        _ => return Err(bad("give only one of modes, states, or internal".into())),
    };
    let script = Rc::new(LuaFn::command(&shared, func, convention)?);
    let run = shared.held.insert(Held::Function(script));
    let doc = place.document(&doc);
    let mut def = CommandDef::documented(
        place,
        &name,
        doc,
        Handler::Script {
            run,
            per_selection: convention == Convention::Each,
        },
    )
    .with_flags(flags)
    .with_args(args);
    if let Some((names, supported)) = systems {
        def = def.only_on(&names, supported);
    }
    if convention == Convention::Each || flags.contains(CmdFlags::REQUIRES_WRITABLE) {
        def = def.on_text();
    }
    def.delsel = delsel;
    let registered = super::update(lua, |cx, shared| register(cx.editor(), shared, def))?;
    let (id, unit) = registered.map_err(|r| error::raise_refusal(lua, r))?;
    shared.units.count(|r| r.commands += 1);
    Ok(removal(id, unit))
}

fn register(ed: &mut Editor, shared: &Shared, def: CommandDef) -> Result<(CommandId, UnitId), Refusal> {
    let (unit, class) = shared.units.owner(ed);
    let mut reg = Registrar::new(ed, unit, class);
    // Re-evaluating configuration can redefine its own commands.
    let defined = if shared.units.evaluating() {
        reg.command_replacing(def, |owner| shared.units.user_unit(owner))
    } else {
        reg.command(def)
    };
    let id = defined.map_err(|err| error::refusal(&err))?;
    Ok((id, unit))
}

fn removal(id: CommandId, unit: UnitId) -> Registration {
    Registration::new(move |cx| {
        let commands = &mut cx.editor().reg.commands;
        if commands.get(id).is_some_and(|c| c.owner == unit) {
            commands.remove_command(id);
        }
    })
}

fn check_doc(doc: &str) -> Result<(), String> {
    let first = doc.lines().next().unwrap_or_default();
    if first.trim().is_empty() || first.chars().count() > DOC_LINE {
        return Err(format!(
            "the doc string's first line must say what it does in at most {DOC_LINE} characters"
        ));
    }
    Ok(())
}

const ALIAS: [&str; 3] = ["prefix", "args", "doc"];

/// Aliases inherit the target's flags, modes and delete-selection rule so behavior
/// such as kill merging survives the alias.
fn alias(lua: &Lua, (name, target, opts): (String, String, Option<Table>)) -> mlua::Result<Registration> {
    let bad = |message: String| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("alias `{name}`: {message}"),
        )
    };
    let (scale, args, doc) = match &opts {
        Some(opts) => {
            refuse_unknown(lua, opts, &ALIAS, &format!("alias `{name}`"))?;
            let scale = match opts.get::<mlua::Value>("prefix")? {
                mlua::Nil => None,
                value => Some(prefix_scale_of(lua, value)?),
            };
            let args = match opts.get::<Option<Table>>("args")? {
                Some(values) => Some(script_values(lua, &values)?),
                None => None,
            };
            (scale, args, opts.get::<Option<String>>("doc")?)
        }
        None => (None, None, None),
    };
    if let Some(doc) = &doc {
        check_doc(doc).map_err(bad)?;
    }
    let doc = doc.unwrap_or_else(|| alias_doc(&target, scale));
    let registered = super::update(lua, |cx, shared| {
        let ed = cx.editor();
        let found = ed.reg.commands.id(&target).and_then(|id| ed.reg.commands.get(id));
        let Some(of) = found else {
            return Err((ErrorKind::NotFound, format!("no command `{target}`")));
        };
        let mut def = CommandDef::documented(
            of.place.clone(),
            &name,
            of.place.document(&doc),
            Handler::Alias(Rc::new(Alias {
                target: of.id,
                scale,
                args,
                doc: doc.into(),
            })),
        )
        .with_flags(of.flags);
        def.unavailable = of.unavailable.clone();
        def.delsel = of.delsel;
        register(ed, shared, def)
    })?;
    let (id, unit) = registered.map_err(|r| error::raise_refusal(lua, r))?;
    Shared::of(lua)?.units.count(|r| r.commands += 1);
    Ok(removal(id, unit))
}

fn alias_doc(target: &str, scale: Option<PrefixScale>) -> String {
    match scale {
        None | Some(PrefixScale::Times(1)) => format!("Run {target}."),
        Some(PrefixScale::Times(n)) => format!("Run {target} with the prefix argument times {n}."),
        Some(PrefixScale::Universal) => format!("Run {target} with one more \\[prefix.universal]."),
    }
}

pub(crate) fn script_values(lua: &Lua, values: &Table) -> mlua::Result<Arc<[Value]>> {
    let shared = Shared::of(lua)?;
    values
        .sequence_values::<mlua::Value>()
        .map(|value| convert::from_lua(&shared, value?))
        .collect()
}

pub(crate) fn prefix_scale_of(lua: &Lua, value: mlua::Value) -> mlua::Result<PrefixScale> {
    match value {
        mlua::Value::Integer(n) => Ok(PrefixScale::Times(n)),
        mlua::Value::Number(n) if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 => {
            Ok(PrefixScale::Times(n as i64))
        }
        mlua::Value::String(s) if &*s.as_bytes() == b"C-u" => Ok(PrefixScale::Universal),
        other => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!(
                "`prefix` is a whole number or \"C-u\", not {}",
                match &other {
                    mlua::Value::String(s) => format!("\"{}\"", s.to_string_lossy()),
                    other => format!("a {}", other.type_name()),
                }
            ),
        )),
    }
}

fn command_systems(mut names: Vec<String>) -> Result<(String, bool), String> {
    if names.is_empty() {
        return Err("give at least one system (linux, macos, windows)".into());
    }
    names.sort_unstable();
    names.dedup();
    let mut labels = Vec::new();
    let mut supported = false;
    for name in names {
        labels.push(match name.as_str() {
            "linux" => "Linux",
            "macos" => "macOS",
            "windows" => "Windows",
            _ => return Err(format!("unknown system `{name}` (linux, macos, windows)")),
        });
        supported |= name == std::env::consts::OS;
    }
    Ok((labels.join(" and "), supported))
}

fn flags(lua: &Lua, spec: &Table) -> mlua::Result<CmdFlags> {
    let Some(names) = spec.get::<Option<Vec<String>>>("flags")? else {
        return Ok(CmdFlags::empty());
    };
    names.iter().try_fold(CmdFlags::empty(), |flags, name| {
        FLAGS
            .iter()
            .find(|(known, _)| known == name)
            .map(|&(_, flag)| flags | flag)
            .ok_or_else(|| {
                error::raise(
                    lua,
                    ErrorKind::InvalidArgument,
                    format!("unknown command flag `{name}`"),
                )
            })
    })
}

fn delsel(lua: &Lua, name: Option<String>) -> mlua::Result<Option<DelSel>> {
    let Some(name) = name else {
        return Ok(None);
    };
    match name.as_str() {
        "replace" => Ok(Some(DelSel::Replace)),
        "yank" => Ok(Some(DelSel::Yank)),
        "supersede" => Ok(Some(DelSel::Supersede)),
        other => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("unknown delsel `{other}` (replace, yank, supersede)"),
        )),
    }
}

/// Custom resolvers run as tasks and may suspend before the command body starts.
fn arg_specs(lua: &Lua, shared: &Rc<Shared>, list: Option<Vec<mlua::Value>>) -> mlua::Result<Vec<ArgSpec>> {
    list.unwrap_or_default()
        .into_iter()
        .map(|arg| match arg {
            mlua::Value::String(name) => named_arg(lua, &name.to_str()?),
            mlua::Value::Table(t) => prompt_arg(lua, shared, &t),
            other => Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!(
                    "an argument spec is a name or a table, not a {}",
                    other.type_name()
                ),
            )),
        })
        .collect()
}

fn named_arg(lua: &Lua, name: &str) -> mlua::Result<ArgSpec> {
    Ok(match name {
        "prefix_raw" => ArgSpec::PrefixRaw,
        "prefix_num" => ArgSpec::PrefixNum,
        "region" => ArgSpec::Region,
        "active_region" => ArgSpec::ActiveRegion,
        "char" => ArgSpec::Char,
        "key_seq" => ArgSpec::KeySeq,
        "clipboard" => ArgSpec::Clipboard,
        other => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!(
                    "unknown argument `{other}` (prefix_raw, prefix_num, region, active_region, char, key_seq, clipboard)"
                ),
            ));
        }
    })
}

const PROMPT_FIELDS: [&str; 14] = [
    "text",
    "history",
    "initial",
    "masked",
    "file",
    "dir",
    "must_exist",
    "buffer",
    "command",
    "choose",
    "items",
    "source",
    "yes_no",
    "custom",
];

fn prompt_arg(lua: &Lua, shared: &Rc<Shared>, t: &Table) -> mlua::Result<ArgSpec> {
    refuse_unknown(lua, t, &PROMPT_FIELDS, "argument")?;
    let prompt = |field: &str| -> mlua::Result<Option<Arc<str>>> {
        Ok(t.get::<Option<String>>(field)?.map(Arc::from))
    };
    let must_exist = t.get::<Option<bool>>("must_exist")?.unwrap_or(false);
    if let Some(prompt) = prompt("text")? {
        let masked = t.get::<Option<bool>>("masked")?.unwrap_or(false);
        let initial = match (masked, t.get::<Option<String>>("initial")?.as_deref()) {
            (true, Some(_)) => {
                return Err(error::raise(
                    lua,
                    ErrorKind::InvalidArgument,
                    "a masked argument starts empty: it takes no `initial`",
                ));
            }
            (true, None) => Initial::Masked,
            (false, None) => Initial::Empty,
            (false, Some("region")) => Initial::Region,
            (false, Some(text)) => Initial::Text(Arc::from(text)),
        };
        let history = t.get::<Option<String>>("history")?.map(Arc::from);
        return Ok(ArgSpec::Text {
            prompt,
            history,
            initial,
        });
    }
    for (field, dir_only) in [("file", false), ("dir", true)] {
        if let Some(prompt) = prompt(field)? {
            return Ok(ArgSpec::File {
                prompt,
                must_exist,
                dir_only,
            });
        }
    }
    if let Some(prompt) = prompt("buffer")? {
        return Ok(ArgSpec::Buffer { prompt, must_exist });
    }
    if let Some(prompt) = prompt("command")? {
        return Ok(ArgSpec::Command {
            prompt,
            query: ned_core::command::CommandQuery::All,
        });
    }
    if let Some(prompt) = prompt("choose")? {
        let source = match (
            t.get::<Option<Vec<String>>>("items")?,
            t.get::<mlua::Value>("source")?,
        ) {
            (Some(items), _) => SourceSpec::Static(items.into_iter().map(Arc::from).collect()),
            (None, mlua::Value::String(name)) => SourceSpec::Named(Arc::from(name.to_str()?.as_ref())),
            (None, mlua::Value::Function(f)) => SourceSpec::Script(shared.held.insert(Held::Function(
                Rc::new(LuaFn::command(shared, f, Convention::Plain)?),
            ))),
            _ => {
                return Err(error::raise(
                    lua,
                    ErrorKind::InvalidArgument,
                    "a `choose` argument needs `items`, or a `source` name or function",
                ));
            }
        };
        return Ok(ArgSpec::Choose { prompt, source });
    }
    if let Some(prompt) = prompt("yes_no")? {
        return Ok(ArgSpec::YesNo { prompt });
    }
    if let Some(f) = t.get::<Option<Function>>("custom")? {
        return Ok(ArgSpec::Custom(Callback::Script(Rc::new(LuaFn::command(
            shared,
            f,
            Convention::Plain,
        )?))));
    }
    Err(error::raise(
        lua,
        ErrorKind::InvalidArgument,
        "an argument table needs a prompt (`text`, `file`, `dir`, `buffer`, `command`, `choose`, `yes_no`) or `custom`",
    ))
}

const RUN: [&str; 2] = ["view", "prefix"];

/// Capture the caller's invocation before yielding so nested edits share its undo node.
struct Run {
    task: TaskCtx,
    command: CommandId,
    args: Option<Args>,
    outer: Option<Invocation>,
    view: Option<ViewId>,
    prefix: Option<Prefix>,
}

fn run(
    lua: Lua,
    (name, args, opts): (String, Option<Table>, Option<Table>),
) -> impl Future<Output = mlua::Result<()>> {
    let started = prepare(&lua, &name, args, opts.as_ref());
    async move {
        let run = started?;
        let command = run.task.command.clone();
        command
            .upgrade()
            .ok_or_else(error::cancelled)?
            .set(Some(Box::pin(invoke(lua, run))));
        poll_fn(move |cx| {
            let Some(slot) = command.upgrade() else {
                return Poll::Ready(Err(error::cancelled()));
            };
            let Some(mut call) = slot.take() else {
                return Poll::Ready(Err(error::cancelled()));
            };
            let polled = call.as_mut().poll(cx);
            if polled.is_pending() {
                slot.set(Some(call));
            }
            polled
        })
        .await
    }
}

async fn invoke(lua: Lua, run: Run) -> mlua::Result<()> {
    let core = &run.task.core;
    let command = async {
        match run.outer {
            Some(mut outer) => {
                if let Some(view) = run.view {
                    outer.frame = frame_of(core, view).unwrap_or(outer.frame);
                    outer.view = view;
                }
                if let Some(prefix) = run.prefix {
                    outer.prefix = prefix;
                }
                run_nested(core, &outer, run.command, InvokeOrigin::Lua, run.args).await
            }
            None => run_outside(&run.task, run.command, run.args, run.view, run.prefix).await,
        }
    };
    if let Err((err, data)) = with_script_error_data(command).await {
        let err = with_keys(core, err);
        let shared = Shared::of(&lua)?;
        let data = data.and_then(|r| shared.held.value(&r)).unwrap_or_default();
        return Err(error::with_data(
            &lua,
            error::ApiError::new(err.kind(), err.to_string()),
            data,
        )?);
    }
    Ok(())
}

fn prepare(lua: &Lua, name: &str, args: Option<Table>, opts: Option<&Table>) -> mlua::Result<Run> {
    let shared = Shared::of(lua)?;
    let task = super::calling_task(lua)?;
    let (view, prefix) = match opts {
        Some(opts) => {
            refuse_unknown(lua, opts, &RUN, "ned.command.run")?;
            let view = opts.get::<mlua::Value>("view")?;
            let view = match view {
                mlua::Nil => None,
                value => Some(convert::view_id(&value).ok_or_else(|| {
                    error::raise(
                        lua,
                        ErrorKind::InvalidArgument,
                        "ned.command.run: `view` is not a view",
                    )
                })?),
            };
            (
                view,
                opts.get::<Option<mlua::Value>>("prefix")?
                    .map(|p| prefix_of(lua, p))
                    .transpose()?,
            )
        }
        None => (None, None),
    };
    let found = task
        .core
        .read(|r| {
            let commands = &r.editor().reg.commands;
            let id = commands.id(name)?;
            Some((id, Arc::clone(&commands.get(id)?.args)))
        })
        .map_err(|err| super::reentrant(lua, err))?;
    let Some((command, specs)) = found else {
        return Err(error::raise(
            lua,
            ErrorKind::NotFound,
            format!("no command `{name}`"),
        ));
    };
    let args = args
        .map(|values| arg_values(lua, &shared, &specs, &values))
        .transpose()?;
    Ok(Run {
        outer: task.core.invocation(),
        task,
        command,
        args,
        view,
        prefix,
    })
}

/// `{4}` means one universal prefix and `{16}` means two. A bare `4` is numeric.
pub(crate) fn prefix_of(lua: &Lua, value: mlua::Value) -> mlua::Result<Prefix> {
    match value {
        mlua::Nil => Ok(Prefix::None),
        mlua::Value::Integer(n) => Ok(Prefix::Number(n)),
        mlua::Value::Number(n) if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 => {
            Ok(Prefix::Number(n as i64))
        }
        mlua::Value::String(s) if &*s.as_bytes() == b"-" => Ok(Prefix::Minus),
        mlua::Value::Table(t) => {
            let n: i64 = t.get(1)?;
            let mut times = 0_u8;
            let mut left = n;
            while left > 1 && left % 4 == 0 {
                left /= 4;
                times = times.saturating_add(1);
            }
            Ok(if left == 1 && times > 0 {
                Prefix::Universal(times)
            } else {
                Prefix::Number(n)
            })
        }
        other => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!(
                "a prefix argument is a number, {{4}} or \"-\", not a {}",
                other.type_name()
            ),
        )),
    }
}

fn arg_values(lua: &Lua, shared: &Rc<Shared>, specs: &[ArgSpec], values: &Table) -> mlua::Result<Args> {
    let values: Vec<mlua::Value> = values
        .sequence_values::<mlua::Value>()
        .collect::<mlua::Result<_>>()?;
    let args = values
        .into_iter()
        .enumerate()
        .map(|(i, value)| arg_value(lua, shared, specs.get(i), value))
        .collect::<mlua::Result<Vec<_>>>()?;
    Ok(Args(args.into_iter().collect()))
}

/// Explicit arguments must match the core resolver's representations.
fn arg_value(
    lua: &Lua,
    shared: &Rc<Shared>,
    spec: Option<&ArgSpec>,
    value: mlua::Value,
) -> mlua::Result<ArgValue> {
    Ok(match (spec, value) {
        (Some(ArgSpec::PrefixRaw), value) => ArgValue::Prefix(prefix_of(lua, value)?),
        (Some(ArgSpec::PrefixNum), value) => ArgValue::Number(prefix_of(lua, value)?.numeric()),
        (Some(ArgSpec::Region | ArgSpec::ActiveRegion), mlua::Nil) => ArgValue::NoRegion,
        (Some(ArgSpec::Region | ArgSpec::ActiveRegion), mlua::Value::Table(t)) => {
            ArgValue::Region(region(lua, t.get(1)?, t.get(2)?)?)
        }
        (Some(ArgSpec::Command { .. }), mlua::Value::String(s)) => {
            ArgValue::Command(command_named(lua, &s.to_str()?)?)
        }
        (Some(ArgSpec::KeySeq), mlua::Value::String(s)) => ArgValue::Keys(key_seq(lua, &s.to_str()?)?),
        (Some(ArgSpec::Char | ArgSpec::Delimiter), mlua::Value::String(s)) => {
            match s.to_str()?.chars().next() {
                Some(c) => ArgValue::Char(c),
                None => {
                    return Err(error::raise(
                        lua,
                        ErrorKind::InvalidArgument,
                        "an empty character",
                    ));
                }
            }
        }
        (Some(ArgSpec::File { .. } | ArgSpec::VisitFile { .. }), mlua::Value::String(s)) => {
            ArgValue::Path(s.to_str()?.as_ref().into())
        }
        (Some(ArgSpec::Buffer { .. }), mlua::Value::UserData(ud)) => {
            ArgValue::Buffer(ud.borrow::<Buffer>()?.id())
        }
        (Some(ArgSpec::YesNo { .. }), mlua::Value::Boolean(b)) => ArgValue::Bool(b),
        (
            Some(ArgSpec::Text { .. } | ArgSpec::Choose { .. } | ArgSpec::Clipboard | ArgSpec::Buffer { .. }),
            mlua::Value::String(s),
        ) => ArgValue::Text(Arc::from(s.to_str()?.as_ref())),
        (_, value) => ArgValue::Value(convert::from_lua(shared, value)?),
    })
}

fn region(lua: &Lua, a: Pos, b: Pos) -> mlua::Result<std::ops::Range<Pos>> {
    if a > b {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("the region {a}..{b} ends before it starts"),
        ));
    }
    Ok(a..b)
}

fn command_named(lua: &Lua, name: &str) -> mlua::Result<CommandId> {
    super::core(lua)?
        .read(|r| r.editor().reg.commands.id(name))
        .map_err(|err| super::reentrant(lua, err))?
        .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, format!("no command `{name}`")))
}

fn key_seq(lua: &Lua, keys: &str) -> mlua::Result<KeySeq> {
    match SlotKey::parse(keys) {
        Ok(SlotKey::Keys(seq)) => Ok(seq),
        Ok(_) => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("`{keys}` is a keymap slot, not a key sequence"),
        )),
        Err(err) => Err(error::raise(lua, err.kind(), err)),
    }
}

fn frame_of(core: &AsyncCx, view: ViewId) -> Option<FrameId> {
    core.read(|r| locate(r.editor(), view).map(|at| at.frame))
        .ok()
        .flatten()
}

/// Leave any pending `\[prefix.universal]` for the next key.
async fn run_outside(
    task: &TaskCtx,
    command: CommandId,
    args: Option<Args>,
    view: Option<ViewId>,
    prefix: Option<Prefix>,
) -> Result<(), CmdError> {
    let place = task.core.read(|r| {
        let ed = r.editor();
        let view = view.or_else(|| super::view::focused(ed))?;
        let frame = locate(ed, view)
            .map(|at| at.frame)
            .or_else(|| ed.focused_frame())?;
        Some((frame, view))
    })?;
    let (frame, view) = place.ok_or_else(|| CmdError::user("No window to run the command in"))?;
    let call = ResolvedCall {
        command,
        keys: KeySeq::Keys(std::iter::empty().collect()),
        origin: InvokeOrigin::Lua,
        input: Default::default(),
        args,
        prefix: Some(prefix.unwrap_or_default()),
        shift_translated: false,
        frame,
        view,
        press: None,
    };
    run_outermost_with(&task.core, call, &task.cancel).await.map(drop)
}

fn with_keys(core: &AsyncCx, err: CmdError) -> CmdError {
    let held = err.clone();
    core.read(move |r| ned_core::keymap::describe::error_with_keys(r.editor(), err))
        .unwrap_or(held)
}

fn list(lua: &Lua, opts: Option<Table>) -> mlua::Result<Vec<String>> {
    let prefix = match &opts {
        Some(opts) => {
            refuse_unknown(lua, opts, &["prefix"], "ned.command.list")?;
            opts.get::<Option<String>>("prefix")?
        }
        None => None,
    };
    let mut names = super::core(lua)?
        .read(|r| {
            r.editor()
                .reg
                .commands
                .iter()
                .filter(|(_, d)| d.offered())
                .filter(|(_, d)| prefix.as_deref().is_none_or(|p| d.name.starts_with(p)))
                .map(|(_, d)| d.name.to_string())
                .collect::<Vec<_>>()
        })
        .map_err(|err| super::reentrant(lua, err))?;
    names.sort_unstable();
    Ok(names)
}

struct Description {
    name: String,
    doc: String,
    kind: &'static str,
    args: usize,
    place: CommandPlace,
    flags: Vec<&'static str>,
    delsel: Option<&'static str>,
    origin: Option<String>,
}

fn describe(lua: &Lua, name: String) -> mlua::Result<Option<Table>> {
    let core = super::core(lua)?;
    let host = core
        .read(|r| r.editor().reg.hooks.script_host.clone())
        .map_err(|err| super::reentrant(lua, err))?;
    let found = core
        .read(|r| {
            let ed = r.editor();
            let def = ed.reg.commands.get(ed.reg.commands.id(&name)?)?;
            if def.flags.contains(CmdFlags::PLACEHOLDER) {
                return None;
            }
            Some(Description {
                name: def.name.to_string(),
                doc: KeyNames::focused(r, &core).substitute(&def.doc).into_owned(),
                kind: match def.kind {
                    CommandKind::Once => "once",
                    CommandKind::PerSelection => "per_selection",
                },
                args: def.args.len(),
                place: def.place.clone(),
                flags: FLAGS
                    .iter()
                    .filter(|(_, f)| def.flags.contains(*f))
                    .map(|(n, _)| *n)
                    .collect(),
                delsel: def.delsel.map(|d| match d {
                    DelSel::Replace => "replace",
                    DelSel::Yank => "yank",
                    DelSel::Supersede => "supersede",
                }),
                origin: match &def.handler {
                    Handler::Script { run, .. } => host
                        .as_ref()
                        .and_then(|h| h.function(run))
                        .map(|f| f.origin().to_string()),
                    _ => None,
                },
            })
        })
        .map_err(|err| super::reentrant(lua, err))?;
    found.map(|d| description_table(lua, d)).transpose()
}

fn description_table(lua: &Lua, d: Description) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("name", d.name)?;
    t.set("doc", d.doc)?;
    t.set("kind", d.kind)?;
    t.set("args", d.args)?;
    match d.place {
        CommandPlace::Modes(names) => t.set("modes", names.to_vec())?,
        CommandPlace::States(names) => t.set("states", names.to_vec())?,
        CommandPlace::Internal => t.set("internal", true)?,
        CommandPlace::Anywhere => {}
    }
    t.set("flags", d.flags)?;
    t.set("delsel", d.delsel)?;
    t.set("origin", d.origin)?;
    Ok(t)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "command", |vm| {
        let lua = vm.lua();
        let command = vm.namespace("command")?;
        command.set("define", lua.create_function(define)?)?;
        command.set("run", lua.create_async_function(run)?)?;
        command.set("alias", lua.create_function(alias)?)?;
        command.set("list", lua.create_function(list)?)?;
        command.set("describe", lua.create_function(describe)?)?;
        // `cmd::install` replaces this empty table with the command handle namespace.
        vm.namespace("cmd").map(drop)
    })
}

pub(crate) const STUBS: &str = r#"
class ned.Cx -- A command's context.
field ned.Cx.buffer: ned.Buffer
field ned.Cx.view?: ned.View
field ned.Cx.prefix?: integer
field ned.Cx.region_active: boolean
class ned.CommandSpec
field ned.CommandSpec.doc: string -- First line ≤ 80 characters (required).
field ned.CommandSpec.delsel?: "replace"|"yank"|"supersede"
field ned.CommandSpec.args?: (string|table)[] -- Argument specs (`"prefix_num"`, `{text = "Compile: ", history = "compile"}`).
field ned.CommandSpec.modes?: string[] -- Major modes or enabled minor modes.
field ned.CommandSpec.states?: string[] -- Interaction states, such as search, picker or picker:commands.
field ned.CommandSpec.systems?: ned.OperatingSystem[] -- One or more values of `ned.os` where the command works.
field ned.CommandSpec.internal?: boolean -- Called only by other code.
field ned.CommandSpec.flags?: string[] -- `keep_selection`, `requires_writable`, `no_repeat`, `launcher` (opens prompts: run from a prompt, its prompts open as the prompt's children), …
field ned.CommandSpec.run?: async fun(cx: ned.Cx, ...): any -- Runs once, as a task.
field ned.CommandSpec.each?: fun(cx: ned.Cx, sel: table, ...) -- Runs per selection; must not yield.
fn ned.command.define(name: string, spec: ned.CommandSpec): ned.Handle -- Registers a command. With `systems = { "windows" }`, ned offers and runs it only on Windows. Its key bindings load everywhere.
afn ned.command.run(name: ned.CommandName, args?: table, opts?: {view?: ned.View, prefix?: integer}): any -- Runs a command, nested in the running one.
fn ned.command.alias(name: string, target: ned.CommandName, opts?: {prefix?: integer|"C-u", args?: any[], doc?: string}): ned.Handle -- Registers `name` as `target` run with its prefix argument scaled (`prefix = -1` negates it, `"C-u"` adds a universal argument) and the arguments `args`.
fn ned.command.list(filter?: table): string[] -- The command names.
fn ned.command.describe(name: ned.CommandName): table|nil -- A command's definition.
ns ned.cmd -- The command handles by namespace (for example, `ned.cmd.edit.kill_word`). An unknown name raises where it is written.
"#;
