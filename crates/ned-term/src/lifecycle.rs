// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Terminal exit and kill handling. The PTY actor writes the footer before the core handles exit.

use std::cell::Cell;
use std::panic::Location;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, JobId, SubId, ViewId};
use ned_core::command::StaticPlace;
use ned_core::command::args::{ArgSpec, ArgValue, Args};
use ned_core::command::invocation::Invocation;
use ned_core::event;
use ned_core::event::bus::BufferKinds;
use ned_core::event::bus::{Scope, SubOptions, Subscription, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::keymap::map::{self, Predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::option::opt;
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler};
use ned_display::TermState;
use ned_platform::fs::ssh::{self, Reach, RemoteName};
use ned_proc::{ExitInfo, ExitStatus};

use crate::api::ShellActivity;
use crate::manager::{self, TermKind};
use crate::{api, state};

ned_core::declare_options! {
    /// Whether the terminal of a shell or of an agent goes when its program ends: its windows show what they
    /// showed before, and a shell's exit other than 0 says so in the echo area (an agent's, its
    /// notification). `false` keeps it, `Process exited with code N` under its output, `q` killing it and `g`
    /// starting its program again. A command's terminal and the async shell keep their output either way.
    pub KILL_BUFFER_ON_EXIT: bool = "terminal.kill_buffer_on_exit", default true, scopes GLOBAL,
        example false;
}

pub fn how_it_ended(info: &ExitInfo) -> String {
    match info.status {
        ExitStatus::Code(code) => format!("exited with code {code}"),
        ExitStatus::Signal(signal) => format!("killed by signal {}", signal_name(signal)),
        ExitStatus::NotStarted => "could not start".to_owned(),
    }
}

pub(crate) fn footer(info: &ExitInfo) -> String {
    format!("Process {}", how_it_ended(info))
}

fn exit_message(program: &str, info: &ExitInfo) -> Option<String> {
    (!matches!(info.status, ExitStatus::Code(0))).then(|| format!("{program}: {}", how_it_ended(info)))
}

fn signal_name(signal: i32) -> String {
    let name = match signal {
        1 => "HUP",
        2 => "INT",
        3 => "QUIT",
        6 => "ABRT",
        9 => "KILL",
        11 => "SEGV",
        13 => "PIPE",
        15 => "TERM",
        _ => return format!("{signal}"),
    };
    format!("SIG{name}")
}

fn closes_on_exit(kind: &TermKind, dir: &Path, status: ExitStatus) -> bool {
    // SSH reports a lost connection as 255. Keep its output and the option to restart.
    matches!(kind, TermKind::Shell | TermKind::Agent(_))
        && !(status == ExitStatus::Code(ned_proc::remote::SSH_ENDED) && starts_with_ssh(dir))
}

pub(crate) fn exited(cx: &mut Cx<'_>, b: BufferId, info: ExitInfo) {
    let ed = cx.editor();
    let kill_on_exit = opt(ed, KILL_BUFFER_ON_EXIT, b, ViewId::default());
    let Some(entry) = manager::entry_mut(ed, b) else {
        return;
    };
    let code = match info.status {
        ExitStatus::Code(code) => Some(code),
        _ => None,
    };
    // The shell's exit status must not replace a completed command's result.
    if entry.activity.as_ref().is_some_and(|cmd| cmd.finished.is_some()) {
        entry.activity = None;
    }
    let command = entry.activity.get_or_insert_with(|| ned_vt::ShellCommand {
        line: Some(Arc::from(manager::program_name(&entry.launch.program))),
        cwd: None,
        started: Some(entry.shared.started_at()),
        finished: None,
    });
    command.finished = Some((std::time::Instant::now(), code));
    entry.exit = Some(info);
    let failed_shell = info.status == ExitStatus::NotStarted && entry.spec.user_shell();
    let auto_close =
        !entry.closing && kill_on_exit && closes_on_exit(&entry.spec.kind, &entry.launch.cwd, info.status);
    entry.closing |= auto_close;
    // Agent process failures are reported by the hub, including a failed start.
    let is_agent = matches!(entry.spec.kind, TermKind::Agent(_));
    let launch_error = entry
        .shared
        .job_handle()
        .and_then(|job| job.start_error())
        .map(ned_proc::output::launch_reason);
    crate::osc133::exit_note(cx.editor(), b, code);
    ned_core::buffer::state::state_changed(cx);
    if let Some(text) = launch_error.or_else(|| {
        (auto_close && !is_agent)
            .then(|| exit_message(&manager::buffer_label(cx.editor(), b), &info))
            .flatten()
    }) {
        cx.editor().message_literal(text);
    }
    if let Err(err) = state::enter(cx, b, TermState::Exited) {
        cx.editor().report_error("terminal", &err);
    }
    if failed_shell {
        manager::close_failed_split(cx.editor(), b);
    }
    let (code, signal) = match info.status {
        ExitStatus::Code(code) => (Value::Int(i64::from(code)), Value::Nil),
        ExitStatus::Signal(signal) => (Value::Nil, Value::Int(i64::from(signal))),
        ExitStatus::NotStarted => (Value::Nil, Value::Nil),
    };
    cx.emit(
        EventKind::Feature(Arc::from("terminal.exited")),
        Some(b),
        vec![code, signal],
    );
}

fn close(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = args.first().and_then(Value::as_buffer)
        && let Some(job) = manager::entry(cx.editor(), b).map(|entry| entry.shared.job())
    {
        close_exited(cx, b, job);
    }
    Ok(Value::Nil)
}

fn close_exited(cx: &mut Cx<'_>, b: BufferId, job: JobId) {
    let Some(entry) = manager::entry(cx.editor(), b) else {
        return;
    };
    if !entry.closing || entry.exit.is_none() || entry.shared.job() != job {
        return;
    }
    let had_input = entry.shared.typed_at() != 0;
    if let Some(closed) = ned_core::server::terminal_exited(cx, b, had_input) {
        cx.spawn(TaskScope::Detached, "terminal.close", move |core| {
            Box::pin(async move {
                let _ = closed.await;
                let _ = core.update(|cx| close_exited(cx, b, job));
            })
        });
    } else {
        cx.editor().kill_buffer(b);
    }
}

fn has_exited(k: &KeyCtx<'_>) -> bool {
    manager::entry(k.editor(), k.buffer()).is_some_and(|e| e.exit.is_some())
}

/// The async shell uses its mode's `window.quit_and_kill`.
fn quits_terminal(k: &KeyCtx<'_>) -> bool {
    manager::entry(k.editor(), k.buffer()).is_some_and(|e| e.spec.kind != TermKind::AsyncShell)
}

fn quit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let b = inv.buffer;
    match state::of(cx.editor(), b) {
        Some(TermState::Exited) => {
            cx.editor().kill_buffer(b);
            Ok(())
        }
        Some(_) => state::set(cx, b, TermState::Char),
        None => Err(manager::not_terminal()),
    }
}

