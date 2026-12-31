// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_core::buffer::{BufferSpec, kind};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{
    ArgSpec, ArgValue, Args, Choice, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation,
    SourceSpec,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::files::encoding;
use ned_core::files::revert::revert_or_refresh;
use ned_core::files::save::save_some;
use ned_core::files::sync::AUTO_REVERT;
use ned_core::option::{OptScope, SetRequest, Source, opt, store};
use ned_core::prompt::Asker;
use ned_core::prompt::annotation::Field;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;

const SCRATCH: &str = "scratch";

/// Fileless buffers such as directory listings refresh through their provider.
fn revert_buffer(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { revert_or_refresh(&core, inv.buffer, &inv.cancel).await })
}

/// Inherit the invoking directory so shell, compilation and file commands run there.
fn scratch(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let origin = inv.directory(ed);
    let scratch = match ed.buffers.find(kind::SCRATCH, SCRATCH) {
        Some(existing) => existing,
        None => ed.create_buffer(BufferSpec::scratch(SCRATCH)),
    };
    if let (Some(dir), Some(b)) = (origin, ed.buffers.get_mut(scratch)) {
        b.dir = dir;
    }
    // A buffer's options follow its directory's project.
    store::invalidate(ed);
    ed.show_buffer(inv.view, scratch);
    Ok(())
}

fn show_encoding(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let named = encoding::describe(ed, inv.buffer).ok_or_else(|| CmdError::user("No such buffer"))?;
    ed.message(format!("Encoding: {named}"));
    Ok(())
}

fn text_arg(args: &Args, missing: &str) -> Result<Arc<str>, CmdError> {
    match args.get(0) {
        Some(ArgValue::Text(name)) => Ok(Arc::clone(name)),
        _ => Err(CmdError::user(missing)),
    }
}

fn reopen_with_encoding(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let name = text_arg(&args, "No encoding")?;
        encoding::reopen_in(&core, inv.buffer, &name, &inv.cancel).await
    })
}

/// Choosing an encoding for a raw view reopens the file.
fn set_encoding(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let name = text_arg(&args, "No encoding")?;
        encoding::set_encoding(&core, inv.buffer, &name, &inv.cancel).await
    })
}

fn set_line_endings(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let name = text_arg(&args, "No encoding")?;
        if encoding::eol_named(&name).is_none() {
            return Err(CmdError::user(format!("Unknown line ending: {name}")));
        }
        encoding::set_encoding(&core, inv.buffer, &name, &inv.cancel).await
    })
}

const ENCODING_ACTIONS: [(&str, &str, &str); 3] = [
    (
        "Reopen with encoding…",
        "file.reopen_with_encoding",
        "read the file again in another encoding",
    ),
    (
        "Save with encoding…",
        "file.set_encoding",
        "write the buffer in another encoding from its next save",
    ),
    (
        "Change line ending (LF / CRLF / CR)…",
        "file.set_line_endings",
        "convert the buffer's line breaks; undo takes the text back",
    ),
];

fn encoding_actions(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let name = text_arg(&args, "No action")?;
        let (_, command, _) = ENCODING_ACTIONS
            .iter()
            .find(|(action, ..)| **action == *name)
            .ok_or_else(|| CmdError::user(format!("No such action: {name}")))?;
        let id = core
            .read(|r| r.editor().reg.commands.id(command))?
            .ok_or_else(|| CmdError::user(format!("{command} is not defined")))?;
        run_nested(&core, &inv, id, inv.origin, None).await
    })
}

fn annotated(choices: impl IntoIterator<Item = Choice>) -> SourceSpec {
    SourceSpec::Annotated(choices.into_iter().collect())
}

fn choice(name: impl Into<Arc<str>>, doc: impl Into<Arc<str>>) -> Choice {
    Choice::new(name, [Field::doc(doc)])
}

fn save_some_buffers(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let ask = !inv.prefix.is_given();
        if save_some(&core, Asker::of(&inv), ask).await?.is_none() {
            core.update(|cx| cx.editor().message("(No files need saving)"))?;
        }
        Ok(())
    })
}

/// With auto-revert off, even clean buffers show the conflict banner on disk changes.
fn toggle_auto_revert(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let option = ed
        .reg
        .options
        .id(AUTO_REVERT.name)
        .ok_or_else(|| CmdError::user("Auto-revert is not defined"))?;
    let on = !opt(ed, AUTO_REVERT, inv.buffer, inv.view);
    let request = SetRequest {
        option,
        scope: OptScope::Buffer(inv.buffer),
        value: Some(Value::Bool(on)),
        source: Source::Session,
    };
    store::set_now(cx, request).map_err(|err| CmdError::user(err.to_string()))?;
    cx.editor().message(if on {
        "Auto-Revert mode enabled in current buffer"
    } else {
        "Auto-Revert mode disabled in current buffer"
    });
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "buffer.revert",
            "Replace the buffer's text with its file's (one undoable change; a modified buffer asks first), \
             or refresh a listing such as a directory's.",
            Handler::Async(revert_buffer),
        )
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    reg.command(CommandDef::anywhere(
        "buffer.scratch",
        "Switch to scratch with its directory set to the current buffer's.",
        Handler::Sync(scratch),
    ))?;
    reg.command(
        CommandDef::anywhere(
            "file.save_some",
            "Offer each modified file buffer for saving (\\[prefix.universal]: save them all without asking).",
            Handler::Async(save_some_buffers),
        )
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    reg.command(CommandDef::anywhere(
        "file.auto_revert_toggle",
        "Toggle whether this buffer takes its file's changes on disk at once.",
        Handler::Sync(toggle_auto_revert),
    ))?;
    reg.command(CommandDef::anywhere(
        "file.show_encoding",
        "Show the encoding and the line endings the buffer's file is read and saved in.",
        Handler::Sync(show_encoding),
    ))?;
    reg.command(
        CommandDef::anywhere(
            "file.reopen_with_encoding",
            "Read the buffer's file again in another encoding (a modified buffer asks first).",
            Handler::Async(reopen_with_encoding),
        )
        .with_args([ArgSpec::Choose {
            prompt: Arc::from("Reopen with encoding: "),
            source: SourceSpec::Named(Arc::from(encoding::REOPEN_PICKER)),
        }]),
    )?;
    reg.command(
        CommandDef::anywhere(
            "file.set_encoding",
            "Save the buffer in another encoding, or with other line endings, converting its line breaks; \
             reopen a file shown raw in the encoding chosen.",
            Handler::Async(set_encoding),
        )
        .with_args([ArgSpec::Choose {
            prompt: Arc::from("Save with encoding: "),
            source: SourceSpec::Named(Arc::from(encoding::SAVE_PICKER)),
        }]),
    )?;
    reg.command(
        CommandDef::anywhere(
            "file.set_line_endings",
            "Save the buffer with other line endings (LF, CRLF or CR), converting its line breaks; its \
             encoding stays.",
            Handler::Async(set_line_endings),
        )
        .with_args([ArgSpec::Choose {
            prompt: Arc::from("Line endings: "),
            source: annotated(encoding::line_ending_choices()),
        }]),
    )?;
    let actions = ENCODING_ACTIONS.map(|(name, _, doc)| choice(name, doc));
    reg.command(
        CommandDef::anywhere(
            "file.encoding_actions",
            "Reopen the file in another encoding, save the buffer in another, or change its line endings: \
             what a click on a mode line's encoding offers.",
            Handler::Async(encoding_actions),
        )
        .with_args([ArgSpec::Choose {
            prompt: Arc::from("Encoding: "),
            source: annotated(actions),
        }]),
    )?;
    Ok(())
}
