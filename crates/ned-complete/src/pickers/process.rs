// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Process, executable and environment pickers.
//! On Windows, End posts `WM_CLOSE` like `taskkill` without `/F`.
//! Console control events would reach every process on the console and require ned to leave its own.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::Prio;
use ned_core::command::{Args, CmdResult, Invocation, look_up};
use ned_core::kill::{KillEntry, kill_new};
use ned_core::prompt::Asker;
use ned_core::redisplay::modeline::{Activity, set_activity};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Editor};
use ned_platform::RUNNING_ON_WINDOWS;
use ned_platform::fs::{FileKind, Vfs};
use ned_platform::proc::{ProcessEntry, WindowsProcessAction};
use ned_proc::{Capture, ChildContext, JobError, JobIo, JobSpec, KillPolicy, Owner, Session};
use ned_text::SelectionSet;

use super::command;
use crate::environment::shown_value;
use crate::session::{self, Choice, SessionSpec, SortOrder};
use crate::source::fixed::StaticSource;
use crate::source::process::{ProcessCommand, ProcessSource};
use crate::source::{Candidate, Category, Source, SourceRequest};

pub(crate) const PROCESSES: &str = "processes";

/// Avoid `comm` because Linux program names can contain spaces, making the column boundary ambiguous.
const PS_ARGS: [&str; 3] = ["-e", "-o", "pid=,user=,args="];

fn process_row(line: &str, _req: &SourceRequest) -> Option<Candidate> {
    row(line)
}

fn row(line: &str) -> Option<Candidate> {
    let mut words = line.split_whitespace();
    let pid: u32 = words.next()?.parse().ok()?;
    let user = words.next()?;
    let args: Vec<&str> = words.collect();
    let program = args.first()?;
    Some(columns(pid, user, program, &args.join(" ")))
}

/// Keep the PID first on both platforms. `pid_of` reads it from the selected row.
fn columns(pid: u32, user: &str, program: &str, args: &str) -> Candidate {
    Candidate::new(format!("{pid:>7} {user:<10} {program:<40} {args}"))
}

fn windows_row(entry: &ProcessEntry) -> Candidate {
    let args = entry
        .command_line
        .as_deref()
        .unwrap_or("")
        .replace(['\r', '\n', '\t'], " ");
    columns(
        entry.pid,
        entry.user.as_deref().unwrap_or(""),
        &entry.image,
        &args,
    )
}

/// On Unix, PID zero would signal a whole group.
fn pid_of(row: &str) -> Result<u32, CmdError> {
    let pid = row
        .split_whitespace()
        .next()
        .and_then(|word| word.parse().ok())
        .ok_or_else(|| CmdError::user("No process id on that row"))?;
    if pid == std::process::id() {
        return Err(CmdError::user(format!(
            "Refusing to end ned's own process ({pid})"
        )));
    }
    if pid == 0 {
        return Err(CmdError::user("Cannot end process 0"));
    }
    Ok(pid)
}