fn restart(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let b = inv.buffer;
    let entry = manager::entry(cx.editor(), b).ok_or_else(manager::not_terminal)?;
    if entry.exit.is_none() {
        return Err(CmdError::user("The terminal's process is still running"));
    }
    let spec = entry.spec.clone();
    let launch = entry.launch.clone();
    manager::start(cx, b, spec, launch, Some(inv.view), manager::Restored::default())
}

/// The PTY can record an exit before the core receives the event.
pub(crate) fn program_running(entry: &manager::Entry) -> bool {
    entry.exit.is_none() && !entry.shared.exited()
}

fn running(ed: &Editor) -> Vec<(JobId, String)> {
    manager::buffers(ed)
        .iter()
        .copied()
        .filter_map(|b| Some((b, manager::entry(ed, b).filter(|e| program_running(e))?)))
        .map(|(b, entry)| (entry.shared.job(), manager::buffer_label(ed, b).to_string()))
        .collect()
}

pub(crate) fn quit_question(programs: &[String]) -> String {
    let count = programs.len();
    let terminals = if count == 1 {
        "terminal has a running process"
    } else {
        "terminals have running processes"
    };
    format!("{count} {terminals} ({}); kill and exit? ", programs.join(", "))
}

/// Consent covers only jobs running when the prompt appeared.
struct ExitQuery;

