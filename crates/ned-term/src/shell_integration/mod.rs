// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Shell integration adds prompt marks and exchanges command lines through private files.
//! The key sequences must match the shell scripts. Private keys avoid user bindings.
//! Fish 4 supplies its own prompt marks. Login bash ignores `--rcfile`.
//! OSC 133 marks the prompt (A), input (B), output (C) and command exit (D with optional status).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ned_base::{BufferId, CancelToken, JobId, SubId, ViewId};
use ned_core::command::cancellable;
use ned_core::event::bus::{BufferKinds, Scope, SubOptions, Subscription, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Value};
use ned_core::{AsyncCx, CmdError, CmdResult, Cx};
use ned_platform::dirs::Dirs;
use ned_platform::env::shell::ShellKind;
use ned_platform::fs::vfs::{Bytes, RemoveOpts, Vfs};
use ned_platform::proc::SpawnCommand;
use ned_platform::remote::wsl;
use ned_proc::{EnvPolicy, JobHandle, JobSpec, OutputSink};
use tokio::sync::{Notify, oneshot};

use crate::manager::{self, TermInput};
use crate::osc133::off_core;
use crate::record::TerminalShared;

ned_core::declare_options! {
    /// Load ned's integration in new interactive shells.
    /// Prompt jumps, output selection and exit status use marks sent by the shell.
    /// Ned adds these marks and directory reporting to bash, zsh and PowerShell. Cmd reports
    /// prompts and directories only. Fish 4 sends its own marks even with this option off.
    /// The integration also enables `\[terminal.edit_input]` in bash, zsh and fish, and in PowerShell on Windows.
    pub SHELL_INTEGRATION: bool = "terminal.shell_integration", default true, scopes GLOBAL | PROJECT;
}

const SCRIPTS: [(&str, &str); 5] = [
    ("bash/ned.bash", include_str!("ned.bash")),
    ("zsh/.zshenv", include_str!("zshenv.zsh")),
    ("zsh/ned.zsh", include_str!("ned.zsh")),
    ("fish/ned.fish", include_str!("ned.fish")),
    ("powershell/ned.ps1", include_str!("ned.ps1")),
];

// Editors with the same package version can still expect different input report headers.
const SCRIPT_DIR: &str = concat!(env!("CARGO_PKG_VERSION"), "-2");

/// The variable the zsh scripts read the user's own `ZDOTDIR` from.
/// The integration's `.zshenv` restores it before sourcing the user's `.zshenv`.
const USER_ZDOTDIR: &str = "NED_ZSH_ZDOTDIR";

const INPUT_FILE: &str = "NED_SHELL_INPUT_FILE";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Report,
    Set,
    Accept,
}

/// The request number travels in the same PTY write as the action. A fresh
/// prefix clears a partial number left by another reader. No digit is plain text.
fn keys(serial: u64, action: Action, console: bool) -> Vec<u8> {
    use std::fmt::Write as _;

    let mut keys = String::new();
    let mut key = |code: u32, function: u8| {
        if console {
            // ConPTY needs win32-input-mode events (down and up, Shift + Ctrl + Alt).
            let vk = 111 + function;
            let _ = write!(keys, "\x1b[{vk};0;0;1;26;1_\x1b[{vk};0;0;0;26;1_");
        } else {
            // Fish accepts private-use code points in CSI u.
            let _ = write!(keys, "\x1b[{code}u");
        }
    };
    if action != Action::Accept {
        key(983042, 11);
        for digit in serial.to_string().bytes() {
            let d = digit - b'0';
            key(983050 + u32::from(d), 12 + d);
        }
    }
    match action {
        Action::Report => key(983040, 24),
        Action::Set => key(983044, 22),
        Action::Accept => key(983041, 23),
    }
    keys.into_bytes()
}

/// The shell creates a `.console` marker when it needs console key events.
const CONSOLE: &str = "console";

const HISTORY: &str = "history";

const HISTORY_ENTRIES: usize = 1000;

const READY_WAIT: Duration = Duration::from_secs(2);

const REPORT_WAIT: Duration = Duration::from_secs(15);

const REPORT_POLL_FIRST: Duration = Duration::from_millis(1);

const REPORT_POLL: Duration = Duration::from_millis(40);

#[derive(Default)]
struct Written {
    dir: Option<PathBuf>,
    input: Option<PathBuf>,
    started: bool,
    done: Arc<Notify>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Integration {
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
}

/// These startup flags leave room for ned's own integration scripts.
fn only_interactive(args: &[OsString]) -> bool {
    args.iter()
        .all(|arg| matches!(arg.to_str(), Some("-i" | "-l" | "--login" | "-il" | "-li")))
}

fn login(args: &[OsString]) -> bool {
    args.iter()
        .any(|arg| matches!(arg.to_str(), Some("-l" | "--login" | "-il" | "-li")))
}

fn powershell_interactive(args: &[OsString]) -> bool {
    args.iter().all(|arg| {
        arg.to_str().is_some_and(|arg| {
            [
                "-nologo",
                "-nol",
                "-noprofile",
                "-nop",
                "-login",
                "-l",
                "-interactive",
                "-sta",
                "-mta",
            ]
            .iter()
            .any(|flag| arg.eq_ignore_ascii_case(flag))
        })
    })
}

fn cmd_interactive(args: &[OsString]) -> bool {
    args.iter().all(|arg| {
        arg.to_str().is_some_and(|arg| {
            ["/d", "/q", "/a", "/u"]
                .iter()
                .any(|flag| arg.eq_ignore_ascii_case(flag))
        })
    })
}

/// A non-login system sh with no ENV reads no profile. Its first output is the
/// primary prompt. A configured prompt can itself run commands, so exclude it too.
pub(crate) fn plain_sh(env: &EnvPolicy, job: &JobSpec) -> bool {
    if ned_platform::fs::ssh::is_remote(&job.cwd)
        || !matches!(job.program.to_str(), Some("/bin/sh" | "/usr/bin/sh"))
        || !job.args.iter().all(|arg| arg == "-i")
    {
        return false;
    }
    let vars = env.build(job.context, &job.extra_env);
    ["ENV", "PS1"]
        .iter()
        .all(|key| ned_platform::env::var(&vars, key).is_none_or(OsStr::is_empty))
}

fn windows_shell(program: &OsStr) -> Option<&'static str> {
    let stem = Path::new(program).file_stem()?.to_str()?;
    if stem.eq_ignore_ascii_case("powershell") || stem.eq_ignore_ascii_case("pwsh") {
        Some("powershell")
    } else if stem.eq_ignore_ascii_case("cmd") {
        Some("cmd")
    } else {
        None
    }
}

