// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Buffer properties are independent of the title so they survive renames.

use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::BufferId;
use ned_core::buffer::kind::Defaults;
use ned_core::buffer::lifecycle::owned_jobs;
use ned_core::buffer::name::file_path;
use ned_core::buffer::{Buffer, BufferFlags, Role, Visibility};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Initial, Invocation, SourceSpec,
};
use ned_core::cx::AsyncCx;
use ned_core::editor::Editor;
use ned_core::files::visit::{abbreviate, abbreviate_dir};
use ned_core::files::{SizeFlavor, encoding, human_readable};
use ned_core::help::buffer_notes;
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};

use crate::help::pages::{self, Again, Page, Writer};

const DEFAULT: &str = "default";

const PROPERTIES: [&str; 4] = ["role", "kind", "visibility", "keep"];

fn chosen(ed: &Editor, args: &Args, current: BufferId) -> Result<BufferId, CmdError> {
    match args.get(0) {
        Some(ArgValue::Buffer(b)) => Ok(*b),
        Some(ArgValue::Text(name)) if !name.is_empty() => ed
            .buffers
            .by_name(name)
            .ok_or_else(|| CmdError::user(format!("No buffer named {name}"))),
        _ => Ok(current),
    }
}

/// A prefix prompts only without an explicit target. Include hidden buffers.
async fn target(core: &AsyncCx, inv: &Invocation, args: &Args) -> Result<BufferId, CmdError> {
    if args.get(0).is_some() || !inv.prefix.is_given() {
        return core.read(|r| chosen(r.editor(), args, inv.buffer))?;
    }
    let names: Vec<Arc<str>> = core.read(|r| {
        let ed = r.editor();
        ed.buffers
            .iter()
            .filter(|(_, b)| !b.props.is_internal())
            .map(|(_, b)| Arc::clone(b.name()))
            .collect()
    })?;
    let spec = ArgSpec::Choose {
        prompt: Arc::from("Buffer: "),
        source: SourceSpec::Static(names.into()),
    };
    let ArgValue::Text(name) = ask(core, Asker::of(inv), &spec, None).await? else {
        return Err(CmdError::Quit);
    };
    core.read(|r| {
        r.editor()
            .buffers
            .by_name(&name)
            .ok_or_else(|| CmdError::user(format!("No buffer named {name}")))
    })?
}

fn yes_no(on: bool) -> &'static str {
    if on { "yes" } else { "no" }
}

fn flag_names(flags: BufferFlags) -> String {
    let names: Vec<&str> = [
        (BufferFlags::READ_ONLY, "read-only"),
        (BufferFlags::LOADING, "loading"),
        (BufferFlags::CONFLICT, "changed on disk"),
        (BufferFlags::TAINTED, "tainted"),
        (BufferFlags::NO_LINE_NUMBERS, "no line numbers"),
    ]
    .into_iter()
    .filter(|(flag, _)| flags.contains(*flag))
    .map(|(_, name)| name)
    .collect();
    if names.is_empty() {
        "none".to_owned()
    } else {
        names.join(", ")
    }
}

fn page(ed: &Editor, process: &[String], b: BufferId) -> Option<Page> {
    let buffer = ed.buffers.get(b)?;
    let props = &buffer.props;
    let (visibility, why) = Defaults::of(ed).explain(props);
    let mode = ed.reg.modes.get(buffer.major).map_or("plain", |m| &m.name);
    let text = buffer.text();
    let rows = [
        ("title", buffer.name().to_string()),
        ("role", props.role.name().to_owned()),
        ("kind", props.kind.to_string()),
        ("visibility", format!("{}, {why}", visibility.name())),
        ("keep", yes_no(props.keep).to_owned()),
        (
            "file",
            file_path(buffer).map_or_else(|| "none".to_owned(), abbreviate),
        ),
        ("directory", abbreviate_dir(&buffer.dir)),
    ];
    let details = [
        ("major mode", mode.to_owned()),
        (
            "encoding",
            match buffer.file {
                Some(_) => encoding::describe(ed, b).unwrap_or_default(),
                None => "none".to_owned(),
            },
        ),
        ("flags", flag_names(buffer.flags)),
        ("modified", yes_no(buffer.modified()).to_owned()),
        (
            "size",
            format!(
                "{} ({} lines)",
                human_readable(
                    u64::try_from(text.len()).unwrap_or(u64::MAX),
                    SizeFlavor::Plain,
                    ""
                ),
                text.line_count()
            ),
        ),
        (
            "process",
            if process.is_empty() {
                "none".to_owned()
            } else {
                process.join(", ")
            },
        ),
    ];
    let mut body = String::new();
    let loaded = !ned_core::session::restore::is_placeholder(buffer);
    for (name, value) in rows.into_iter().chain(details.into_iter().filter(|_| loaded)) {
        let _ = writeln!(body, "  {name:<12}{value}");
    }
    if let Some(state) = ned_core::buffer::state::buffer_state(ed, b) {
        let _ = writeln!(body, "  {:<12}{}", "state", state.label);
    }
    let mut w = Writer::default();
    w.line(&format!("Buffer {}", buffer.name())).blank().text(&body);
    for note in buffer_notes(ed, b) {
        w.blank().text(&note);
    }
    Some(w.page(&format!("buffer {}", buffer.name())))
}

