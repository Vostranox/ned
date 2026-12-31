// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::BufferId;

use super::SpaceId;
use crate::command::args::{ArgSpec, ArgValue, Args, Initial, SourceSpec};
use crate::command::def::{CmdError, CmdFlags, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::AsyncCx;
use crate::editor::Editor;
use crate::prompt::{Asker, ask, ask_with_default};
use crate::registry::{RegisterError, Registrar};

pub const PICKER: &str = "space-names";

fn current(ed: &Editor, inv: &Invocation) -> (SpaceId, Arc<str>) {
    let id = super::space_of(ed, inv.frame);
    (id, super::name(ed, id).unwrap_or_else(|| Arc::from(super::MAIN)))
}

async fn read_space(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    default: &str,
) -> Result<Arc<str>, CmdError> {
    let spec = ArgSpec::Choose {
        prompt: Arc::from(prompt),
        source: SourceSpec::Named(Arc::from(PICKER)),
    };
    let answer = if default.is_empty() {
        ask(core, Asker::of(inv), &spec, None).await?
    } else {
        ask_with_default(core, Asker::of(inv), &spec, default).await?
    };
    match answer {
        ArgValue::Text(name) if name.is_empty() => Ok(Arc::from(default)),
        ArgValue::Text(name) => Ok(name),
        _ => Err(CmdError::Quit),
    }
}

async fn read_text(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    initial: Initial,
) -> Result<Arc<str>, CmdError> {
    let spec = ArgSpec::Text {
        prompt: Arc::from(prompt),
        history: None,
        initial,
    };
    match ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(text) => Ok(text),
        _ => Err(CmdError::Quit),
    }
}

async fn read_buffer(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    among: Vec<BufferId>,
) -> Result<BufferId, CmdError> {
    let (names, default) = core.read(|r| {
        let ed = r.editor();
        let names: Vec<(BufferId, Arc<str>)> = among
            .iter()
            .filter_map(|b| {
                let buffer = ed.buffers.get(*b).filter(|b| !b.props.is_internal())?;
                Some((*b, Arc::clone(buffer.name())))
            })
            .collect();
        let default = names
            .iter()
            .find(|(b, _)| *b == inv.buffer)
            .map(|(_, name)| Arc::clone(name));
        (names, default)
    })?;
    if names.is_empty() {
        return Err(CmdError::user("No buffer to choose"));
    }
    let spec = ArgSpec::Choose {
        prompt: Arc::from(prompt),
        source: SourceSpec::Static(names.iter().map(|(_, name)| Arc::clone(name)).collect()),
    };
    let answer = match &default {
        Some(default) => ask_with_default(core, Asker::of(inv), &spec, default).await?,
        None => ask(core, Asker::of(inv), &spec, None).await?,
    };
    let chosen = match answer {
        ArgValue::Text(name) if name.is_empty() => default.ok_or(CmdError::Quit)?,
        ArgValue::Text(name) => name,
        _ => return Err(CmdError::Quit),
    };
    names
        .into_iter()
        .find(|(_, name)| *name == chosen)
        .map(|(b, _)| b)
        .ok_or_else(|| CmdError::user(format!("No buffer named {chosen}")))
}

fn switch(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let name = read_space(&core, &inv, "Switch to space: ", "").await?;
        core.update(|cx| {
            let ed = cx.editor();
            let to = super::named_or_create(ed, &name)?;
            Ok(super::switch(ed, inv.frame, to)?)
        })?
    })
}

fn new(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let name = read_text(&core, &inv, "New space: ", Initial::Empty).await?;
        core.update(|cx| {
            let ed = cx.editor();
            let id = super::create(ed, &name)?;
            Ok(super::switch(ed, inv.frame, id)?)
        })?
    })
}

fn rename(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (id, name) = core.read(|r| current(r.editor(), &inv))?;
        let new = crate::prompt::ask_name(&core, Asker::of(&inv), &name, move |ed, new| {
            super::rename_to(ed, id, new).map(drop).map_err(Into::into)
        })
        .await?;
        core.update(|cx| super::rename(cx.editor(), id, &new).map_err(Into::into))?
    })
}

