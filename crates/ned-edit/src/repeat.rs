// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A nested command shares the outer transaction and takes its place as `last_command`.
//! Kill and undo commands rely on `last_command` to continue a sequence across repeats.

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{CommandId, KeymapId, PromptId, UnitId};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation, InvokeOrigin,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::RouteChange;
use ned_core::keymap::transient::push_repeat;
use ned_core::keymap::{Binding, Keep, Transient};
use ned_core::prompt::{self, RUN_COMMAND_LABEL};
use ned_core::registry::{OwnerClass, RegisterError, Registrar};

fn repeated(
    cx: &mut Cx<'_>,
    inv: &Invocation,
) -> Result<(Invocation, CommandId, Args, Option<PromptId>), CmdError> {
    let (at, (command, stored, mut args)) = prompt::launch::repeating(cx, inv)?;
    let prefix = if inv.prefix.is_given() { inv.prefix } else { stored };
    let specs = cx.editor().reg.commands.get(command).map(|def| def.args.as_ref());
    for (spec, value) in specs.unwrap_or(&[]).iter().zip(args.0.iter_mut()) {
        match spec {
            ArgSpec::PrefixRaw => *value = ArgValue::Prefix(prefix),
            ArgSpec::PrefixNum => *value = ArgValue::Number(prefix.numeric()),
            _ => {}
        }
    }
    let outer = Invocation {
        prefix,
        press: None,
        ..at
    };
    // The destination can differ from the launcher's prompt and can close during the repeat.
    let destination = prompt::buffer::of_view(cx.editor(), outer.view);
    Ok((outer, command, args, destination))
}

fn repeat(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (outer, command, args, destination) = core.update(|cx| repeated(cx, &inv))??;
        run_nested(&core, &outer, command, InvokeOrigin::Repeat, Some(args.clone())).await?;
        core.update(|cx| {
            if ned_core::command::dispatch::repeated(cx, &outer, command, args, destination) {
                repeat_on_final_key(cx, &inv, |keys| keys.repeat);
            }
        })?;
        Ok(())
    })
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FinalKeys {
    unit: UnitId,
    pub(crate) repeat: KeymapId,
    pub(crate) macro_call: KeymapId,
}

/// A command chosen by name has no final key. A change of prompt leaves the next key for typing.
pub(crate) fn repeat_on_final_key(cx: &mut Cx<'_>, inv: &Invocation, map_of: fn(&FinalKeys) -> KeymapId) {
    let ed = cx.editor();
    let focused = ed.focused_frame().and_then(|frame| ed.focused_view(frame));
    let typing_in = focused.and_then(|view| prompt::buffer::of_view(ed, view));
    if inv.origin == InvokeOrigin::MetaX || !prompt::launch::next_key_goes_to(ed, inv.prompt, typing_in) {
        return;
    }
    let (Some(&key), Some(keys)) = (inv.keys.keys().last(), ed.ext.get::<FinalKeys>().copied()) else {
        return;
    };
    let Some(name) = ed.reg.commands.get(inv.command).map(|def| Arc::clone(&def.name)) else {
        return;
    };
    let map = map_of(&keys);
    let Some(km) = ed.reg.keymaps.get_mut(map) else {
        return;
    };
    let old: Vec<_> = km.bindings().map(|(k, _)| *k).collect();
    for k in old {
        km.set(k, OwnerClass::Base, None);
    }
    km.set(key, OwnerClass::Base, Some((Binding::command(&name), keys.unit)));
    ed.routing_changed(RouteChange::Keymap);
    push_repeat(
        cx,
        inv.id,
        Transient {
            keymap: map,
            keep: Keep::OneShot,
            timeout: None,
            on_exit: None,
            echo: None,
        },
    );
}

fn execute(core: AsyncCx, mut inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let Some(ArgValue::Command(command)) = args.get(0).cloned() else {
            return Err(CmdError::user("No command"));
        };
        let (view, named) = core.update(|cx| {
            let ed = cx.editor();
            let view = prompt::buffer::started_from(ed, Some(inv.id), inv.view)
                .and_then(|id| ed.prompts.get(id).map(|p| p.view))
                .unwrap_or(inv.view);
            let args = prompt::buffer::named_args(ed, inv.id, command);
            inv = prompt::launch::placed(cx, &inv, command)?;
            if !ned_core::view::ops::is_shown(cx.editor(), inv.view) {
                return Err(CmdError::user("The command's window is not shown; run it again"));
            }
            Ok::<_, CmdError>((view, args))
        })??;
        ned_core::keymap::transient::finish_command_choice(&core, view, command)?;
        run_nested(&core, &inv, command, InvokeOrigin::MetaX, named).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "command.repeat",
            "Run the last command again with its arguments (a new prefix replaces its prefix).",
            Handler::Async(repeat),
        )
        .with_flags(CmdFlags::NO_REPEAT | CmdFlags::KEEP_GOAL),
    )?;
    let keys = FinalKeys {
        unit: reg.unit(),
        repeat: reg.keymap("repeat-command"),
        macro_call: reg.keymap("repeat-macro"),
    };
    reg.extension(keys);
    let prompt = ArgSpec::Command {
        query: ned_core::command::CommandQuery::Here,
        prompt: Arc::from(RUN_COMMAND_LABEL),
    };
    reg.command(
        CommandDef::anywhere(
            "command.execute",
            "Choose a command available here and run it. Use `\\<picker:commands>\\[command.toggle_show_all]` to show all commands.",
            Handler::Async(execute),
        )
        .with_args([prompt])
        .with_flags(CmdFlags::NO_HISTORY | CmdFlags::NO_REPEAT),
    )?;
    Ok(())
}