impl ExitQuery {
    async fn ask(core: AsyncCx, cancel: CancelToken) -> Result<Value, ScriptError> {
        let mut accepted = Vec::new();
        loop {
            let (jobs, names): (Vec<_>, Vec<_>) = core
                .read(|r| running(r.editor()))
                .map_err(|_| ScriptError::Cancelled)?
                .into_iter()
                .unzip();
            if jobs.iter().all(|job| accepted.contains(job)) {
                return Ok(Value::Bool(true));
            }
            let asker = Asker::for_task(&core, cancel.clone())
                .map_err(|_| ScriptError::Cancelled)?
                .ok_or(ScriptError::Cancelled)?;
            let spec = ArgSpec::YesNo {
                prompt: Arc::from(quit_question(&names)),
            };
            let reply = answer(&core, prompt::ask(&core, asker, &spec, None).await)?;
            if !matches!(reply, Value::Bool(true)) {
                return Ok(reply);
            }
            accepted = jobs;
        }
    }
}

impl ScriptFn for ExitQuery {
    fn call(&self, core: &AsyncCx, _args: Vec<Value>) -> Result<Value, ScriptError> {
        let quiet = core
            .read(|r| running(r.editor()).is_empty())
            .map_err(|_| ScriptError::Cancelled)?;
        Ok(Value::Bool(quiet))
    }

    fn start(&self, core: &AsyncCx, _args: Vec<Value>, cancel: CancelToken) -> ScriptTask {
        Box::pin(ExitQuery::ask(core.clone(), cancel))
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc::of(Location::caller())
    }
}

pub enum RunningCommand {
    Program(String),
    /// Only the terminal's name is known. SSH cannot inspect the remote foreground job.
    Possible(Arc<str>),
}

/// A live shell still needs confirmation if the foreground check fails.
pub async fn running_command(
    core: &AsyncCx,
    b: BufferId,
) -> Result<Option<(JobId, RunningCommand)>, ScriptError> {
    let Some((kind, job)) = core
        .read(|r| {
            let entry = manager::entry(r.editor(), b)?;
            program_running(entry).then(|| (entry.spec.program_kind(), entry.shared.job()))
        })
        .map_err(|_| ScriptError::Cancelled)?
    else {
        return Ok(None);
    };
    if let TermKind::Agent(manifest) = kind {
        return Ok(Some((job, RunningCommand::Program(manifest.to_string()))));
    }
    let foreground = api::foreground_activity(core, b).await;
    core.read(|r| {
        let ed = r.editor();
        let Some(entry) = manager::entry(ed, b).filter(|e| program_running(e)) else {
            return Ok(None);
        };
        if entry.shared.job() != job {
            return Err(ScriptError::Cancelled);
        }
        let fallback = entry
            .spec
            .argv
            .first()
            .filter(|_| kind != TermKind::Shell)
            .map(|p| manager::program_name(p));
        let shared = &entry.shared;
        let ssh_shell = (kind == TermKind::Shell
            && used_ssh_shell(
                &entry.launch.cwd,
                shared.typed_at(),
                shared.has_unconfirmed_input(),
            ))
        .then(|| manager::buffer_label(ed, b));
        let command = checked_command(foreground, fallback, ssh_shell);
        Ok(command.map(|command| (job, command)))
    })
    .map_err(|_| ScriptError::Cancelled)?
}

/// A send can start work without making this the most recently typed-in terminal.
fn used_ssh_shell(dir: &Path, typed: u64, unconfirmed_input: bool) -> bool {
    (typed != 0 || unconfirmed_input) && starts_with_ssh(dir)
}

/// The first hop distinguishes SSH (including jumps and wrappers) from local programs like WSL.
fn starts_with_ssh(dir: &Path) -> bool {
    RemoteName::parse(dir)
        .and_then(|name| ssh::method(name.hops().first()?.method()))
        .is_some_and(|method| matches!(method.reach, Reach::Ssh))
}

