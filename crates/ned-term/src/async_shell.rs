// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Run a shell command in a popup terminal that starts in copy mode.

use std::cell::Cell;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, KeymapId, ModeId, StateId};
use ned_core::command::StaticPlace;
use ned_core::command::args::{ArgValue, Args};
use ned_core::command::invocation::Invocation;
use ned_core::keymap::map;
use ned_core::modal;
use ned_core::mode::{Detect, ModeDef, ModeKind};
use ned_core::project::root::find_root;
use ned_core::prompt::{SHELL_MAP, dir_pivot};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::shell::{ASYNC_SHELL_PROMPT_MAP, input};
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler};
use ned_display::TermState;
use ned_vt::TerminalBackend;
use smallvec::SmallVec;

use crate::api::{read_range, text_field};
use crate::manager::{self, Placement, TermKind, TermSpec};
use crate::record::TerminalShared;
use crate::state::{COPY, TERM_MODE};

pub const SHELL_OUTPUT_MODE: &str = "shell-output";

const NAME: &str = "async";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Root {
    Project,
    Here,
}

fn async_shell(core: AsyncCx, inv: Invocation, root: Root) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let here = core
            .read(|r| inv.directory(r.editor()))?
            .ok_or(CmdError::Cancelled)?;
        let dir = match root {
            Root::Project => find_root(&core, &here)
                .await?
                .map_or_else(|| here.clone(), |root| root.dir),
            Root::Here => here.clone(),
        };
        let (command, dir) = ned_core::shell::read_async(&core, &inv, here.into(), dir).await?;
        launch(&core, &inv, OsStr::new(&*command), &dir).await
    })
}

async fn launch(core: &AsyncCx, inv: &Invocation, command: &OsStr, dir: &Path) -> CmdResult {
    use ned_platform::remote::wsl::{self, Feature};
    let command = ned_platform::path::edit_name(command, |s| Some(foreground(s).to_owned()))
        .ok_or(CmdError::Cancelled)?;
    let line = &command.to_string_lossy();
    if wsl::line_needs_default(Feature::Shell, dir, line) {
        crate::remote::discover(core, &inv.cancel, wsl::session_default()).await?;
    }
    if let Some(hint) = wsl::line_hint(Feature::Shell, dir, line) {
        core.update(|cx| cx.editor().message(hint))?;
    }
    inv.cancel.check()?;
    core.update(|cx| start(cx, inv.buffer, &command, dir).map(drop))?
}

/// `origin` supplies the buffer-local shell settings.
pub fn start(cx: &mut Cx<'_>, origin: BufferId, command: &OsStr, dir: &Path) -> Result<BufferId, CmdError> {
    if let Some(ended) = ended_async_shell(cx.editor()) {
        cx.editor().kill_buffer(ended);
    }
    let env = Arc::clone(&cx.services().env);
    let (program, args) = ned_core::shell::native_command_line(cx.editor(), &env, origin, command);
    let b = manager::spawn(
        cx,
        TermSpec {
            name: Arc::from(NAME),
            kind: TermKind::AsyncShell,
            argv: std::iter::once(program).chain(args).collect(),
            cwd: PathBuf::from(dir),
            env: Vec::new(),
            placement: Placement::Popup,
            state: TermState::Copy,
            follow: true,
        },
    )?;
    Ok(b)
}

fn ended_async_shell(ed: &Editor) -> Option<BufferId> {
    manager::buffers(ed).iter().copied().find(|&b| {
        manager::entry(ed, b).is_some_and(|e| e.spec.kind == TermKind::AsyncShell && e.exit.is_some())
    })
}

/// Read the program's question at its live cursor, even while browsing earlier output.
/// Limit the scan of a wrapped prompt to keep the grid lock short.
fn asks_password(shared: &TerminalShared) -> bool {
    const QUESTION_ROWS: u32 = 16;

    let question = shared.with_backend(|vt| {
        let last = vt.cursor().row;
        let mut first = last;
        while first > last.saturating_sub(QUESTION_ROWS - 1)
            && vt.row_facts(first).is_ok_and(|row| row.wrap_continuation)
        {
            first -= 1;
        }
        read_range(
            first..last.saturating_add(1),
            &CancelToken::never(),
            |rows, out| vt.read_plain_rows(rows, true, out),
        )
    });
    // If the question could not be read, keep the answer private.
    question.map_or(true, |text| input::asks_password(&text))
}