fn job(program: OsString, args: Vec<OsString>, inv: &Invocation) -> JobSpec {
    JobSpec {
        label: program.to_string_lossy().into_owned(),
        program,
        args,
        cwd: PathBuf::from("/"),
        context: ChildContext::Job,
        extra_env: Vec::new(),
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Discard,
            stderr: Capture::Collect { limit: 4096 },
        },
        input: None,
        session: Session::Group,
        owner: Owner::Feature("process"),
        kill: KillPolicy::immediate(),
        cancel: inv.cancel.clone(),
        query_on_exit: false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Signal(&'static str),
    Windows(WindowsProcessAction),
}

impl Action {
    fn for_command(hard: bool) -> Self {
        match (RUNNING_ON_WINDOWS, hard) {
            (false, false) => Self::Signal("TERM"),
            (false, true) => Self::Signal("KILL"),
            (true, false) => Self::Windows(WindowsProcessAction::End),
            (true, true) => Self::Windows(WindowsProcessAction::Kill),
        }
    }

    fn prompt(self) -> String {
        match self {
            Self::Signal(signal) => format!("Kill ({signal}): "),
            Self::Windows(WindowsProcessAction::End) => "End: ".into(),
            Self::Windows(WindowsProcessAction::Kill) => "Kill: ".into(),
        }
    }
}

fn ps_command() -> ProcessCommand {
    // Both ps and kill must run on the local host, even from a remote buffer.
    ProcessCommand {
        program: OsString::from("ps"),
        args: PS_ARGS.iter().map(OsString::from).collect(),
        cwd: PathBuf::from("/"),
    }
}

fn ps_source() -> Rc<dyn Source> {
    let command = Rc::new(|_: &SourceRequest| Some(ps_command()));
    Rc::new(ProcessSource::new(
        PROCESSES,
        Category::Text,
        command,
        process_row,
        false,
    ))
}

fn windows_error(err: &io::Error) -> String {
    if err.kind() == io::ErrorKind::PermissionDenied {
        "Access denied. Run ned from an administrator terminal.".to_owned()
    } else {
        err.to_string()
            .lines()
            .next()
            .unwrap_or("Windows process error")
            .to_owned()
    }
}

/// Collect the snapshot before opening the prompt, so filtering starts with the complete list.
async fn windows_source(
    core: &AsyncCx,
    inv: &Invocation,
) -> Result<(Rc<dyn Source>, HashMap<u32, u64>), CmdError> {
    let inspector = Arc::clone(&core.services().inspector);
    core.update(|cx| {
        let ed = cx.editor();
        ed.message(r"Listing processes (\[keyboard.quit_dwim] to cancel)");
        set_activity(
            ed,
            "process.list",
            Some(Activity {
                text: "Listing processes".into(),
                running: true,
                failed: false,
                command: None,
            }),
        );
    })?;
    let listed = core
        .services()
        .cpu
        .run(Prio::Io, inv.cancel.clone(), move |cancel| {
            let mut rows = Vec::new();
            let mut starts = HashMap::new();
            inspector.visit_processes(&mut |entry| {
                if let Some(start) = entry.start {
                    starts.insert(entry.pid, start);
                }
                rows.push(windows_row(&entry));
                !cancel.is_cancelled()
            })?;
            Ok::<_, io::Error>((rows, starts))
        })
        .await;
    core.update(|cx| set_activity(cx.editor(), "process.list", None))?;
    inv.cancel.check()?;
    let (rows, starts) =
        listed?.map_err(|err| CmdError::user(format!("Process list: {}", windows_error(&err))))?;
    Ok((
        Rc::new(StaticSource::new(PROCESSES, Category::Text, rows)),
        starts,
    ))
}

async fn kill_process(core: AsyncCx, inv: Invocation, action: Action) -> CmdResult {
    let (source, starts) = match action {
        Action::Windows(_) => windows_source(&core, &inv).await?,
        Action::Signal(_) => (ps_source(), HashMap::new()),
    };
    let spec = SessionSpec {
        require_match: true,
        sort: SortOrder::Store,
        ..SessionSpec::new(action.prompt(), source)
    };
    let Choice::Candidate(chosen) = session::pick(&core, Asker::of(&inv), spec).await? else {
        return Ok(());
    };
    let pid = pid_of(&chosen.text)?;
    match action {
        Action::Signal(signal) => signal_process(&core, &inv, pid, signal).await,
        Action::Windows(action) => {
            core.services()
                .cpu
                .run(Prio::Io, inv.cancel.clone(), move |_| {
                    action.send_to(pid, starts.get(&pid).copied())
                })
                .await?
                .map_err(|err| CmdError::user(format!("Process {pid}: {}", windows_error(&err))))?;
            let message = match action {
                WindowsProcessAction::End => format!("Asked process {pid} to close"),
                WindowsProcessAction::Kill => format!("Terminated process {pid}"),
            };
            core.update(|cx| cx.editor().message(message))?;
            Ok(())
        }
    }
}

async fn signal_process(core: &AsyncCx, inv: &Invocation, pid: u32, signal: &str) -> CmdResult {
    let args = vec![
        OsString::from(format!("-{signal}")),
        OsString::from(pid.to_string()),
    ];
    let program = core.services().jobs.program(OsStr::new("kill"));
    let finished = match core.services().jobs.run(job(program, args, inv)).await {
        Ok(finished) => finished,
        Err(JobError::Cancelled) => return Err(CmdError::Cancelled),
        Err(err) => {
            return Err(CmdError::user(format!(
                "kill: {}",
                err.to_string().lines().next().unwrap_or("command failed")
            )));
        }
    };
    let stderr = String::from_utf8_lossy(&finished.stderr);
    if let Some(said) = stderr.lines().map(str::trim).find(|line| !line.is_empty()) {
        return Err(CmdError::user(said));
    }
    if !finished.exit.success() {
        return Err(CmdError::user(format!(
            "Could not send {signal} to process {pid}"
        )));
    }
    core.update(|cx| cx.editor().message(format!("Sent {signal} to process {pid}")))?;
    Ok(())
}

fn kill_term(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(kill_process(core, inv, Action::for_command(false)))
}

fn kill_hard(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(kill_process(core, inv, Action::for_command(true)))
}

/// Deduplicate before sorting so the first directory on PATH wins.
fn first_of_each(dirs: Vec<(PathBuf, Vec<String>)>) -> Vec<(String, PathBuf)> {
    let mut seen = std::collections::HashSet::new();
    let mut found: Vec<(String, PathBuf)> = dirs
        .into_iter()
        .flat_map(|(dir, names)| names.into_iter().map(move |name| (name, dir.clone())))
        .filter(|(name, _)| seen.insert(name.clone()))
        .collect();
    found.sort();
    found
}

async fn programs(vfs: &dyn Vfs, path: &OsStr) -> Vec<(String, PathBuf)> {
    let mut dirs = Vec::new();
    for dir in std::env::split_paths(path) {
        let Ok(entries) = vfs.list_dir(&dir).await else {
            continue;
        };
        let links = entries
            .iter()
            .filter(|e| e.stat.kind == FileKind::Symlink)
            .map(|e| dir.join(&e.name))
            .collect();
        let mut targets = vfs.stat_many(links).await.into_iter();
        let names = entries
            .into_iter()
            .filter(|e| {
                if e.stat.kind == FileKind::Symlink {
                    targets
                        .next()
                        .flatten()
                        .as_ref()
                        .is_some_and(crate::inbuffer::shell::runnable)
                } else {
                    crate::inbuffer::shell::runnable(&e.stat)
                }
            })
            .filter_map(|e| e.name.into_string().ok())
            .collect();
        dirs.push((dir, names));
    }
    first_of_each(dirs)
}

/// For a symlink, the mouse range excludes ` -> target`.
fn point_at_file(ed: &mut Editor, view: ned_base::ViewId, buffer: ned_base::BufferId, name: &str) {
    ed.flush(buffer);
    let Some(b) = ed.buffers.get(buffer) else {
        return;
    };
    let text = b.text();
    let at = b.items.iter().find_map(|(_, range, item)| {
        let shown = item.mouse.as_ref()?;
        let start = range.start + shown.start;
        let end = range.start + shown.end;
        (end <= text.len() && text.slice(start..end).to_cow() == name).then_some(start)
    });
    if let (Some(at), Some(v)) = (at, ed.views.get_mut(view)) {
        v.sels = SelectionSet::new(at);
        ned_core::view::view::recenter(ed, view);
    }
}

/// Both lookups must reflect job overrides and omit variables scrubbed from child processes.
fn job_env(core: &AsyncCx) -> Vec<(OsString, OsString)> {
    let mut vars = core.services().env.build(ChildContext::Job, &[]);
    vars.sort();
    vars
}

fn executable(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let listing = async {
            let path = ned_platform::env::var(&job_env(&core), "PATH")
                .map(OsStr::to_owned)
                .ok_or_else(|| CmdError::user("No PATH to look in"))?;
            Ok(programs(&*core.services().vfs, &path).await)
        };
        let (listed, asker) = super::working(
            &core,
            &inv,
            ("lookup.executable", "PATH"),
            "Listing programs on PATH",
            look_up(&core, &inv, listing),
        )
        .await?;
        let candidates = listed
            .iter()
            .map(|(name, dir)| Candidate::new(name.as_str()).with_annotation(dir.display().to_string()))
            .collect();
        let spec = SessionSpec {
            require_match: true,
            ..SessionSpec::new(
                "Exe: ",
                Rc::new(StaticSource::new("executables", Category::Text, candidates)),
            )
        };
        let Choice::Candidate(chosen) = session::pick(&core, asker, spec).await? else {
            return Ok(());
        };
        let Some((name, dir)) = listed.iter().find(|(name, _)| **name == *chosen.text) else {
            return Ok(());
        };
        // The directory must be listed before point can move to the row.
        let dir_buffer = ned_core::files::visit::find(&core, inv.view, dir, &inv.cancel).await?;
        core.update(|cx| point_at_file(cx.editor(), inv.view, dir_buffer, name))?;
        Ok(())
    })
}