fn checked_command(
    foreground: Result<ShellActivity, CmdError>,
    fallback: Option<String>,
    ssh_shell: Option<Arc<str>>,
) -> Option<RunningCommand> {
    let program = match (foreground, ssh_shell) {
        (
            Ok(
                ShellActivity::Busy(program)
                | ShellActivity::Replacement(program)
                | ShellActivity::InferredChild(program)
                | ShellActivity::Unconfirmed(Some(program)),
            ),
            _,
        ) => program,
        (Ok(ShellActivity::Unconfirmed(None)), Some(name)) => {
            return Some(RunningCommand::Possible(name));
        }
        (Ok(ShellActivity::AtPrompt | ShellActivity::Unconfirmed(None)), _) => fallback?,
        (Ok(ShellActivity::Unavailable) | Err(_), _) => fallback.unwrap_or_else(|| "a command".to_owned()),
    };
    Some(RunningCommand::Program(program))
}

fn kill_question(name: &str, command: &RunningCommand) -> String {
    match command {
        RunningCommand::Program(program) => format!("Terminal {name} is running {program}; kill it? "),
        RunningCommand::Possible(_) => format!("Terminal {name} may be running a command. Kill it? "),
    }
}

tokio::task_local! {
    static ASKED_TO_KILL: Cell<Option<BufferId>>;
}

/// Run the usual veto hooks and ask once even for an idle, exited or saved terminal.
pub async fn confirm_kill(core: &AsyncCx, asker: Asker, buffer: BufferId) -> Result<bool, CmdError> {
    ASKED_TO_KILL
        .scope(Cell::new(None), async {
            if event::query(core, EventKind::BufferKillQuery, Some(buffer), vec![])
                .await
                .is_err()
            {
                return Ok(false);
            }
            if ASKED_TO_KILL.with(Cell::get) == Some(buffer) {
                return Ok(true);
            }
            let reply =
                prompt::ask_about_buffer(core, asker, buffer, |name| format!("Kill terminal {name}? "))
                    .await?;
            Ok(reply == ArgValue::Bool(true))
        })
        .await
}

struct KillQuery;

impl KillQuery {
    async fn ask(core: AsyncCx, b: BufferId, cancel: CancelToken) -> Result<Value, ScriptError> {
        let Some((job, command)) = running_command(&core, b).await? else {
            return Ok(Value::Bool(true));
        };
        let agent = core
            .read(|r| {
                manager::entry(r.editor(), b).is_some_and(|e| matches!(e.spec.kind, TermKind::Agent(_)))
            })
            .map_err(|_| ScriptError::Cancelled)?;
        let asker = Asker::for_task(&core, cancel)
            .map_err(|_| ScriptError::Cancelled)?
            .ok_or(ScriptError::Cancelled)?;
        let reply = answer(
            &core,
            prompt::ask_about_buffer(&core, asker, b, move |name| {
                if agent {
                    format!("Kill agent {name}? ")
                } else {
                    kill_question(name, &command)
                }
            })
            .await,
        )?;
        if matches!(reply, Value::Bool(true))
            && !core
                .read(|r| manager::entry(r.editor(), b).is_some_and(|e| e.shared.job() == job))
                .map_err(|_| ScriptError::Cancelled)?
        {
            return Ok(Value::Bool(false));
        }
        let _ = ASKED_TO_KILL.try_with(|asked| asked.set(Some(b)));
        Ok(reply)
    }
}

fn answer(core: &AsyncCx, asked: Result<ArgValue, CmdError>) -> Result<Value, ScriptError> {
    match asked {
        Ok(ArgValue::Bool(yes)) => Ok(Value::Bool(yes)),
        Ok(_) => Ok(Value::Bool(false)),
        Err(CmdError::Quit) => Err(CmdError::Quit.into_script(core.interrupt_key())),
        Err(_) => Err(ScriptError::Cancelled),
    }
}

