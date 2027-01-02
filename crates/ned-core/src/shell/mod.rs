// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! One-shot commands use project-scoped shell options. Interactive terminals use `terminal.shell`.

pub mod input;
pub mod output;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, ViewId};
use ned_platform::env::same_name;
pub use ned_platform::env::shell::ShellKind;
use ned_platform::env::shell::{
    COMMAND_SHELL_FALLBACK as FALLBACK, COMMAND_SHELL_VAR as SHELL_VAR, preferred_command_shell,
    preferred_terminal_shell,
};
use ned_proc::EnvPolicy;
use smallvec::smallvec;

use crate::command::dispatch::run_nested;
use crate::command::{ArgValue, Args, CmdError, CmdResult, Invocation, InvokeOrigin};
use crate::cx::AsyncCx;
use crate::editor::Editor;
use crate::option::OptType;
use crate::option::store::opt;
use crate::prompt::dir_pivot::{self, DirPrompt, Origin};
use crate::prompt::{self, Asker};
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

crate::declare_options! {
    /// The shell that runs your builds and the commands you start from the editor: `\[compile.project]`,
    /// `\[shell.async_here]`, and `\<dir>\[dir.shell_command]` or `\[dir.async_shell_command]` in a
    /// directory listing. Leave it empty to use your system's shell.
    /// On Linux and macOS, the default is `$SHELL`, or `/bin/sh` if unset.
    /// On Windows, ned uses `pwsh` if installed, then `%ComSpec%`, then `cmd.exe`.
    /// When this option is empty, `ned.env.set` can override that default (`SHELL` or `ComSpec`).
    /// For interactive terminals, set `terminal.shell`.
    /// In `init.lua`: `ned.opt.shell.program = "/usr/bin/fish"`.
    pub PROGRAM: Arc<str> = "shell.program", default Arc::from(""), scopes GLOBAL | PROJECT,
        example Arc::from("/usr/bin/fish");
    /// Choose the arguments that tell `shell.program` to run a command.
    /// Leave empty to use `-NoProfile -Command` for PowerShell, `/D /S /C` for cmd,
    /// or `-c` for other shells. In `init.lua`: `ned.opt.shell.command_args = { "-e", "-c" }`.
    pub COMMAND_ARGS: Vec<Arc<str>> = "shell.command_args", default Vec::new(), scopes GLOBAL | PROJECT,
        type OptType::List(Box::new(OptType::Str)), example vec![Arc::from("-e"), Arc::from("-c")];
}

/// The final argument is the command itself, quoted for cmd.
pub fn command_line(ed: &Editor, env: &EnvPolicy, b: BufferId, command: &str) -> (OsString, Vec<OsString>) {
    native_command_line(ed, env, b, command.as_ref())
}

pub fn native_command_line(
    ed: &Editor,
    env: &EnvPolicy,
    b: BufferId,
    command: &OsStr,
) -> (OsString, Vec<OsString>) {
    let args = opt(ed, COMMAND_ARGS, b, ViewId::default());
    shell_args(program(ed, env, b), &args, command)
}

/// Build a command line as in [`command_line`] with the shell options of the job's directory.
pub fn command_line_with(
    env: &EnvPolicy,
    program: &str,
    args: &[Arc<str>],
    command: &str,
) -> (OsString, Vec<OsString>) {
    shell_args(configured_program(env, program), args, command.as_ref())
}

fn shell_args(program: OsString, args: &[Arc<str>], command: &OsStr) -> (OsString, Vec<OsString>) {
    let kind = ShellKind::of(&program);
    let mut args = command_args(args, kind);
    args.push(kind.line_arg(command));
    (program, args)
}

/// `NAME=value` sets a variable. A bare `NAME` removes it.
pub fn env_entry(entry: &str) -> Option<(OsString, Option<OsString>)> {
    let (name, value) = match entry.split_once('=') {
        Some((name, value)) => (name, Some(OsString::from(value))),
        None => (entry, None),
    };
    (!name.is_empty()).then(|| (OsString::from(name), value))
}

fn command_args(configured: &[Arc<str>], kind: ShellKind) -> Vec<OsString> {
    if configured.is_empty() {
        kind.command_args().iter().map(OsString::from).collect()
    } else {
        configured.iter().map(|arg| OsString::from(&**arg)).collect()
    }
}

pub fn program(ed: &Editor, env: &EnvPolicy, b: BufferId) -> OsString {
    configured_program(env, &opt(ed, PROGRAM, b, ViewId::default()))
}

fn configured_program(env: &EnvPolicy, configured: &str) -> OsString {
    if configured.trim().is_empty() {
        from_env(env)
    } else {
        OsString::from(configured.trim())
    }
}