fn environment(core: &AsyncCx) -> Vec<(String, String)> {
    job_env(core)
        .into_iter()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

fn env(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let vars = environment(&core);
        let candidates = vars
            .iter()
            .map(|(name, value)| Candidate::new(name.as_str()).with_annotation(shown_value(name, value)))
            .collect();
        let spec = SessionSpec {
            require_match: true,
            ..SessionSpec::new(
                "Getenv: ",
                Rc::new(StaticSource::new("environment", Category::Text, candidates)),
            )
        };
        let Choice::Candidate(chosen) = session::pick(&core, Asker::of(&inv), spec).await? else {
            return Ok(());
        };
        let Some((name, value)) = vars.into_iter().find(|(name, _)| **name == *chosen.text) else {
            return Ok(());
        };
        core.update(|cx| {
            kill_new(cx, KillEntry::text(value.as_str()));
            cx.editor()
                .message(format!("{name}={}", shown_value(&name, &value)));
        })?;
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    command(
        reg,
        "process.kill",
        "Choose a process to end. On Unix send `SIGTERM`. On Windows ask its top-level windows to close.",
        kill_term,
    )?;
    command(
        reg,
        "process.kill_hard",
        "Choose a process to kill. On Unix send `SIGKILL`. On Windows terminate the process immediately.",
        kill_hard,
    )?;
    command(
        reg,
        "lookup.executable",
        "Choose a program on the `PATH` and show it in a directory listing, in the directory where it is found first.",
        executable,
    )?;
    command(
        reg,
        "lookup.env",
        "Choose a variable of the environment programs ned runs get, say its value and copy the value \
         to the kill ring.",
        env,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_individual_process_other_than_ned_can_be_selected() {
        let other = if std::process::id() == 42 { 43 } else { 42 };
        assert_eq!(pid_of(&format!("  {other} user program")).unwrap(), other);
        assert!(pid_of("0").is_err());
        assert!(
            pid_of(&std::process::id().to_string())
                .unwrap_err()
                .to_string()
                .contains("ned's own process")
        );
    }

    #[test]
    fn windows_rows_keep_image_names_and_quoted_arguments_in_their_columns() {
        let mut entry = ProcessEntry {
            pid: 42,
            parent: 7,
            user: None,
            start: None,
            cpu_time: None,
            image: "two words.exe".into(),
            command_line: Some("\"two words.exe\" \"a b\"\r\nnext".into()),
        };
        let row = windows_row(&entry);
        assert_eq!(&row.text[..19], "     42            ");
        assert_eq!(row.text[19..59].trim_end(), "two words.exe");
        assert_eq!(&row.text[60..], r#""two words.exe" "a b"  next"#);
        entry.user = Some("alice".into());
        assert_eq!(windows_row(&entry).text[8..18].trim_end(), "alice");
        entry.user = None;
        entry.command_line = None;
        assert_eq!(
            windows_row(&entry).text.trim_end(),
            "     42            two words.exe"
        );
    }
}
