// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ffi::OsString;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken};
use ned_core::{AsyncCx, CmdError, CmdResult, Editor};
use ned_display::KeyInput;
use ned_platform::env::shell::interactive_shell;
use ned_vt::{ScreenPoint, TerminalBackend};

use crate::manager::{self, TermInput};
use crate::remote::REMOTE_CLIENTS;
use crate::{record, shell_integration};

fn unmarked() -> CmdError {
    CmdError::user(
        "No shell prompt mark (OSC 133). Edit at the shell prompt or open a new terminal with terminal.shell_integration on.",
    )
}

pub(crate) fn input_start(ed: &Editor, b: BufferId) -> Result<ScreenPoint, CmdError> {
    let entry = manager::entry(ed, b).ok_or_else(manager::not_terminal)?;
    if !entry.marked {
        return Err(unmarked());
    }
    entry
        .shared
        .with_backend(|vt| vt.shell_input())
        .ok_or_else(|| CmdError::user("The shell is running a command, not reading one"))
}

/// A nested shell can be reading input while the outer shell still reports a running command.
pub(crate) fn runs_command(ed: &Editor, b: BufferId) -> bool {
    manager::entry(ed, b)
        .is_some_and(|entry| entry.marked && entry.shared.with_backend(|vt| vt.shell_input().is_none()))
}

const INTERACTIVE: [&str; 5] = ["-i", "-it", "-ti", "--interactive", "--stdin"];

fn reads_own_line(argv: &[OsString]) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    if interactive_shell(program, args) {
        return true;
    }
    let name = manager::program_name(program);
    if name.trim_start_matches('-') == "ssh" {
        let mut words = args.iter();
        while let Some(word) = words.next() {
            let arg = word.to_string_lossy();
            if arg == "--" {
                return words.next().is_some() && words.next().is_none();
            }
            if !arg.starts_with('-') {
                return words.next().is_none();
            }
            if arg.len() == 2 && "BbcDEeFIiJLlmOopQRSWw".contains(&arg[1..]) {
                words.next();
            }
        }
        return false;
    }
    let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let given = |flags: &[&str]| args.iter().any(|arg| flags.contains(&arg.as_ref()));
    match name.trim_start_matches('-') {
        remote if REMOTE_CLIENTS.contains(&remote) => true,
        "docker" | "podman" | "nerdctl" | "kubectl" => given(&INTERACTIVE),
        "toolbox" => given(&["enter"]),
        _ => false,
    }
}

pub(crate) async fn foreground_reads_line(core: &AsyncCx, b: BufferId) -> Result<bool, CmdError> {
    let foreground = manager::foreground(core, b).await?;
    Ok(foreground.is_some_and(|fg| reads_own_line(&fg.argv)))
}

/// A prompt can reach the grid before the core receives its marks. The caller
/// bounds this wait and the report together.
pub(crate) async fn settled_input_start(core: &AsyncCx, b: BufferId) -> Result<ScreenPoint, CmdError> {
    let wake = std::rc::Rc::new(tokio::sync::Notify::new());
    let listener = std::rc::Rc::clone(&wake);
    let _sub = core.update(|cx| {
        manager::Subscribed::start(
            cx,
            b,
            std::rc::Rc::new(move |_, _, event| {
                if matches!(event, record::TermEvent::Prompt(_) | record::TermEvent::Exited(_)) {
                    listener.notify_one();
                }
            }),
        )
    })??;
    // The worker selects the script before .bashrc can delay creation of the support file.
    let starting = core.read(|r| {
        let entry = manager::entry(r.editor(), b)?;
        if entry.marked || entry.input_file.is_none() {
            return None;
        }
        entry.shared.job_handle().cloned()
    })?;
    if let Some(job) = starting {
        job.started().await.map_err(|_| CmdError::Cancelled)?;
    }
    loop {
        let (found, at_prompt) = core.read(|r| {
            let ed = r.editor();
            let found = input_start(ed, b);
            // The engine can see the exit mark before the event reaches the core.
            let at_prompt = found.is_err()
                && manager::entry(ed, b).is_some_and(|entry| {
                    let integrated = entry.input_file.as_ref().is_some_and(|file| file.get().is_some());
                    !entry.shared.exited()
                        && ((integrated && !entry.marked)
                            || entry.shared.with_backend(|vt| {
                                vt.cursor_at_prompt()
                                    || (integrated
                                        && vt.last_shell_command().is_some_and(|c| c.finished.is_some()))
                            }))
                });
            (found, at_prompt)
        })?;
        if !at_prompt {
            return found;
        }
        wake.notified().await;
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Input {
    pub(crate) text: String,
    /// Cursor offset in characters.
    pub(crate) cursor: usize,
    pub(crate) history: shell_integration::History,
}

/// `None` means no eligible shell can report the line.
pub(crate) async fn current(core: &AsyncCx, b: BufferId) -> Result<Option<Input>, CmdError> {
    Ok(shell_integration::report(core, b).await?.map(|reported| Input {
        text: reported.line(),
        cursor: reported.cursor(),
        history: reported.history,
    }))
}

pub(crate) async fn complete(
    core: &AsyncCx,
    b: BufferId,
    before: &str,
    after: &str,
    cancel: &CancelToken,
) -> CmdResult {
    shell_integration::set_line(core, b, before, after, cancel).await?;
    core.update(|cx| {
        cancel.check()?;
        let shared = manager::live(cx.editor(), b)?;
        let mut tab = Vec::new();
        record::encode_key(&shared.modes().load(), &KeyInput::spec("TAB")[0], &mut tab);
        manager::send(cx, b, TermInput::Bytes(Arc::from(tab)))
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(line: &str) -> Vec<OsString> {
        line.split(' ').map(OsString::from).collect()
    }

    #[test]
    fn a_shell_ssh_or_a_containers_shell_reads_its_own_line() {
        for line in [
            "bash",
            "/usr/bin/bash --norc",
            "-zsh",
            "sh",
            "fish -l",
            "ssh host",
            "ssh -p 2222 host",
            "bash --rcfile file -i",
            "mosh-client 10.0.0.1 60001",
            "docker exec -it box bash",
            "kubectl exec -i pod -- sh",
            "toolbox enter",
        ] {
            assert!(reads_own_line(&argv(line)), "{line}");
        }
    }

    #[test]
    fn a_script_a_shell_command_or_another_program_reads_none() {
        for line in [
            "bash ./build.sh",
            "ssh host command",
            "ssh -p 2222 host command",
            "/bin/sh -c make",
            "zsh -lc true",
            "vim notes.txt",
            "cat",
            "docker build .",
            "toolbox list",
            "",
        ] {
            assert!(!reads_own_line(&argv(line)), "{line}");
        }
        assert!(!reads_own_line(&[]));
    }
}