/// On Windows, prefer `pwsh` to inherited `%ComSpec%`. An explicitly unset or empty
/// shell selects `/bin/sh` or `cmd.exe` directly.
pub fn from_env(env: &EnvPolicy) -> OsString {
    shell_from_env(env, preferred_command_shell)
}

/// Windows terminals also try Windows PowerShell before inherited `%ComSpec%`.
pub fn terminal_from_env(env: &EnvPolicy) -> OsString {
    shell_from_env(env, preferred_terminal_shell)
}

fn shell_from_env(env: &EnvPolicy, preferred: impl FnOnce() -> Option<&'static OsStr>) -> OsString {
    // The user's setting first, an unset one included.
    let set = match env.user_value(OsStr::new(SHELL_VAR)) {
        Some(value) => value,
        None => preferred().map(OsStr::to_owned).or_else(|| {
            env.base()
                .iter()
                .find(|(name, _)| same_name(name, OsStr::new(SHELL_VAR)))
                .map(|(_, value)| value.clone())
        }),
    };
    set.filter(|value| !value.is_empty())
        .unwrap_or_else(|| OsString::from(FALLBACK))
}

/// Settings and string arguments use POSIX quoting on every platform.
pub fn words(what: &str, command: &str) -> Result<Vec<OsString>, CmdError> {
    ned_platform::env::shell::split(command)
        .map(|words| words.into_iter().map(OsString::from).collect())
        .map_err(|err| CmdError::user(format!("{what}: {err}")))
}

/// Pass the job directory after `wsl::job_dir`. A remote host's `sh` reads the line there.
pub fn kind(ed: &Editor, env: &EnvPolicy, b: BufferId, dir: &Path) -> ShellKind {
    let program = program(ed, env, b);
    let args = command_args(
        &opt(ed, COMMAND_ARGS, b, ViewId::default()),
        ShellKind::of(&program),
    );
    ned_proc::remote::line_shell(&program, &args, dir)
}

pub const ASYNC_SHELL_PROMPT_MAP: &str = "prompt:background-command";

/// The history of the shell command lines the async shell and the terminal's line editor read.
pub const SHELL_HISTORY: &str = "shell-command";

/// The prompt can change directories. Use the directory returned with the line.
pub async fn read_async(
    core: &AsyncCx,
    inv: &Invocation,
    origin: Origin,
    dir: PathBuf,
) -> Result<(Arc<str>, PathBuf), CmdError> {
    let asking = DirPrompt {
        what: "Async shell",
        history: SHELL_HISTORY,
        map: ASYNC_SHELL_PROMPT_MAP,
    };
    let view = inv.view;
    let (command, dir) = dir_pivot::read(core, Asker::of(inv), asking, origin, dir, move |ed| {
        prompt::region_text(ed, view).unwrap_or_default()
    })
    .await?;
    if command.trim().is_empty() {
        return Err(CmdError::user("No command given"));
    }
    Ok((command, dir))
}

/// Pass the directory as a path so non-UTF-8 names keep their bytes.
pub async fn run_async(core: &AsyncCx, inv: &Invocation, line: &str, dir: &Path) -> CmdResult {
    run_native_async(core, inv, line.as_ref(), dir).await
}

