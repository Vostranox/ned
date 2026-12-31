// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `command.run` uses background invocations so the user can type while a command waits.
//! Each invocation gets its own undo node.

use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use ned_api_proto::methods::{
    CommandContext, CommandDescribe, CommandInfo, CommandList, CommandListResult, CommandName, CommandRun,
    CommandRunParams, Empty,
};
use ned_base::{CallerId, CommandId, ErrorKind, FrameId, ViewId, WireId};
use ned_core::command::dispatch::{ResolvedCall, run_outermost_with};
use ned_core::command::{ArgSpec, ArgValue, Args, InvokeOrigin, Prefix};
use ned_core::edit::open_tx::Origin;
use ned_core::keymap::describe::KeyNames;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CmdFlags, CommandDef, Editor};
use ned_rpc::RpcError;
use serde_json::Value as Json;

use super::{Exec, MethodCx, checked, failure, focused_window, gone, invocation, refused, typed};
use crate::server::policy::Policy;
use crate::server::question::Subject;

fn arg_kind(spec: &ArgSpec) -> &'static str {
    match spec {
        ArgSpec::PrefixRaw | ArgSpec::PrefixNum => "prefix",
        ArgSpec::Region | ArgSpec::ActiveRegion => "region",
        ArgSpec::Char | ArgSpec::Delimiter => "char",
        ArgSpec::KeySeq => "keys",
        ArgSpec::Clipboard => "clipboard",
        ArgSpec::Text { .. } => "text",
        ArgSpec::File { .. } | ArgSpec::VisitFile { .. } => "file",
        ArgSpec::Buffer { .. } => "buffer",
        ArgSpec::Command { .. } => "command",
        ArgSpec::Choose { .. } => "choice",
        ArgSpec::YesNo { .. } => "yes_no",
        ArgSpec::Custom(_) => "custom",
    }
}

fn info(keys: &mut KeyNames<'_>, def: &CommandDef) -> CommandInfo {
    CommandInfo {
        name: def.name.to_string(),
        doc: keys.substitute(def.doc.lines().next().unwrap_or("")).into_owned(),
        agent_safe: def.flags.contains(CmdFlags::AGENT_SAFE),
        args: def.args.iter().map(|spec| arg_kind(spec).to_owned()).collect(),
    }
}

fn find<'e>(ed: &'e Editor, name: &str) -> Result<(CommandId, &'e CommandDef), RpcError> {
    let id = ed
        .reg
        .commands
        .id(name)
        .ok_or_else(|| refused(ErrorKind::NotFound, format!("no command {name}")))?;
    let def = ed
        .reg
        .commands
        .get(id)
        .ok_or_else(|| refused(ErrorKind::NotFound, format!("no command {name}")))?;
    if def.flags.contains(CmdFlags::PLACEHOLDER) {
        return Err(refused(
            ErrorKind::Unsupported,
            format!("{name} is not available yet"),
        ));
    }
    Ok((id, def))
}

fn list(cx: MethodCx, _params: Empty) -> BoxFuture<'static, Result<CommandListResult, RpcError>> {
    Box::pin(async move {
        cx.core
            .call("ned-api command.list", |cx| {
                let ed = cx.editor();
                let mut keys = KeyNames::here(ed);
                let mut commands: Vec<CommandInfo> = ed
                    .reg
                    .commands
                    .iter()
                    .filter(|(_, def)| def.offered())
                    .map(|(_, def)| info(&mut keys, def))
                    .collect();
                commands.sort_by(|a, b| a.name.cmp(&b.name));
                CommandListResult { commands }
            })
            .await
            .map_err(gone)
    })
}

fn describe(cx: MethodCx, params: CommandName) -> BoxFuture<'static, Result<CommandInfo, RpcError>> {
    Box::pin(async move {
        cx.core
            .call("ned-api command.describe", move |cx| {
                let ed = cx.editor();
                find(ed, &params.name).map(|(_, def)| info(&mut KeyNames::here(ed), def))
            })
            .await
            .map_err(gone)?
    })
}

fn arguments(ed: &Editor, specs: &[ArgSpec], values: &[Json]) -> Result<Args, RpcError> {
    if values.len() != specs.len() {
        return Err(RpcError::invalid_params(format!(
            "the command takes {} arguments, {} were given",
            specs.len(),
            values.len()
        )));
    }
    let mut args = Args::default();
    for (spec, value) in specs.iter().zip(values) {
        args.0.push(argument(ed, spec, value)?);
    }
    Ok(args)
}