/// Dot-source a script block for global scope even under the Restricted execution policy.
fn powershell_source(script: &Path) -> Option<String> {
    let path = ShellKind::Pwsh.quoted(script.to_str()?);
    Some(format!(
        ". ([ScriptBlock]::Create([IO.File]::ReadAllText({path})))"
    ))
}

/// Cmd cannot expand `%ERRORLEVEL%` in its prompt or mark output start.
/// Emit `D` without a status and omit `C`.
/// `$E` is cmd's escape, `$E\` the string terminator.
fn cmd_prompt(prompt: Option<&OsStr>) -> OsString {
    let mut marked = OsString::from(r"$E]133;D$E\$E]7;kitty-shell-cwd:///$P$E\$E]133;A$E\");
    marked.push(prompt.filter(|p| !p.is_empty()).unwrap_or(OsStr::new("$P$G")));
    marked.push(r"$E]133;B$E\");
    marked
}

/// Inject startup code only for interactive shells so scripts and commands run unchanged.
fn integrate(
    scripts: &Path,
    input: &Path,
    program: &OsStr,
    args: &[OsString],
    vars: &dyn Fn(&str) -> Option<OsString>,
) -> Option<Integration> {
    let reports = (
        OsString::from(INPUT_FILE),
        ned_platform::path::into_shown(input.to_owned()).into_os_string(),
    );
    match windows_shell(program) {
        Some("powershell") if powershell_interactive(args) => {
            let source = powershell_source(&scripts.join("powershell/ned.ps1"))?;
            let args = args
                .iter()
                .cloned()
                .chain([
                    OsString::from("-NoExit"),
                    OsString::from("-Command"),
                    OsString::from(source),
                ])
                .collect();
            return Some(Integration {
                args,
                env: vec![reports],
            });
        }
        Some("cmd") if cmd_interactive(args) => {
            let prompt = cmd_prompt(vars("PROMPT").as_deref());
            return Some(Integration {
                args: args.to_vec(),
                env: vec![(OsString::from("PROMPT"), prompt)],
            });
        }
        Some(_) => return None,
        None => {}
    }
    if !only_interactive(args) {
        return None;
    }
    match manager::program_name(program).as_str() {
        name if ned_platform::env::same_name(OsStr::new(name), OsStr::new("bash"))
            && !login(args)
            && !wsl::is_bash_launcher(Path::new(program)) =>
        {
            let rcfile = ned_platform::path::into_shown(scripts.join("bash/ned.bash"));
            let args = [OsString::from("--rcfile"), rcfile.into_os_string()]
                .into_iter()
                .chain(args.iter().cloned())
                .collect();
            Some(Integration {
                args,
                env: vec![reports],
            })
        }
        "zsh" => {
            let mut env = vec![
                (OsString::from("ZDOTDIR"), scripts.join("zsh").into_os_string()),
                reports,
            ];
            if let Some(dir) = vars("ZDOTDIR") {
                env.push((OsString::from(USER_ZDOTDIR), dir));
            }
            Some(Integration {
                args: args.to_vec(),
                env,
            })
        }
        "fish" => {
            let script = scripts.join("fish/ned.fish");
            let source = format!("source {}", ShellKind::Fish.quoted(script.to_str()?));
            let args = [OsString::from("--init-command"), OsString::from(source)]
                .into_iter()
                .chain(args.iter().cloned())
                .collect();
            Some(Integration {
                args,
                env: vec![reports],
            })
        }
        _ => None,
    }
}

/// Set by the launch worker before the job starts, only for a script with a line bridge.
/// The shell may still be sourcing the user's startup files at this point.
pub(crate) type InputFile = Arc<OnceLock<PathBuf>>;

pub(crate) fn spawn(
    cx: &mut Cx<'_>,
    b: BufferId,
    spec: JobSpec,
    sink: Box<dyn OutputSink>,
) -> (JobHandle, Option<InputFile>) {
    let ed = cx.editor();
    let files = ed.ext.get::<Written>().and_then(|w| {
        let scripts = w.dir.clone()?;
        let file = w.input.as_ref()?.join(format!("{:016x}", getrandom::u64().ok()?));
        Some((scripts, file))
    });
    let Some((scripts, file)) = files.filter(|_| opt(ed, SHELL_INTEGRATION, b, ViewId::default())) else {
        return (cx.services().jobs.spawn(spec, sink), None);
    };
    let report = file.clone();
    let input = InputFile::default();
    let selected = Arc::clone(&input);
    let prep = Box::new(move |cmd: &mut SpawnCommand| prepare(cmd, &scripts, report, &selected));
    let job = cx.services().jobs.spawn_prepared(spec, sink, Some(prep));
    clean_on_exit(cx, job.clone(), file);
    (job, Some(input))
}

/// Select the startup script using the effective child environment on the job's blocking pool.
fn prepare(cmd: &mut SpawnCommand, scripts: &Path, report: PathBuf, selected: &OnceLock<PathBuf>) {
    if wsl::resolve_bash(cmd).is_err() {
        return;
    }
    let vars = |name: &str| ned_platform::env::var(&cmd.env, name).map(OsStr::to_owned);
    if let Some(integration) = integrate(scripts, &report, &cmd.program, &cmd.args, &vars) {
        if integration.env.iter().any(|(name, _)| name == INPUT_FILE) {
            let _ = selected.set(report);
        }
        cmd.args = integration.args;
        for (name, value) in integration.env {
            cmd.env
                .retain(|(old, _)| !ned_platform::env::same_name(old, &name));
            cmd.env.push((name, value));
        }
    }
}

/// Command lines can contain passwords. Check both directories because the runtime
/// directory may be under a shared temporary directory.
async fn install_scripts(core: &AsyncCx, dir: &Path, runtime: &Path, input: &Path) -> std::io::Result<()> {
    let private = [runtime.to_owned(), input.to_owned()];
    off_core(core, move || {
        private
            .iter()
            .try_for_each(|dir| ned_platform::ipc::prepare_private_dir(dir))
    })
    .await
    .map_err(std::io::Error::other)??;
    write_scripts(core.services().vfs.as_ref(), dir).await
}

/// Replacing a cached script need not wait for a disk sync.
async fn write_scripts(vfs: &dyn Vfs, dir: &Path) -> std::io::Result<()> {
    for (path, text) in SCRIPTS {
        let file = dir.join(path);
        if vfs.read(&file).await.is_ok_and(|old| old == text.as_bytes()) {
            continue;
        }
        vfs.write_new(&file, Bytes::from_static(text.as_bytes()), 0o644)
            .await?;
    }
    Ok(())
}

impl Written {
    /// A failed write wakes the current waiters but leaves installation open to a later launch.
    fn finish(&mut self, paths: Option<(PathBuf, PathBuf)>) {
        if let Some((dir, input)) = paths {
            self.dir = Some(dir);
            self.input = Some(input);
        }
        self.started = false;
        self.done.notify_waiters();
    }
}

fn start_writing(cx: &mut Cx<'_>) -> Option<Arc<Notify>> {
    let written = cx.editor().ext.get_or_default::<Written>();
    if written.dir.is_some() {
        return None;
    }
    let done = Arc::clone(&written.done);
    if std::mem::replace(&mut written.started, true) {
        return Some(done);
    }
    let Some((dir, runtime)) = cx.editor().ext.get::<Dirs>().map(|dirs| {
        let scripts = dirs.cache().join("shell-integration").join(SCRIPT_DIR);
        (scripts, dirs.runtime().to_owned())
    }) else {
        cx.editor().ext.get_or_default::<Written>().started = false;
        return None;
    };
    cx.spawn(TaskScope::Detached, "terminal.shell_integration", move |core| {
        Box::pin(async move {
            let input = runtime.join("shell-input");
            let wrote = install_scripts(&core, &dir, &runtime, &input).await;
            if let Err(err) = &wrote {
                tracing::warn!(dir = %dir.display(), %err, "shell integration scripts not written");
            }
            let _shut = core.update(|cx| {
                let written = cx.editor().ext.get_or_default::<Written>();
                written.finish(wrote.ok().map(|()| (dir, input)));
            });
        })
    });
    Some(done)
}

fn write_once(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    start_writing(cx);
    Ok(Value::Nil)
}

/// A shell launched before the scripts are ready or after a write failure skips integration.
pub(crate) async fn scripts_ready(core: &AsyncCx) {
    let Ok(Some(done)) = core.update(start_writing) else {
        return;
    };
    // Creating the future before the next await avoids missing completion on this thread.
    let notified = done.notified();
    let _waited = tokio::time::timeout(READY_WAIT, notified).await;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Prompt {
    job: JobId,
    command: u64,
    typed: u64,
}

impl Prompt {
    pub(crate) fn of(term: &TerminalShared) -> Self {
        Self {
            job: term.job(),
            command: term.command_number(),
            typed: term.typed_at(),
        }
    }

    pub(crate) fn check(self, term: &TerminalShared) -> CmdResult {
        if term.exited() {
            return Err(CmdError::Cancelled);
        }
        self.check_current(Self::of(term))
    }

    pub(crate) fn same_command(self, current: Self) -> bool {
        self.job == current.job && self.command == current.command
    }

    fn check_current(self, current: Self) -> CmdResult {
        (self == current).then_some(()).ok_or(CmdError::Cancelled)
    }
}

struct ShellInput {
    prompt: Prompt,
    file: PathBuf,
    console: bool,
    serial: u64,
}

impl ShellInput {
    fn check(&self, ed: &ned_core::Editor, b: BufferId) -> CmdResult {
        let entry = manager::entry(ed, b)
            .filter(|e| e.input_serial == self.serial)
            .ok_or(CmdError::Cancelled)?;
        self.prompt.check(&entry.shared)
    }

    fn send(&self, cx: &mut Cx<'_>, b: BufferId, action: Action, cancel: &CancelToken) -> CmdResult {
        self.check(cx.editor(), b)?;
        let bytes = keys(self.serial, action, self.console);
        if self.console {
            manager::live(cx.editor(), b)?.console_keys_sent();
        }
        cancel.check()?;
        manager::send(cx, b, TermInput::Bytes(bytes.into()))
    }

    async fn read(
        &self,
        core: &AsyncCx,
        b: BufferId,
        action: Action,
        cancel: &CancelToken,
    ) -> Result<(String, String, bool), CmdError> {
        core.update(|cx| self.send(cx, b, action, cancel))??;
        let vfs = &core.services().vfs;
        let reply = answer(self.serial, || vfs.read(&self.file), parts);
        let parts = cancellable(cancel, reply)
            .await?
            .map_err(|err| if action == Action::Set { unwritten() } else { err })?;
        cancel.check()?;
        core.read(|r| self.check(r.editor(), b))??;
        Ok(parts)
    }
}

/// A nested shell or ssh could interpret private keys as input. On Windows the foreground
/// group is inferred, so a live input prompt takes precedence.
/// If the foreground group is unknown, let the shell answer.
async fn input_file(core: &AsyncCx, b: BufferId) -> Option<ShellInput> {
    let (job, file, prompt, first) = core
        .read(|r| {
            let entry = manager::entry(r.editor(), b)?;
            Some((
                entry.shared.job_handle()?.clone(),
                entry.input_file.clone()?,
                Prompt::of(&entry.shared),
                entry.input_serial == 0,
            ))
        })
        .ok()??;
    let shell = tokio::time::timeout(REPORT_WAIT, job.started())
        .await
        .ok()?
        .ok()?;
    let file = file.get()?.clone();
    let vfs = &core.services().vfs;
    // Startup creates the support file. After the first request a missing
    // report is harmless: the next binding will recreate it.
    if first && vfs.stat(&file).await.is_err() {
        return None;
    }
    let inspector = Arc::clone(&core.services().inspector);
    let holds = off_core(core, move || {
        inspector
            .foreground_group(shell)
            .is_none_or(|group| group == shell)
    })
    .await
    .ok()?;
    if !holds {
        if !ned_platform::RUNNING_ON_WINDOWS {
            return None;
        }
        let shared = core.read(|r| manager::terminal(r.editor(), b)).ok()??;
        if !off_core(core, move || {
            shared.with_backend(|vt| manager::at_input_prompt(vt))
        })
        .await
        .ok()?
        {
            return None;
        }
    }
    let console = vfs.stat(&file.with_extension(CONSOLE)).await.is_ok();
    let serial = core
        .update(|cx| {
            let entry = manager::entry_mut(cx.editor(), b)?;
            prompt.check(&entry.shared).ok()?;
            entry.input_serial += 1;
            Some(entry.input_serial)
        })
        .ok()??;
    Some(ShellInput {
        prompt,
        file,
        console,
        serial,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct History {
    file: PathBuf,
    serial: u64,
    pub(crate) ignore_space: bool,
}

impl History {
    /// A history file can still belong to the last request or end inside an entry.
    pub(crate) async fn load(&self, core: &AsyncCx) -> Option<Arc<[Arc<str>]>> {
        let vfs = &core.services().vfs;
        tokio::time::timeout(REPORT_WAIT, async {
            let bytes = answer(self.serial, || vfs.read(&self.file), history_body)
                .await
                .ok()?;
            off_core(core, move || history_entries(&bytes)).await.ok()
        })
        .await
        .ok()?
    }
}

fn history_body(bytes: Bytes) -> Option<Bytes> {
    bytes.strip_prefix(b"\n")?;
    let mut bytes = bytes.slice(1..);
    if !(bytes.starts_with(b"fc\n") || bytes.starts_with(b"nul\n")) || !bytes.ends_with(b"\0\0") {
        return None;
    }
    bytes.truncate(bytes.len() - 2);
    Some(bytes)
}

pub(crate) struct Reported {
    pub(crate) before: String,
    pub(crate) after: String,
    pub(crate) history: History,
}

impl Reported {
    pub(crate) fn line(&self) -> String {
        format!("{}{}", self.before, self.after)
    }

    /// The cursor, in characters from the line's start.
    pub(crate) fn cursor(&self) -> usize {
        self.before.chars().count()
    }
}

/// Bash can tag the request number with its history policy. Both halves
/// must be NUL-terminated before the report is complete.
fn parts(bytes: impl AsRef<[u8]>) -> Option<(String, String, bool)> {
    let bytes = bytes.as_ref();
    let (line, ignore_space) = match bytes.strip_prefix(b":ignorespace\n") {
        Some(line) => (line, true),
        None => (bytes.strip_prefix(b"\n")?, false),
    };
    let mut parts = line.split(|b| *b == 0);
    let (before, after, rest) = (parts.next()?, parts.next()?, parts.next()?);
    let text = |part: &[u8]| String::from_utf8_lossy(part).into_owned();
    (rest.is_empty() && parts.next().is_none()).then(|| (text(before), text(after), ignore_space))
}

/// The first line selects `fc` for bash or `nul` for zsh, fish and PowerShell.
/// Bash `fc -lnr` prefixes entries with a tab and a space or `*` for an edited entry.
/// Unprefixed lines continue the previous entry.
pub(crate) fn history_entries(bytes: &[u8]) -> Arc<[Arc<str>]> {
    let text = String::from_utf8_lossy(bytes);
    let (form, body) = text.split_once('\n').unwrap_or((&text, ""));
    let mut entries: Vec<String> = Vec::new();
    match form {
        "fc" => {
            for line in body.lines() {
                let entry = line.strip_prefix("\t ").or_else(|| line.strip_prefix("\t*"));
                match (entry, entries.last_mut()) {
                    (Some(entry), _) => entries.push(entry.to_owned()),
                    (None, Some(last)) => {
                        last.push('\n');
                        last.push_str(line);
                    }
                    (None, None) => {}
                }
            }
        }
        "nul" => entries.extend(body.split('\0').map(str::to_owned)),
        _ => {}
    }
    let mut seen = std::collections::HashSet::new();
    entries
        .iter()
        .filter(|entry| !entry.trim().is_empty() && seen.insert(entry.as_str()))
        .take(HISTORY_ENTRIES)
        .map(|entry| Arc::from(entry.as_str()))
        .collect()
}

/// The startup script creates the file before accepting private keys. Once it
/// has answered, a missing file no longer means the shell lacks the binding.
pub(crate) async fn report(core: &AsyncCx, b: BufferId) -> Result<Option<Reported>, CmdError> {
    let Some(shell) = input_file(core, b).await else {
        return Ok(None);
    };
    let cancel = core.work_cancel().unwrap_or_else(CancelToken::never);
    let (before, after, ignore_space) = shell.read(core, b, Action::Report, &cancel).await?;
    Ok(Some(Reported {
        before,
        after,
        history: History {
            file: shell.file.with_extension(HISTORY),
            serial: shell.serial,
            ignore_space,
        },
    }))
}

fn unanswered() -> CmdError {
    CmdError::user(
        "No reply from the shell. Another program may be reading the keys. \
         Return to the prompt or open a new terminal with terminal.shell_integration on.",
    )
}

pub(crate) fn unwritten() -> CmdError {
    CmdError::user(
        "The shell did not confirm the edit. Use terminal.edit_input to review the line before running it.",
    )
}

/// A pending file read and a prompt hook can both outlive the destination of
/// the answer. Recheck on delivery too, even if the timer has not fired yet.
pub(crate) async fn while_current<T>(
    check: impl Fn() -> CmdResult,
    work: impl Future<Output = Result<T, CmdError>>,
) -> Result<T, CmdError> {
    check()?;
    let mut work = std::pin::pin!(tokio::time::timeout(REPORT_WAIT, work));
    loop {
        tokio::select! {
            result = &mut work => {
                check()?;
                return result.map_err(|_| unanswered())?;
            }
            () = tokio::time::sleep(REPORT_POLL) => check()?,
        }
    }
}

/// Poll early for an idle shell. A slow handler may still be writing an earlier answer.
async fn answer<T, F>(
    serial: u64,
    mut read: impl FnMut() -> F,
    parse: impl Fn(Bytes) -> Option<T>,
) -> Result<T, CmdError>
where
    F: Future<Output = std::io::Result<Bytes>>,
{
    let header = serial.to_string();
    let wait = async {
        let mut pause = REPORT_POLL_FIRST;
        loop {
            if let Ok(bytes) = read().await
                && bytes.starts_with(header.as_bytes())
                && let Some(value) = parse(bytes.slice(header.len()..))
            {
                return value;
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(REPORT_POLL);
        }
    };
    tokio::time::timeout(REPORT_WAIT, wait)
        .await
        .map_err(|_| unanswered())
}

fn draft_bytes(serial: u64, before: &str, after: &str) -> Vec<u8> {
    format!("{serial}\0{before}\0{after}\0").into_bytes()
}

/// The writer owns cleanup even if the caller stops waiting while the filesystem
/// is blocked. Only the caller can issue a set key, after a complete write.
async fn publish(
    core: &AsyncCx,
    shell: &ShellInput,
    before: &str,
    after: &str,
) -> Result<oneshot::Sender<()>, CmdError> {
    let path = shell.file.with_extension(format!("draft.{}", shell.serial));
    let data = draft_bytes(shell.serial, before, after);
    let vfs = Arc::clone(&core.services().vfs);
    let (ready, saved) = oneshot::channel();
    core.spawn(TaskScope::Detached, "terminal.line_draft", async move {
        if vfs
            .write_exclusive_buffered(&path, data.into(), 0o600)
            .await
            .is_ok()
        {
            let (lease, released) = oneshot::channel();
            if ready.send(lease).is_ok() {
                let _ = released.await;
            }
            let _ = vfs.remove_file(&path).await;
        }
    });
    saved.await.map_err(|_| unwritten())
}

pub(crate) async fn set_line(
    core: &AsyncCx,
    b: BufferId,
    before: &str,
    after: &str,
    cancel: &CancelToken,
) -> CmdResult {
    send_draft(core, b, before, after, cancel).await.map(drop)
}

async fn handover<T>(
    cancel: &CancelToken,
    work: impl Future<Output = Result<T, CmdError>>,
) -> Result<T, CmdError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(CmdError::Cancelled),
        () = tokio::time::sleep(REPORT_WAIT) => Err(unwritten()),
        result = work => result,
    }
}

/// The deadline includes inspection, the console marker, publication and the reply.
async fn send_draft(
    core: &AsyncCx,
    b: BufferId,
    before: &str,
    after: &str,
    cancel: &CancelToken,
) -> Result<ShellInput, CmdError> {
    if before.contains('\0') || after.contains('\0') {
        return Err(unwritten());
    }
    handover(cancel, async {
        let shell = input_file(core, b).await.ok_or_else(unwritten)?;
        let _lease = publish(core, &shell, before, after).await?;
        let shown = shell.read(core, b, Action::Set, cancel).await?;
        if shown.0 != before || shown.1 != after {
            return Err(unwritten());
        }
        Ok(shell)
    })
    .await
}

/// Accept exactly once, with no mutable file left for a delayed accept key to read.
pub(crate) async fn replace_line(core: &AsyncCx, b: BufferId, line: &str, cancel: &CancelToken) -> CmdResult {
    let shell = send_draft(core, b, line, "", cancel).await?;
    core.update(|cx| shell.send(cx, b, Action::Accept, cancel))?
}

/// Remove the launch's files once its job ends, even if the buffer was killed or restarted.
fn clean_on_exit(cx: &mut Cx<'_>, job: JobHandle, file: PathBuf) {
    cx.spawn(TaskScope::Detached, "terminal.shell_input", move |core| {
        Box::pin(async move {
            job.exited().await;
            let vfs = &core.services().vfs;
            for extension in [HISTORY, CONSOLE] {
                let _gone = vfs
                    .remove(&file.with_extension(extension), RemoveOpts::default())
                    .await;
            }
            let _gone = vfs.remove(&file, RemoveOpts::default()).await;
        })
    });
}

fn subscribe(
    reg: &mut Registrar<'_>,
    kind: EventKind,
    about: Option<&str>,
    once: bool,
    callback: fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>,
) {
    let owner = reg.unit();
    subscribe_with(
        reg,
        Subscription {
            id: SubId::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once,
            is_async: false,
            callback: Callback::Rust(Rc::new(callback)),
            owner,
        },
        SubOptions {
            kinds: Some(BufferKinds::all()),
            about: about.map(Arc::from),
        },
    );
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    subscribe(reg, EventKind::StartupDone, None, true, write_once);
    subscribe(
        reg,
        EventKind::ModeEnabled(None),
        Some(crate::state::TERM_MODE),
        true,
        write_once,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use futures_util::future::BoxFuture;
    use ned_platform::fs::LocalVfs;
    use ned_platform::fs::vfs::{DirEntry, SaveRequest, SavedFile, Stat};

    use super::*;

    struct NoSync(LocalVfs);

    impl Vfs for NoSync {
        fn read(&self, path: &Path) -> BoxFuture<'_, std::io::Result<Bytes>> {
            self.0.read(path)
        }

        fn stat(&self, path: &Path) -> BoxFuture<'_, std::io::Result<Stat>> {
            self.0.stat(path)
        }

        fn list_dir(&self, path: &Path) -> BoxFuture<'_, std::io::Result<Vec<DirEntry>>> {
            self.0.list_dir(path)
        }

        fn write_new(&self, path: &Path, data: Bytes, mode: u32) -> BoxFuture<'_, std::io::Result<()>> {
            self.0.write_new(path, data, mode)
        }

        fn save(&self, path: &Path, _: Bytes, _: &SaveRequest) -> BoxFuture<'_, std::io::Result<SavedFile>> {
            let err = std::io::Error::other(format!("{} waited for the disk", path.display()));
            Box::pin(std::future::ready(Err(err)))
        }
    }

    #[expect(clippy::disallowed_methods, reason = "the test owns its Tokio runtime")]
    #[tokio::test]
    async fn the_scripts_are_written_without_a_sync_and_repaired_after_a_crash() {
        let root = ned_platform::test_tools::Scratch::new("shell-scripts").expect("a scratch directory");
        let dir = root.join(SCRIPT_DIR);
        let rcfile = |dir: &Path| {
            let launch = integrate(dir, Path::new(INPUT), OsStr::new("bash"), &[], &|_| None)
                .expect("integrated Bash");
            assert_eq!(launch.args[0], "--rcfile");
            PathBuf::from(&launch.args[1])
        };
        let previous = root.join(env!("CARGO_PKG_VERSION"));
        let old = rcfile(&previous);
        let vfs = NoSync(LocalVfs::new(ned_base::CpuPool::new(
            ned_base::PoolConfig::small(),
        )));
        vfs.write_new(&old, Bytes::from_static(b"previous"), 0o644)
            .await
            .expect("old script");
        write_scripts(&vfs, &dir).await.expect("written");
        assert_eq!(vfs.read(&rcfile(&previous)).await.unwrap(), &b"previous"[..]);
        let damaged = dir.join("bash/ned.bash");
        vfs.write_new(&damaged, Bytes::new(), 0o644)
            .await
            .expect("emptied");
        write_scripts(&vfs, &dir).await.expect("written again");
        vfs.write_new(&old, Bytes::new(), 0o644)
            .await
            .expect("older editor restarted");
        assert_eq!(vfs.read(&rcfile(&dir)).await.unwrap(), SCRIPTS[0].1.as_bytes());
        for (path, text) in SCRIPTS {
            let written = vfs.read(&dir.join(path)).await.expect(path);
            assert_eq!(written, text.as_bytes(), "{path}");
        }
    }

    fn words(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    const SCRIPTS_DIR: &str = "/c/si";
    const INPUT: &str = "/run/ned/shell-input/test-launch";

    #[test]
    fn the_launch_distinguishes_starting_integration_from_an_unsupported_shell() {
        for (program, supported) in [("zsh", true), ("cmd", false), ("sh", false)] {
            let mut cmd = SpawnCommand {
                program: program.into(),
                args: Vec::new(),
                cwd: PathBuf::from(SCRIPTS_DIR),
                env: Vec::new(),
                session: Default::default(),
                raw_args: false,
            };
            let selected = OnceLock::new();
            prepare(&mut cmd, Path::new(SCRIPTS_DIR), INPUT.into(), &selected);
            assert_eq!(selected.get().is_some(), supported, "{program}");
        }
    }

    fn integrate_in(program: &str, args: &[&str], zdotdir: Option<&OsStr>) -> Option<Integration> {
        let vars = |name: &str| zdotdir.filter(|_| name == "ZDOTDIR").map(OsStr::to_owned);
        integrate(
            Path::new(SCRIPTS_DIR),
            Path::new(INPUT),
            OsStr::new(program),
            &words(args),
            &vars,
        )
    }

    #[test]
    fn command_line_reports_go_to_a_folder_of_the_users_alone() {
        use ned_app::headless::{Harness, HarnessOpts};
        use ned_platform::fs::ops;
        use ned_platform::test_tools::{mode, set_mode, symlink_or_skip};
        let input =
            |h: &mut Harness| h.update(|cx| cx.editor().ext.get_or_default::<Written>().input.clone());
        for linked in [false, true] {
            let mut h = Harness::new(HarnessOpts::default()).expect("editor");
            let runtime = h.isolation().dirs().runtime().to_owned();
            let reports = runtime.join("shell-input");
            if linked {
                let elsewhere = h.isolation().dirs().data().join("elsewhere");
                ops::create_dir_all(&elsewhere).expect("a directory");
                if !symlink_or_skip(&elsewhere, &reports) {
                    continue;
                }
            } else {
                ops::create_dir_all(&reports).expect("a directory");
                set_mode(&reports, 0o755).expect("its mode");
            }
            set_mode(&runtime, 0o755).expect("its mode");
            h.update(|cx| cx.editor().ext.remove::<Written>());
            h.update(|cx| drop(start_writing(cx)));
            h.settle();
            for dir in [&runtime, &reports] {
                let mode = mode(dir).expect("its mode").map(|mode| mode & 0o777);
                assert!(
                    linked || mode.is_none_or(|mode| mode == 0o700),
                    "{}: {mode:?}",
                    dir.display()
                );
            }
            assert_eq!(input(&mut h), (!linked).then_some(reports), "a link is refused");
        }
    }

    fn reports() -> (OsString, OsString) {
        (OsString::from(INPUT_FILE), OsString::from(INPUT))
    }

    fn in_scripts(name: &str) -> String {
        Path::new(SCRIPTS_DIR).join(name).display().to_string()
    }

    #[test]
    fn a_shells_own_startup_command_is_left_alone() {
        let cases: &[(&str, &[&str])] = &[
            ("cmd.exe", &["/D", "/K", "rem"]),
            ("pwsh", &["-NoExit", "-File", "x.ps1"]),
            ("bash", &["--rcfile", "x"]),
        ];
        for &(program, args) in cases {
            assert_eq!(integrate_in(program, args, None), None, "{program}");
        }
    }

    #[test]
    fn zsh_gets_the_scripts_zdotdir_and_keeps_the_users() {
        let user = OsStr::new("/home/u/.config/zsh");
        assert_eq!(
            integrate_in("zsh", &[], Some(user)),
            Some(Integration {
                args: Vec::new(),
                env: vec![
                    (OsString::from("ZDOTDIR"), OsString::from(in_scripts("zsh"))),
                    reports(),
                    (OsString::from(USER_ZDOTDIR), user.to_owned()),
                ],
            })
        );
        let login = integrate_in("/bin/zsh", &["-l"], None);
        assert_eq!(
            login.map(|i| i.env.len()),
            Some(2),
            "a login zsh reads ZDOTDIR too"
        );
    }

    /// Interactive bash writes prompts to stderr even with piped input.
    #[allow(
        clippy::disallowed_methods,
        reason = "the test runs a real bash on the script, in a home of its own in the temp directory"
    )]
    fn bash_with_script(
        name: &str,
        text: &str,
        bashrc: &str,
        input: &str,
    ) -> Option<(String, String, PathBuf)> {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        let home = std::env::temp_dir().join(format!("ned-bash-integration-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("a home");
        std::fs::write(home.join(".bashrc"), bashrc).expect("the .bashrc");
        let script = home.join("ned.bash");
        std::fs::write(&script, text).expect("the script");
        let mut child = Command::new(ned_platform::test_tools::posix_tool("bash"))
            .arg("--rcfile")
            .arg(&script)
            .arg("-i")
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .envs(ned_platform::test_tools::posix_env())
            .env("PS1", "$ ")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .expect("the input");
        let out = child.wait_with_output().expect("bash ran");
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        Some((text(&out.stdout), text(&out.stderr), home))
    }

    fn bash_without_ps0() -> String {
        let modern =
            "if (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 3) )); then";
        assert!(SCRIPTS[0].1.contains(modern), "the branch on PS0");
        SCRIPTS[0].1.replace(modern, "if false; then")
    }

    #[test]
    #[allow(clippy::disallowed_methods, reason = "the test removes its private Bash home")]
    fn bash_reports_the_expansion_and_literal_tabs_but_never_a_previous_line() {
        let bashrc = "HISTCONTROL=ignoreboth\nreadonly HISTTIMEFORMAT='%T '\nPS0='start\\n'\n";
        let input = "echo ready\necho !$ >>~/out\n!!\necho 'A\x16\tB'\n echo private\n";
        let Some((_, prompts, home)) = bash_with_script("expanded", SCRIPTS[0].1, bashrc, input) else {
            return;
        };
        let out = std::fs::read_to_string(home.join("out")).expect("both commands ran");
        let _ = std::fs::remove_dir_all(home);
        assert_eq!(out, "ready\nready\n");
        let lines: Vec<_> = prompts
            .split("\x1b]133;C;bash")
            .skip(1)
            .filter_map(|s| s.split_once('\x07').map(|(mark, _)| mark))
            .collect();
        assert_eq!(
            lines,
            [
                ";cmdline_url=echo%20ready",
                ";cmdline_url=echo%20ready%20>>~/out",
                "",
                ";cmdline_url=echo%20'A%09B'",
                "",
            ],
            "{prompts:?}"
        );
    }

    /// Bash before 4.4 lacks PS0, including the system bash on macOS.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test reads what the user's trap wrote in the home it removes"
    )]
    fn a_bash_without_ps0_ends_blocks_from_a_debug_trap_and_keeps_the_users_trap() {
        let script = bash_without_ps0();
        let bashrc = r#"trap 'echo "$?:$BASH_COMMAND" >>~/trapped; : '\''quoted'\''' DEBUG"#;
        let input = "false\n\ntrue\necho \"[$?]\"\n";
        let Some((marks, prompts, home)) = bash_with_script("debug-trap", &script, bashrc, input) else {
            eprintln!("no bash here");
            return;
        };
        let trapped = std::fs::read_to_string(home.join("trapped")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&home);
        let ends: Vec<&str> = marks
            .match_indices("\x1b]133;D;")
            .map(|(at, _)| &marks[at + 8..at + 9])
            .collect();
        assert_eq!(
            ends,
            ["1", "0", "0"],
            "false, true and echo end blocks, the empty line none: {marks:?}"
        );
        assert!(
            marks.contains("[0]"),
            "a command sees the status before it: {marks:?}"
        );
        assert_eq!(
            prompts.matches("\x1b]133;C").count(),
            3,
            "three outputs start: {prompts:?}"
        );
        assert!(
            trapped.contains("0:false\n") && trapped.contains("1:true\n"),
            "the user's trap sees the status and the command: {trapped:?}"
        );
    }

    /// With `extdebug`, a nonzero DEBUG trap skips the command.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test removes the home the real bash ran in"
    )]
    fn a_bash_without_ps0_runs_every_command_under_extdebug_and_keeps_the_last_argument() {
        let script = bash_without_ps0();
        let input = "false\n\necho AFTER-FALSE\necho one two\necho \"[$_]\"\n";
        // Git Bash includes a command substitution in PS1. With extdebug the DEBUG
        // trap runs in the subshell while Bash draws the prompt.
        let bashrc = "shopt -s extdebug\nPS1='$(printf branch)> '\n";
        let Some((marks, prompts, home)) = bash_with_script("extdebug", &script, bashrc, input) else {
            eprintln!("no bash here");
            return;
        };
        let _ = std::fs::remove_dir_all(&home);
        let ends: Vec<&str> = marks
            .match_indices("\x1b]133;D;")
            .map(|(at, _)| &marks[at + 8..at + 9])
            .collect();
        assert_eq!(
            ends,
            ["1", "0", "0", "0"],
            "every command ends a block, the empty line none: {marks:?}"
        );
        assert!(
            marks.contains("AFTER-FALSE"),
            "the command after a failing one runs: {marks:?}"
        );
        assert!(
            marks.contains("[two]"),
            "`$_` is the last line's last argument: {marks:?}"
        );
        assert_eq!(
            prompts.matches("\x1b]133;C").count(),
            4,
            "four outputs start, none at a prompt (the trap runs in ned's functions too): {prompts:?}"
        );
        assert!(
            prompts.find("\x1b]133;A") < prompts.find("\x1b]133;C"),
            "the first output starts after the first prompt: {prompts:?}"
        );
    }

    #[expect(clippy::disallowed_methods, reason = "the test owns its Tokio runtime")]
    #[tokio::test(start_paused = true)]
    async fn a_shell_that_answers_after_three_seconds_keeps_its_line_and_cursor() {
        let ready = tokio::time::Instant::now() + Duration::from_secs(3);
        let read = || {
            let bytes = if tokio::time::Instant::now() < ready {
                Bytes::new()
            } else {
                Bytes::from_static(b"1\necho \0slow\0")
            };
            std::future::ready(Ok(bytes))
        };
        let got = while_current(|| Ok(()), answer(1, read, parts)).await.unwrap();
        assert_eq!(got, ("echo ".into(), "slow".into(), false));
        assert!(tokio::time::Instant::now() >= ready);
    }

    #[expect(clippy::disallowed_methods, reason = "the test owns its Tokio runtime")]
    #[tokio::test(start_paused = true)]
    async fn typing_ends_the_wait_and_the_late_answer_cannot_open_the_next_edit() {
        use std::cell::Cell;
        let first = Prompt {
            job: JobId::default(),
            command: 4,
            typed: 7,
        };
        let current = Cell::new(first);
        let file: Cell<&'static [u8]> = Cell::new(b"");
        let read = || std::future::ready(Ok(Bytes::from_static(file.get())));
        let mut waiting = std::pin::pin!(while_current(
            || first.check_current(current.get()),
            answer(1, read, parts),
        ));
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        current.set(Prompt { typed: 8, ..first });
        assert!(matches!(waiting.await, Err(CmdError::Cancelled)));
        assert_eq!(file.get(), b"", "the shell has yet to reply");

        let second = current.get();
        let mut next = std::pin::pin!(while_current(
            || second.check_current(current.get()),
            answer(2, read, parts),
        ));
        assert!(futures_util::poll!(next.as_mut()).is_pending());
        file.set(b"1\necho a\0\0");
        tokio::time::advance(REPORT_POLL).await;
        assert!(futures_util::poll!(next.as_mut()).is_pending());
        file.set(b"2\necho ab\0\0");
        assert_eq!(next.await.unwrap(), ("echo ab".into(), String::new(), false));
    }

    #[expect(clippy::disallowed_methods, reason = "the test owns its Tokio runtime")]
    #[tokio::test(start_paused = true)]
    async fn a_command_that_starts_during_the_read_invalidates_even_a_complete_answer() {
        let first = Prompt {
            job: JobId::default(),
            command: 4,
            typed: 7,
        };
        let current = std::cell::Cell::new(first);
        let read = || {
            current.set(Prompt { command: 5, ..first });
            std::future::ready(Ok(Bytes::from_static(b"1\necho old\0\0")))
        };
        let got = while_current(|| first.check_current(current.get()), answer(1, read, parts)).await;
        assert!(matches!(got, Err(CmdError::Cancelled)));
    }

    #[expect(clippy::disallowed_methods, reason = "the test owns its Tokio runtime")]
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_key_times_out_even_if_the_file_read_stalls() {
        let start = tokio::time::Instant::now();
        let error = answer(1, std::future::pending, parts).await.unwrap_err();
        assert!(error.to_string().contains("terminal.shell_integration"));
        assert!((REPORT_WAIT..REPORT_WAIT + REPORT_POLL).contains(&start.elapsed()));
    }

    #[test]
    fn each_request_numbers_itself_even_if_the_last_one_was_swallowed() {
        assert_eq!(
            keys(12, Action::Report, false),
            b"\x1b[983042u\x1b[983051u\x1b[983052u\x1b[983040u"
        );
        assert_eq!(
            keys(13, Action::Set, false),
            b"\x1b[983042u\x1b[983051u\x1b[983053u\x1b[983044u"
        );
        assert_eq!(keys(13, Action::Accept, false), b"\x1b[983041u");
        let console = |vk| format!("\x1b[{vk};0;0;1;26;1_\x1b[{vk};0;0;0;26;1_");
        assert_eq!(
            keys(90, Action::Set, true),
            [122, 132, 123, 133].map(console).concat().as_bytes()
        );
        assert_eq!(keys(90, Action::Accept, true), console(134).as_bytes());
    }

    #[expect(clippy::disallowed_methods, reason = "the test owns its Tokio runtime")]
    #[tokio::test(start_paused = true)]
    async fn the_handover_deadline_also_bounds_preparation() {
        let cancel = CancelToken::detached();
        let start = tokio::time::Instant::now();
        let err = handover(&cancel, std::future::pending::<CmdResult>())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("confirm the edit"));
        assert!((REPORT_WAIT..REPORT_WAIT + REPORT_POLL).contains(&start.elapsed()));
    }

    #[expect(clippy::disallowed_methods, reason = "the test owns its Tokio runtime")]
    #[tokio::test(start_paused = true)]
    async fn cancellation_beats_a_simultaneously_completed_inspection_or_save() {
        for waiting_on_save in [false, true] {
            let cancel = CancelToken::detached();
            let (inspected, inspection) = oneshot::channel();
            let (published, publication) = oneshot::channel();
            let mut work = std::pin::pin!(handover(&cancel, async {
                inspection.await.unwrap();
                publication.await.unwrap();
                Ok(())
            }));
            assert!(futures_util::poll!(work.as_mut()).is_pending());
            inspected.send(()).unwrap();
            if waiting_on_save {
                assert!(futures_util::poll!(work.as_mut()).is_pending());
            }
            cancel.cancel();
            published.send(()).unwrap();
            assert!(matches!(work.await, Err(CmdError::Cancelled)));
        }
    }

    #[test]
    fn an_abandoned_save_cleans_up_its_own_file_only() {
        use ned_app::headless::{Harness, HarnessOpts};
        use ned_platform::fs::if_present;

        fn draft(h: &mut Harness, serial: u64) -> Option<Bytes> {
            let path = h.path(&format!("report.draft.{serial}"));
            h.run("read draft", |core| async move {
                if_present(core.services().vfs.read(&path).await).unwrap()
            })
            .expect("draft read finished")
        }

        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        let file = h.path("report");
        let (keep, mut saved) = oneshot::channel();
        h.update(|cx| {
            cx.spawn(TaskScope::Detached, "test.line_draft", move |core| {
                Box::pin(async move {
                    let mut shell = ShellInput {
                        file,
                        prompt: Prompt::default(),
                        console: false,
                        serial: 1,
                    };
                    {
                        let mut abandoned = std::pin::pin!(publish(&core, &shell, "old", ""));
                        assert!(futures_util::poll!(abandoned.as_mut()).is_pending());
                    }
                    shell.serial = 2;
                    let lease = publish(&core, &shell, "ne", "w").await.unwrap();
                    keep.send(lease).unwrap();
                })
            })
        });
        h.settle();
        let lease = saved.try_recv().unwrap();
        assert!(draft(&mut h, 1).is_none());
        assert_eq!(draft(&mut h, 2).unwrap().as_ref(), b"2\0ne\0w\0");
        drop(lease);
        h.settle();
        assert!(draft(&mut h, 2).is_none());
    }

    #[test]
    fn history_needs_the_end_of_the_list_even_after_a_complete_entry() {
        assert!(history_body(Bytes::from_static(b"\nnul\necho first\0")).is_none());
        for bytes in [&b"\nnul\necho first\0\0\0"[..], b"\nfc\n\t echo first\n\0\0"] {
            let body = history_body(Bytes::from_static(bytes)).unwrap();
            let entries = history_entries(&body);
            assert_eq!(entries.len(), 1);
            assert_eq!(&*entries[0], "echo first");
        }
    }

    #[test]
    fn a_report_is_read_once_both_parts_are_written() {
        assert_eq!(
            parts(b":ignorespace\necho \xc3\xa9\0tail\0"),
            Some(("echo é".into(), "tail".into(), true))
        );
        assert_eq!(
            parts(b"\n\0\0"),
            Some((String::new(), String::new(), false)),
            "an empty line"
        );
        assert_eq!(parts(b"\necho\0ta"), None, "the second part is being written");
        assert_eq!(parts(b""), None, "nothing yet");
        assert_eq!(parts(b"\na\0b\0c\0"), None, "no report of ours");
        assert_eq!(parts(b"0\na\0b\0"), None, "a longer request number");
        let reported = Reported {
            before: "λ é".into(),
            after: "x".into(),
            history: History::default(),
        };
        assert_eq!((reported.line(), reported.cursor()), ("λ éx".into(), 3));
        assert_eq!(draft_bytes(7, "a", "b"), b"7\0a\0b\0");
    }
}