fn describe(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let b = target(&core, &inv, &args).await?;
        let again: Again = Rc::new(move |core| {
            core.read(|r| {
                let b = ned_core::session::restore::live(r.editor(), b)?;
                let process = owned_jobs(r.services(), r.editor().buffers.get(b)?);
                page(r.editor(), &process, b)
            })
            .ok()
            .flatten()
        });
        let page = again(&core).ok_or_else(|| CmdError::user("The buffer was killed"))?;
        core.update(|cx| pages::describe_buffer(cx, inv.view, page, again, b))?
    })
}

async fn choose(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: String,
    choices: &[&str],
) -> Result<Arc<str>, CmdError> {
    let spec = ArgSpec::Choose {
        prompt: Arc::from(prompt),
        source: SourceSpec::Static(choices.iter().map(|c| Arc::from(*c)).collect()),
    };
    match ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(answer) if !answer.is_empty() => Ok(answer),
        _ => Err(CmdError::Quit),
    }
}

fn live_buffer(ed: &Editor, b: BufferId) -> Result<&Buffer, CmdError> {
    ed.buffers
        .get(b)
        .ok_or_else(|| CmdError::user("The buffer was killed"))
}

/// `None` restores visibility by kind and role.
async fn read_visibility(
    core: &AsyncCx,
    inv: &Invocation,
    name: &str,
) -> Result<Option<Visibility>, CmdError> {
    let choices: Vec<&str> = Visibility::ALL
        .iter()
        .map(|v| v.name())
        .chain([DEFAULT])
        .collect();
    let answer = choose(core, inv, format!("Visibility of {name}: "), &choices).await?;
    if &*answer == DEFAULT {
        return Ok(None);
    }
    Visibility::named(&answer)
        .map(Some)
        .ok_or_else(|| CmdError::user(format!("No visibility {answer}")))
}

fn set_visibility_of(core: &AsyncCx, b: BufferId, own: Option<Visibility>) -> CmdResult {
    core.update(|cx| {
        let ed = cx.editor();
        let buffer = ed
            .buffers
            .get_mut(b)
            .ok_or_else(|| CmdError::user("The buffer was killed"))?;
        buffer.props.visibility = own;
        let (name, props) = (Arc::clone(buffer.name()), buffer.props.clone());
        let (visibility, why) = Defaults::of(ed).explain(&props);
        ed.message_literal(format!("{name} is {}, {why}", visibility.name()));
        Ok(())
    })?
}

fn set_visibility(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let b = target(&core, &inv, &args).await?;
        let name = core.read(|r| live_buffer(r.editor(), b).map(|buffer| Arc::clone(buffer.name())))??;
        let own = read_visibility(&core, &inv, &name).await?;
        set_visibility_of(&core, b, own)
    })
}

fn set_property(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let b = target(&core, &inv, &args).await?;
        let (name, kind) = core.read(|r| {
            let buffer = live_buffer(r.editor(), b)?;
            let kind = Arc::clone(&buffer.props.kind);
            Ok::<_, CmdError>((Arc::clone(buffer.name()), kind))
        })??;
        let property = choose(&core, &inv, format!("Property of {name}: "), &PROPERTIES).await?;
        let set: Box<dyn FnOnce(&mut ned_core::buffer::BufferProps)> = match &*property {
            "visibility" => {
                let own = read_visibility(&core, &inv, &name).await?;
                return set_visibility_of(&core, b, own);
            }
            "role" => {
                // The internal role would remove the buffer from buffer lists.
                let roles: Vec<&str> = Role::ALL
                    .iter()
                    .filter(|r| **r != Role::Internal)
                    .map(|r| r.name())
                    .collect();
                let answer = choose(&core, &inv, format!("Role of {name}: "), &roles).await?;
                let role = Role::named(&answer).ok_or_else(|| CmdError::user(format!("No role {answer}")))?;
                Box::new(move |props| props.role = role)
            }
            "kind" => {
                let spec = ArgSpec::Text {
                    prompt: Arc::from(format!("Kind of {name}: ")),
                    history: None,
                    initial: Initial::Text(kind),
                };
                let ArgValue::Text(answer) = ask(&core, Asker::of(&inv), &spec, None).await? else {
                    return Err(CmdError::Quit);
                };
                if answer.trim().is_empty() {
                    return Err(CmdError::user("A kind needs a name"));
                }
                Box::new(move |props| props.kind = Arc::from(answer.trim()))
            }
            "keep" => {
                let answer = choose(
                    &core,
                    &inv,
                    format!("Keep {name} from the kill commands: "),
                    &["yes", "no"],
                )
                .await?;
                let keep = &*answer == "yes";
                Box::new(move |props| props.keep = keep)
            }
            other => return Err(CmdError::user(format!("No buffer property {other}"))),
        };
        core.update(|cx| {
            let ed = cx.editor();
            let buffer = ed
                .buffers
                .get_mut(b)
                .ok_or_else(|| CmdError::user("The buffer was killed"))?;
            buffer.update_props(set);
            let props = &buffer.props;
            let now = format!(
                "{name}: role {}, kind {}, keep {}",
                props.role.name(),
                props.kind,
                yes_no(props.keep)
            );
            ed.message_literal(now);
            Ok(())
        })?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [(&str, &str, Handler); 3] = [
        (
            "buffer.describe",
            "Describe the buffer: its title, role, kind, visibility, mode, file, flags, size and process.",
            Handler::Async(describe),
        ),
        (
            "buffer.set_visibility",
            "Make the buffer listed or hidden, or give it its kind's visibility back.",
            Handler::Async(set_visibility),
        ),
        (
            "buffer.set_property",
            "Set one of the buffer's properties: its role, kind, visibility or keep.",
            Handler::Async(set_property),
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    Ok(())
}