fn argument(ed: &Editor, spec: &ArgSpec, value: &Json) -> Result<ArgValue, RpcError> {
    let wrong = || RpcError::invalid_params(format!("{value} is no {} argument", arg_kind(spec)));
    let text = || value.as_str().ok_or_else(wrong);
    Ok(match spec {
        ArgSpec::Text { .. } | ArgSpec::Choose { .. } => ArgValue::Text(Arc::from(text()?)),
        ArgSpec::File { .. } | ArgSpec::VisitFile { .. } => ArgValue::Path(PathBuf::from(text()?)),
        ArgSpec::Buffer { .. } => {
            let name = text()?;
            match ed.buffers.by_name(name) {
                Some(buffer) => ArgValue::Buffer(buffer),
                None => ArgValue::Text(Arc::from(name)),
            }
        }
        ArgSpec::Command { .. } => ArgValue::Command(find(ed, text()?)?.0),
        ArgSpec::YesNo { .. } => ArgValue::Bool(value.as_bool().ok_or_else(wrong)?),
        ArgSpec::PrefixNum => ArgValue::Number(value.as_i64().ok_or_else(wrong)?),
        ArgSpec::PrefixRaw => ArgValue::Prefix(Prefix::Number(value.as_i64().ok_or_else(wrong)?)),
        ArgSpec::Char | ArgSpec::Delimiter => ArgValue::Char(text()?.chars().next().ok_or_else(wrong)?),
        ArgSpec::Region
        | ArgSpec::ActiveRegion
        | ArgSpec::KeySeq
        | ArgSpec::Clipboard
        | ArgSpec::Custom(_) => {
            return Err(RpcError::invalid_params(format!(
                "a {} argument cannot be given; run the command without arguments",
                arg_kind(spec)
            )));
        }
    })
}

fn window_of(ed: &Editor, context: Option<CommandContext>) -> Result<(FrameId, ViewId), RpcError> {
    let missing = |what: String| refused(ErrorKind::NotFound, what);
    let context = context.unwrap_or_default();
    let buffer = context
        .buffer
        .map(|wire| super::buffer::resolve(ed, Some(wire), None))
        .transpose()?;
    let view = match (context.view, buffer) {
        (Some(wire), _) => {
            let view = ViewId::from_wire(wire)
                .filter(|v| ed.views.get(*v).is_some())
                .ok_or_else(|| missing(format!("no window {wire}")))?;
            if buffer.is_some_and(|b| ed.views.get(view).is_some_and(|v| v.buffer != b)) {
                return Err(RpcError::invalid_params("the window does not show the buffer"));
            }
            view
        }
        (None, Some(b)) => ed
            .view_showing(b)
            .ok_or_else(|| missing("no window shows the buffer".to_owned()))?,
        (None, None) => {
            return focused_window(ed)
                .ok_or_else(|| refused(ErrorKind::Unsupported, "no window to run the command in"));
        }
    };
    if let Some((id, _)) = ed
        .frames
        .iter()
        .find(|(_, f)| f.tab().is_some_and(|tab| tab.root.contains(view)))
    {
        return Ok((id, view));
    }
    // view_showing prefers the focused view, but its fallback may be on an inactive tab.
    if context.view.is_none()
        && let Some(buffer) = buffer
    {
        for (frame, f) in &ed.frames {
            if let Some(tab) = f.tab()
                && let Some(visible) = tab
                    .root
                    .views()
                    .into_iter()
                    .find(|v| ed.views.get(*v).is_some_and(|v| v.buffer == buffer))
            {
                return Ok((frame, visible));
            }
        }
    }
    Err(missing("the window is not shown".to_owned()))
}

fn call_of(ed: &Editor, caller: CallerId, params: &CommandRunParams) -> Result<ResolvedCall, RpcError> {
    let (command, def) = find(ed, &params.name)?;
    let args = params
        .args
        .as_deref()
        .map(|values| arguments(ed, &def.args, values))
        .transpose()?;
    let window = window_of(ed, params.context)?;
    let prefix = params.prefix.map_or(Prefix::None, Prefix::Number);
    Ok(invocation(
        command,
        InvokeOrigin::Api(caller),
        args,
        prefix,
        window,
    ))
}

/// Cancellation must hold the caller's FIFO turn until the invocation ends.
fn run(cx: MethodCx, params: CommandRunParams) -> BoxFuture<'static, Result<Empty, RpcError>> {
    Box::pin(async move {
        let caller = cx.caller.id;
        let cancel = cx.cancel.clone();
        cx.core
            .spawn_call(Origin::Api(caller), move |core| {
                Box::pin(async move {
                    let call = core
                        .read(|r| call_of(r.editor(), caller, &params))
                        .map_err(|err| failure(&err))??;
                    if let Err(err) = run_outermost_with(&core, call, &cancel).await {
                        let held = err.clone();
                        let err = core
                            .read(move |r| ned_core::keymap::describe::error_with_keys(r.editor(), err))
                            .unwrap_or(held);
                        return Err(failure(&err));
                    }
                    Ok(Empty {})
                })
            })
            .await
            .map_err(gone)?
    })
}

fn check(cx: MethodCx, params: &mut CommandRunParams) -> BoxFuture<'_, Result<Option<Subject>, RpcError>> {
    let name = params.name.clone();
    Box::pin(async move {
        cx.core
            .call("ned-api command.run", move |cx| {
                let (_, def) = find(cx.editor(), &name)?;
                if let Some(why) = &def.unavailable {
                    return Err(refused(ErrorKind::Unsupported, why.to_string()));
                }
                let safe = def.flags.contains(CmdFlags::AGENT_SAFE);
                Ok((!safe).then(|| Subject::new(&format!("command.run {name}"))))
            })
            .await
            .map_err(gone)?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(typed::<CommandList>(Exec::Call, false, Policy::Allow, list));
    reg.api_method(typed::<CommandDescribe>(
        Exec::Call,
        false,
        Policy::Allow,
        describe,
    ));
    reg.api_method(checked::<CommandRun>(Exec::Background, true, run, check));
    Ok(())
}