/// Ask about the space before asking about its individual buffers. Keep its layout until both finish.
pub async fn read_kill(core: &AsyncCx, inv: &Invocation) -> Result<(SpaceId, Vec<BufferId>), CmdError> {
    let (_, own) = core.read(|r| current(r.editor(), inv))?;
    let name = read_space(core, inv, "Kill space: ", &own).await?;
    let (id, only) = core.read(|r| {
        let ed = r.editor();
        let id = super::named(ed, &name).ok_or_else(|| CmdError::user(format!("No space named {name}")))?;
        if super::count(ed) < 2 {
            return Err(super::SpaceError::Sole.into());
        }
        Ok::<_, CmdError>((id, killable(ed, id)))
    })??;
    let doomed = if only.is_empty() {
        Vec::new()
    } else {
        let spec = ArgSpec::YesNo {
            prompt: Arc::from(format!(
                "Kill the {} buffer{} only space {name} held? ",
                only.len(),
                if only.len() == 1 { "" } else { "s" }
            )),
        };
        match ask(core, Asker::of(inv), &spec, None).await? {
            ArgValue::Bool(true) => core.read(|r| {
                let still = still_killable(r.editor(), id);
                only.into_iter().filter(|b| still.contains(b)).collect()
            })?,
            _ => Vec::new(),
        }
    };
    Ok((id, doomed))
}

fn killable(ed: &Editor, id: SpaceId) -> Vec<BufferId> {
    if !super::own_buffers(ed) {
        return Vec::new();
    }
    super::only_in(ed, id)
        .into_iter()
        .filter(|b| ed.buffers.get(*b).is_some_and(|b| !b.props.is_internal()))
        .collect()
}

pub fn still_killable(ed: &Editor, id: SpaceId) -> rustc_hash::FxHashSet<BufferId> {
    killable(ed, id).into_iter().collect()
}

fn add_buffer(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (id, name, others) = core.read(|r| {
            let ed = r.editor();
            let (id, name) = current(ed, &inv);
            let others: Vec<BufferId> = ed
                .buffers
                .iter()
                .map(|(b, _)| b)
                .filter(|b| !super::holds(ed, id, *b))
                .collect();
            (id, name, others)
        })?;
        let b = read_buffer(&core, &inv, &format!("Add buffer to space {name}: "), others).await?;
        core.update(|cx| super::add_buffer(cx.editor(), id, b).map(drop))??;
        Ok(())
    })
}

fn remove_buffer(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (id, name, held) = core.read(|r| {
            let ed = r.editor();
            let (id, name) = current(ed, &inv);
            (id, name, super::buffers(ed, id))
        })?;
        let b = read_buffer(&core, &inv, &format!("Remove buffer from space {name}: "), held).await?;
        core.update(|cx| super::remove_buffer(cx.editor(), id, b))??;
        Ok(())
    })
}

fn move_buffer(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (from, name, held) = core.read(|r| {
            let ed = r.editor();
            let (id, name) = current(ed, &inv);
            (id, name, super::buffers(ed, id))
        })?;
        let b = read_buffer(&core, &inv, &format!("Move buffer from space {name}: "), held).await?;
        let to = read_space(&core, &inv, "Move it to space: ", "").await?;
        core.update(|cx| {
            let ed = cx.editor();
            let to = super::named_or_create(ed, &to)?;
            Ok(super::move_buffer(ed, from, to, b)?)
        })?
    })
}

type Command = fn(AsyncCx, Invocation, Args) -> LocalBoxFuture<'static, CmdResult>;

const COMMANDS: [(&str, &str, Command); 6] = [
    (
        "space.switch",
        "Show another space in this frame: its own tabs, windows and jump history.\n\n\
         On empty input, \\<picker>\\[prompt.submit_input] shows the most recently used other space. A new name makes a new space. The frame's \
         tabs stay with the space it leaves. Every space lists every buffer unless `space.buffers` is `own`.",
        switch,
    ),
    (
        "space.new",
        "Make a new space and show it in this frame, one window on `scratch`.",
        new,
    ),
    ("space.rename", "Rename this frame's space.", rename),
    (
        "space.add_buffer",
        "Add a buffer to this frame's space.\n\n\
         With `space.buffers` set to `own`, the space lists it from then on; a buffer may belong to \
         several spaces.",
        add_buffer,
    ),
    (
        "space.remove_buffer",
        "Take a buffer out of this frame's space without killing it.\n\n\
         The space's windows that show it show another buffer.",
        remove_buffer,
    ),
    (
        "space.move_buffer",
        "Move a buffer from this frame's space to another space; a new name makes that space.",
        move_buffer,
    ),
];

pub(super) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for (name, doc, run) in COMMANDS {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)).with_flags(CmdFlags::NO_REPEAT))?;
    }
    Ok(())
}