pub async fn run_native_async(core: &AsyncCx, inv: &Invocation, line: &OsStr, dir: &Path) -> CmdResult {
    let id = core.read(|r| r.editor().reg.commands.id("shell.async_run"))?;
    let id = id.ok_or_else(|| CmdError::user("shell.async_run is not available yet"))?;
    let command = match line.to_str() {
        Some(text) => {
            let table = BTreeMap::from([(Arc::from("command"), Value::Str(Arc::from(text)))]);
            ArgValue::Value(Value::Map(Rc::new(table)))
        }
        None => ArgValue::Path(line.into()),
    };
    let args = Args(smallvec![command, ArgValue::Path(dir.to_owned())]);
    run_nested(core, inv, id, InvokeOrigin::Lua, Some(args)).await
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_words_split_as_a_shell_splits_a_line() {
        assert_eq!(
            words("agents.program", "claude --model opus").unwrap(),
            ["claude", "--model", "opus"].map(OsString::from)
        );
        assert_eq!(
            words(
                "terminal.url_opener",
                "\"/Applications/Fire Fox.app/run\" --new-tab"
            )
            .unwrap(),
            ["/Applications/Fire Fox.app/run", "--new-tab"].map(OsString::from),
            "quotes keep a path with spaces whole"
        );
        assert!(words("agents.program", "  ").unwrap().is_empty());
        assert!(words("agents.program", "claude 'opus").is_err());
    }

    #[test]
    fn the_shell_comes_from_the_environment() {
        let env = EnvPolicy::new([(OsString::from(SHELL_VAR), OsString::from("/usr/bin/fish"))]);
        let started =
            preferred_command_shell().map_or_else(|| OsString::from("/usr/bin/fish"), OsStr::to_owned);
        assert_eq!(
            from_env(&env),
            started,
            "the preferred command shell, else the variable"
        );
        env.set_user_var(SHELL_VAR, Some(OsString::from("/bin/dash")));
        assert_eq!(
            shell_from_env(&env, || panic!("explicit shell must skip PATH")),
            OsString::from("/bin/dash")
        );
        assert_eq!(
            from_env(&env),
            OsString::from("/bin/dash"),
            "the user's setting first"
        );
        assert_eq!(terminal_from_env(&env), OsString::from("/bin/dash"));
        let option = EnvPolicy::new([(OsString::from(SHELL_VAR), OsString::from("/usr/bin/fish"))]);
        option.set_option_vars(vec![(
            OsString::from(SHELL_VAR),
            Some(OsString::from("/bin/zsh")),
        )]);
        assert_eq!(from_env(&option), OsString::from("/bin/zsh"), "env.vars' shell");
        assert_eq!(terminal_from_env(&option), OsString::from("/bin/zsh"));
        let none = EnvPolicy::new([]);
        let fallback = preferred_command_shell().map_or_else(|| OsString::from(FALLBACK), OsStr::to_owned);
        assert_eq!(from_env(&none), fallback);
    }

    #[test]
    fn only_windows_prefers_powershell() {
        if ned_platform::RUNNING_ON_WINDOWS {
            if let Some(shell) = preferred_command_shell() {
                assert_eq!(shell, "pwsh");
            }
            if let Some(shell) = preferred_terminal_shell() {
                assert!(shell == "pwsh" || shell == "powershell", "{shell:?}");
            }
        } else {
            assert_eq!(preferred_command_shell(), None);
            assert_eq!(preferred_terminal_shell(), None);
        }
    }

    #[test]
    fn the_arguments_default_to_those_of_the_shells_kind() {
        use ned_display::RouteEpoch;

        use crate::buffer::{BufferKind, BufferSpec};
        use crate::registry::OwnerClass;

        let mut ed = Editor::new(RouteEpoch::new());
        let unit = ed.units.open("ned-core");
        crate::install(&mut Registrar::new(&mut ed, unit, OwnerClass::Base)).expect("the core registers");
        let b = ed.create_buffer(BufferSpec::new("main.rs", BufferKind::File));
        let env = EnvPolicy::new([]);
        let table: [(&str, &[&str]); 3] = [
            ("/bin/sh", &["-c", "make all"]),
            ("pwsh", &["-NoProfile", "-Command", "make all"]),
            (
                r"C:\Windows\System32\cmd.exe",
                &["/D", "/S", "/C", "\"make all\""],
            ),
        ];
        for (shell, args) in table {
            env.set_user_var(SHELL_VAR, Some(OsString::from(shell)));
            let (program, got) = command_line(&ed, &env, b, "make all");
            assert_eq!(program, OsString::from(shell));
            assert_eq!(
                got,
                args.iter().map(OsString::from).collect::<Vec<_>>(),
                "{shell}"
            );
        }
    }

    #[test]
    fn a_remote_folders_names_are_quoted_for_the_hosts_sh() {
        use ned_display::RouteEpoch;

        use crate::buffer::{BufferKind, BufferSpec};
        use crate::registry::OwnerClass;

        let mut ed = Editor::new(RouteEpoch::new());
        let unit = ed.units.open("ned-core");
        crate::install(&mut Registrar::new(&mut ed, unit, OwnerClass::Base)).expect("the core registers");
        let b = ed.create_buffer(BufferSpec::new("main.rs", BufferKind::File));
        let env = EnvPolicy::new([]);
        let (here, host) = (Path::new("/srv"), Path::new("/ssh:h:/srv"));
        for (shell, own) in [
            ("/usr/bin/fish", ShellKind::Fish),
            ("nu", ShellKind::Nu),
            ("pwsh", ShellKind::Pwsh),
            ("cmd.exe", ShellKind::Cmd),
        ] {
            env.set_user_var(SHELL_VAR, Some(OsString::from(shell)));
            assert_eq!(kind(&ed, &env, b, here), own);
            assert_eq!(kind(&ed, &env, b, host), ShellKind::Posix, "{shell} on a host");
        }
    }
}