fn send_input(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let shared = core.read(|r| {
            let ed = r.editor();
            if !manager::entry(ed, inv.buffer).is_some_and(|entry| entry.spec.kind == TermKind::AsyncShell) {
                return Err(CmdError::user(
                    "Select the output of a running async shell command",
                ));
            }
            manager::live(ed, inv.buffer)
        })??;
        let job = shared.job_handle().ok_or(CmdError::Cancelled)?;
        let reader = job.clone();
        let checked = Cell::new(None);
        let watching = Arc::clone(&shared);
        let hidden = move || {
            let seq = Some(watching.content_seq());
            reader.hidden_input() || (checked.replace(seq) != seq && asks_password(&watching))
        };
        let (line, masked) =
            input::read_line(&core, &inv, "shell-input", hidden(), move |_| hidden()).await?;

        // The command may have exited or restarted in the same popup while the user was answering.
        let current = core.read(|r| manager::live(r.editor(), inv.buffer))??;
        if !Arc::ptr_eq(&shared, &current) {
            return Err(CmdError::Cancelled);
        }
        input::write_line(&core, job, &line, masked)
    })
}

fn shell_output_mode(owner: ned_base::UnitId, term: ModeId, copy: StateId) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(SHELL_OUTPUT_MODE),
        kind: ModeKind::Major,
        parent: Some(term),
        extra_parents: SmallVec::new(),
        lighter: None,
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: Some(copy),
        setup: None,
        teardown: None,
        globalize: None,
        owner,
        doc: Arc::from(
            "Follow an async shell command in terminal copy state. Use \\<shell-output>\\[shell.send_input] \
             to answer a question or \\<terminal-copy>\\[terminal.char_mode] to type directly.",
        ),
    }
}

/// A trailing `&` lets the shell exit before the terminal sees the command's output or status.
fn foreground(command: &str) -> &str {
    let trimmed = command.trim_end();
    match trimmed.strip_suffix('&') {
        Some(rest)
            if !rest.ends_with('&') && (rest.len() - rest.trim_end_matches('\\').len()).is_multiple_of(2) =>
        {
            rest.trim_end()
        }
        _ => command,
    }
}

/// Path arguments preserve the native spelling of directories and shell operands.
fn run_line(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if let [ArgValue::Path(command), ArgValue::Path(dir)] = args.0.as_slice() {
            return launch(&core, &inv, command.as_os_str(), dir).await;
        }
        let Some(ArgValue::Value(Value::Map(table))) = args.0.first() else {
            return Err(CmdError::user("shell.async_run takes {command, cwd}"));
        };
        let command = text_field(table, "command")
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| CmdError::user("No command given"))?;
        let dir = match (args.0.get(1), text_field(table, "cwd")) {
            (Some(ArgValue::Path(dir)), _) => dir.clone(),
            (_, Some(dir)) => PathBuf::from(&*dir),
            _ => core
                .read(|r| inv.directory(r.editor()))?
                .ok_or(CmdError::Cancelled)?,
        };
        launch(&core, &inv, OsStr::new(&*command), &dir).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let term = ned_core::mode::named(reg.editor(), TERM_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the terminal mode is not defined")))?;
    let copy = modal::state::named(reg.editor(), COPY)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the copy state is not defined")))?;
    let owner = reg.unit();
    reg.mode(shell_output_mode(owner, term, copy))?;
    reg.command(CommandDef::anywhere(
        "shell.async_project",
        "Run a shell command in the project root, its output in a terminal popup. The prompt starts with \
         the primary selection. Use \\<shell-output>\\[shell.send_input] to answer the program.",
        Handler::Async(|core, inv, _: Args| async_shell(core, inv, Root::Project)),
    ))?;
    reg.command(CommandDef::anywhere(
        "shell.async_here",
        "Run a shell command in this buffer's directory, its output in a terminal popup. The prompt starts \
         with the primary selection. Use \\<shell-output>\\[shell.send_input] to answer the program.",
        Handler::Async(|core, inv, _: Args| async_shell(core, inv, Root::Here)),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&[SHELL_OUTPUT_MODE]),
        "shell.send_input",
        "Send a line to the async shell command in this popup, staying in copy state. Password prompts \
         mask the answer. Use \\<terminal-copy>\\[terminal.char_mode] to type directly.",
        Handler::Async(send_input),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        "shell.async_run",
        "Run a shell command line in the async shell's terminal popup: {command, cwd}.",
        Handler::Async(run_line),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&[ASYNC_SHELL_PROMPT_MAP]),
        "shell.prompt_dir",
        "In the async shell prompt (`shell.async_project`, `shell.async_here`, `git.run_shell`): read \
         another directory and ask again there.",
        Handler::Sync(|cx, _, _| dir_pivot::pivot_dir(cx)),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&[ASYNC_SHELL_PROMPT_MAP]),
        "shell.prompt_root",
        "In the async shell prompt (`shell.async_project`, `shell.async_here`, `git.run_shell`): move \
         the prompt to the project root, or back to where it started.",
        Handler::Sync(|cx, _, _| dir_pivot::pivot_root(cx)),
    ))?;
    let shell = reg.keymap(SHELL_MAP);
    map::define(
        reg,
        ASYNC_SHELL_PROMPT_MAP,
        Some(Arc::from(
            "The async shell prompt: the shell prompt's keys and the directory pivots.",
        )),
        Some(&[shell]),
    )?;
    Ok(())
}
