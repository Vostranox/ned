// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A pivot opens a child picker. Aborting restores the parent. Success dismisses it
//! unless `prompt.keep_open` applies.
//! Only typed or explicitly supplied input triggers immediate reveal in typing mode.

use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{CommandId, PromptId};
use ned_core::command::dispatch::{ResolvedCall, dispatch_from_prompt};
use ned_core::command::{ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Invocation, StaticPlace};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::{AsyncCx, Cx};
use ned_display::InputOrigin;
use tokio::sync::oneshot;

use crate::input;
use crate::session::{self, no_session, with_session};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PivotInput {
    /// Adapt file paths to the new picker's row format.
    Keep,
    /// Empty text counts as explicit input.
    Text(Arc<str>),
    Carry(CarryMode),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CarryMode {
    Verbatim,
    /// Drop tool options, approximate PCRE terms in Rust syntax and append the filter.
    AsyncTerms,
}

pub fn carry(input: &str, is_async: bool, mode: CarryMode) -> String {
    match mode {
        CarryMode::Verbatim => input.to_owned(),
        CarryMode::AsyncTerms if !is_async => input.to_owned(),
        CarryMode::AsyncTerms => {
            let (terms, filter) = async_terms(input);
            [terms.as_str(), filter]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        }
    }
}

/// Keep the query and filter separate when the destination also supports refinement.
pub(crate) fn carry_refined(input: &str) -> String {
    match async_terms(input) {
        (terms, filter) if input::refined(input).1.is_some() => input::joined(&terms, filter),
        (terms, _) => terms,
    }
}

fn async_terms(input: &str) -> (String, &str) {
    let (query, filter) = input::refined(input);
    let query = input::Query::of(query);
    let terms = input::words(&query.pattern)
        .map(ned_search::regex::pcre::approximate)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (terms, filter.unwrap_or_default())
}

/// The receiver signals dispatch. The foreground command then holds the input lane
/// until its prompt opens or it finishes.
pub fn pivot(
    cx: &mut Cx<'_>,
    prompt: PromptId,
    command: CommandId,
    input: PivotInput,
) -> Result<oneshot::Receiver<()>, CmdError> {
    let id = session::of_prompt(cx.editor(), prompt).ok_or_else(no_session)?;
    // Read the prompt directly because the pivot key can precede the input change event.
    let typed = ned_core::prompt::buffer::input(cx.editor(), prompt).unwrap_or_default();
    let (text, origin) = with_session(cx, id, |cx, s| {
        let current = s.whole_input(&typed);
        let text = match &input {
            PivotInput::Keep => current,
            PivotInput::Text(text) => text.to_string(),
            PivotInput::Carry(mode) => carry(&current, s.is_async(), *mode),
        };
        s.pivot_takes(cx, &input, &typed);
        (text, s.origin())
    })
    .ok_or_else(no_session)?;
    let frame = cx
        .editor()
        .frames
        .iter()
        .find(|(_, f)| f.echo.prompts.contains(&prompt))
        .map(|(id, _)| id)
        .ok_or_else(no_session)?;
    let call = ResolvedCall {
        command,
        keys: ned_display::KeySeq::Keys(smallvec::SmallVec::new()),
        origin: ned_core::command::invocation::InvokeOrigin::Key,
        input: InputOrigin::Interactive,
        args: None,
        prefix: None,
        shift_translated: false,
        frame,
        view: origin,
        press: None,
    };
    // The target runs as an invocation of its own once the pivot's borrow ends.
    let (dispatched, receiver) = oneshot::channel();
    cx.spawn(
        ned_core::runtime::TaskScope::Detached,
        "complete.pivot",
        move |core| {
            Box::pin(async move {
                dispatch_from_prompt(&core, call, prompt, Arc::from(text));
                // The pivot may have ended meanwhile (a Lua call outside a task does not wait).
                let _ = dispatched.send(());
            })
        },
    );
    Ok(receiver)
}

pub fn pivot_dir(cx: &mut Cx<'_>, prompt: PromptId, dir: PathBuf) -> Result<(), CmdError> {
    let id = session::of_prompt(cx.editor(), prompt).ok_or_else(no_session)?;
    with_session(cx, id, |cx, s| s.rerun_in(cx, dir)).ok_or_else(no_session)?
}

fn pivot_command(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let dispatched = core.update(|cx| {
            let ed = cx.editor();
            let prompt = session::prompt_of(ed, &inv).ok_or_else(no_session)?;
            let (name, input) = pivot_args(&args)?;
            let command = ed
                .reg
                .commands
                .id(&name)
                .ok_or_else(|| CmdError::user(format!("No command named {name}")))?;
            pivot(cx, prompt, command, input)
        })??;
        // Hold the input lane until dispatch so the old prompt cannot take the next key.
        let _ = dispatched.await;
        Ok(())
    })
}

pub(crate) fn pivot_input(input: Option<String>, carry: Option<&str>) -> Result<PivotInput, CmdError> {
    match (input, carry) {
        (Some(text), _) => Ok(PivotInput::Text(Arc::from(text))),
        (None, Some("async_terms")) => Ok(PivotInput::Carry(CarryMode::AsyncTerms)),
        (None, Some("verbatim")) => Ok(PivotInput::Carry(CarryMode::Verbatim)),
        (None, Some(other)) => Err(CmdError::user(format!(
            "Unknown carry {other} (verbatim or async_terms)"
        ))),
        (None, None) => Ok(PivotInput::Keep),
    }
}

fn pivot_args(args: &Args) -> Result<(String, PivotInput), CmdError> {
    let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
    let (cmd, input, carry_mode) = match args.get(0) {
        Some(ArgValue::Value(Value::Map(fields))) => (
            text(fields.get("cmd")),
            text(fields.get("input")),
            text(fields.get("carry")),
        ),
        Some(ArgValue::Value(Value::Str(cmd)) | ArgValue::Text(cmd)) => {
            let rest = |i: usize| match args.get(i) {
                Some(ArgValue::Value(Value::Str(s)) | ArgValue::Text(s)) => Some(s.to_string()),
                _ => None,
            };
            (Some(cmd.to_string()), rest(1), rest(2))
        }
        _ => (None, None, None),
    };
    let cmd = cmd.ok_or_else(|| CmdError::user("prompt.pivot needs a command (cmd)"))?;
    Ok((cmd, pivot_input(input, carry_mode.as_deref())?))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        "prompt.pivot",
        "In a prompt (such as `\\[command.execute]`): open the picker of a command over the prompt, carrying the \
         input.\n\nArgs: {cmd, input?, carry?}: the command whose picker opens as the prompt's child, the \
         text to start with (an empty one counts), and how to carry the input otherwise (`verbatim`, or \
         `async_terms`: an fd or rg search's terms and filter). A file prompt's input reaches the picker as \
         its rows name files: a path, or the name typed. Input typed in the prompt, or given, counts as \
         typed in the picker. Answering it ends the prompt too; `\\<prompt>\\[prompt.abort]` returns to the prompt.",
        Handler::Async(pivot_command),
    ))?;
    Ok(())
}