impl ScriptFn for KillQuery {
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
        // Without a prompt, only a terminal whose program ended may go.
        let ended = core
            .read(|r| {
                args.first()
                    .and_then(Value::as_buffer)
                    .and_then(|b| manager::entry(r.editor(), b))
                    .is_none_or(|entry| !program_running(entry))
            })
            .map_err(|_| ScriptError::Cancelled)?;
        Ok(Value::Bool(ended))
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, cancel: CancelToken) -> ScriptTask {
        let core = core.clone();
        Box::pin(async move {
            match args.first().and_then(Value::as_buffer) {
                Some(b) => KillQuery::ask(core, b, cancel).await,
                None => Ok(Value::Bool(true)),
            }
        })
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc::of(Location::caller())
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::at(
        StaticPlace::States(&[state::COPY_MAP]),
        "terminal.quit",
        "In a terminal's copy state (`terminal.copy_mode`): kill an exited terminal's buffer; in a running \
         terminal, go back to char state.",
        Handler::Sync(quit),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&[state::COPY_MAP]),
        "terminal.restart",
        "In a terminal's copy state (`terminal.copy_mode`): run an exited terminal's program again, in the \
         same directory.",
        Handler::Sync(restart),
    ))?;
    map::define_predicate(reg, "terminal.quits", Predicate::Key(quits_terminal))?;
    map::define_predicate(reg, "terminal.exited", Predicate::Key(has_exited))?;
    let owner = reg.unit();
    subscribe_with(
        reg,
        Subscription {
            id: SubId::default(),
            kind: EventKind::ExitQuery,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: true,
            callback: Callback::Script(Rc::new(ExitQuery)),
            owner,
        },
        SubOptions::default(),
    );
    subscribe_with(
        reg,
        Subscription {
            id: SubId::default(),
            kind: EventKind::BufferKillQuery,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: true,
            callback: Callback::Script(Rc::new(KillQuery)),
            owner,
        },
        SubOptions {
            kinds: Some(BufferKinds::TERMINAL),
            about: None,
        },
    );
    // Last, so that the exit's other subscribers still find the terminal.
    subscribe_with(
        reg,
        Subscription {
            id: SubId::default(),
            kind: EventKind::Feature(Arc::from("terminal.exited")),
            priority: i16::MIN,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(close)),
            owner,
        },
        SubOptions {
            kinds: Some(BufferKinds::TERMINAL),
            about: None,
        },
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ssh_disconnect_keeps_shell_and_agent_output() {
        ssh::register_method(ned_platform::remote::wsl::METHOD);
        let remote = Path::new("/ssh:gate|ssh:host:/work");
        for kind in [TermKind::Shell, TermKind::Agent("claude".into())] {
            assert!(!closes_on_exit(&kind, remote, ExitStatus::Code(255)));
            assert!(closes_on_exit(&kind, remote, ExitStatus::Code(0)));
            assert!(closes_on_exit(&kind, remote, ExitStatus::Signal(9)));
            for dir in ["/work", "/wsl:Ubuntu:/work"] {
                assert!(closes_on_exit(&kind, Path::new(dir), ExitStatus::Code(255)));
            }
        }
    }

    #[test]
    fn killing_a_live_shell_with_no_foreground_answer_requires_confirmation() {
        assert!(checked_command(Ok(ShellActivity::AtPrompt), None, None).is_none());
        assert!(matches!(
            checked_command(Err(CmdError::Cancelled), None, None),
            Some(RunningCommand::Program(name)) if name == "a command"
        ));
    }

    #[test]
    fn stopping_a_shell_names_its_replacement_or_inferred_child() {
        for activity in [
            ShellActivity::Replacement("python".into()),
            ShellActivity::InferredChild("python".into()),
        ] {
            assert!(matches!(
                checked_command(Ok(activity), None, None),
                Some(RunningCommand::Program(name)) if name == "python"
            ));
        }
    }

    #[test]
    fn only_a_used_ssh_shell_needs_confirmation_without_prompt_marks() {
        ssh::register_method(ned_platform::remote::wsl::METHOD);
        let check = |activity, dir: &str, typed, sent| {
            let shell = used_ssh_shell(Path::new(dir), typed, sent).then(|| Arc::from("build"));
            checked_command(Ok(activity), None, shell)
        };
        let ssh = "/ssh:host:/work";
        let unknown = || ShellActivity::Unconfirmed(None);
        assert!(check(unknown(), "/work", 1, true).is_none());
        assert!(check(unknown(), "/wsl:Ubuntu:/work", 1, true).is_none());
        assert!(check(unknown(), ssh, 0, false).is_none());
        assert!(check(ShellActivity::AtPrompt, ssh, 1, true).is_none());
        for (typed, sent) in [(1, false), (0, true)] {
            assert!(matches!(
                check(unknown(), ssh, typed, sent),
                Some(RunningCommand::Possible(name)) if &*name == "build"
            ));
        }
    }
}
