// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Process scenarios run real jobs in the project fixture. Waits use wall-clock time.

use std::ffi::OsString;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::CancelToken;
use ned_core::value::Value;
use ned_platform::proc::zombie_children;
use ned_platform::test_tools;
use ned_proc::{
    Capture, ChildContext, ExitInfo, ExitStatus, Finished, JobHandle, JobIo, JobSpec, KillPolicy,
    OutputBatch, OutputSink, Owner, PtyProfile, PtySize, Session,
};
use parking_lot::Mutex;

use super::{duration_from_ms, map, process_services};
use crate::assemble::ServiceOverrides;
use crate::headless::harness::{CELL, FIXTURE_STEP, Harness, call_limit};

const RUN_COLLECT: usize = 1 << 20;

const POLL: Duration = Duration::from_millis(5);

pub fn services() -> ServiceOverrides {
    process_services(|err| {
        tracing::warn!(target: "ned_app", %err, "the proc scenarios run without processes");
    })
}

pub fn call(h: &mut Harness, call: &str, args: Vec<Value>) -> Result<Value, String> {
    let jobs = &h.core().services().jobs;
    match call {
        "run" => run(h, &args, call_limit()),
        "fixture" => run(h, &args, FIXTURE_STEP),
        "pty" => pty(h, &args),
        "spawn" => spawn(h, &args),
        "write" => with_job(h, &args, |job, rest| {
            let text = rest
                .first()
                .and_then(Value::as_str)
                .ok_or("write takes a job and text")?;
            job.handle
                .write(text.to_owned().into())
                .map(|()| Value::Nil)
                .map_err(|err| err.to_string())
        }),
        "close_stdin" => with_job(h, &args, |job, _| {
            job.handle.close_stdin();
            Ok(Value::Nil)
        }),
        "resize" => with_job(h, &args, |job, rest| {
            let size = match rest {
                [cols, rows] => cells(cols, rows),
                _ => None,
            };
            job.handle
                .resize(size.ok_or("resize takes a job, columns and rows")?);
            Ok(Value::Nil)
        }),
        "output" => with_job(h, &args, |job, _| Ok(terminal_text(&job.terminal.lock().output))),
        "wait_output" => with_job(h, &args, |job, rest| {
            let (needle, limit) = match rest {
                [needle, ms] => (needle.as_str(), duration_from_ms(ms)),
                _ => (None, None),
            };
            let (Some(needle), Some(limit)) = (needle, limit) else {
                return Err("wait_output takes a job, text and milliseconds".into());
            };
            let shown = || {
                let output = String::from_utf8_lossy(&job.terminal.lock().output).into_owned();
                ned_platform::test_tools::pty_text(&output).contains(needle)
            };
            Ok(Value::Bool(wait_until(limit, shown)))
        }),
        "wait_exit" => with_job(h, &args, |job, rest| {
            let limit = rest
                .first()
                .and_then(duration_from_ms)
                .ok_or("wait_exit takes a job and milliseconds")?;
            let exit = h
                .services_runtime()
                .block_on(async { tokio::time::timeout(limit, job.handle.exited()).await });
            Ok(exit.map_or(Value::Nil, |exit| map(exit_fields(exit))))
        }),
        "terminate" => with_job(h, &args, |job, _| {
            job.handle.terminate();
            Ok(Value::Nil)
        }),
        "jobs" => Ok(Value::List(
            jobs.list()
                .into_iter()
                .map(|job| Value::Str(Arc::from(job.label)))
                .collect(),
        )),
        "crash_editor" => {
            let [Value::Str(scenario), Value::Str(root)] = &args[..] else {
                return Err("crash_editor takes a scenario and its project directory".into());
            };
            crash_editor(std::path::Path::new(&**scenario), std::path::Path::new(&**root))
                .map(|()| Value::Nil)
                .map_err(|err| err.to_string())
        }
        "zombies" => Ok(Value::Int(
            i64::try_from(zombie_children().len()).unwrap_or(i64::MAX),
        )),
        "opener_script" => {
            let [Value::Str(path)] = &args[..] else {
                return Err("opener_script takes the path of a fixture script".into());
            };
            let script = std::path::Path::new(path.as_ref());
            test_tools::set_mode(script, 0o755).map_err(|err| err.to_string())?;
            let program = test_tools::posix_script_program(script, h.fixture().dir());
            let name = ned_platform::url_opener();
            h.core().services().env.set_program(name, Some(program));
            Ok(Value::from(name))
        }
        "script" => {
            let [Value::Str(path), rest @ ..] = &args[..] else {
                return Err("script takes the path of a fixture script".into());
            };
            let script = std::path::Path::new(path.as_ref());
            let program = match rest {
                [] => {
                    test_tools::set_mode(script, 0o755).map_err(|err| err.to_string())?;
                    // Put the Windows .cmd wrapper here so PATH finds it under the script's name.
                    let dir = script.parent().unwrap_or(h.fixture().dir());
                    test_tools::posix_script_program(script, dir)
                }
                [Value::Str(order)] => {
                    let body = std::fs::read_to_string(script).map_err(|err| err.to_string())?;
                    let hook = match order.as_ref() {
                        "before_git" => test_tools::GitHook::Before(&body),
                        "after_git" => test_tools::GitHook::After(&body),
                        _ => return Err("expected before_git or after_git".into()),
                    };
                    test_tools::git_wrapper(script, hook)
                }
                _ => return Err("script takes a path and an optional Git hook order".into()),
            };
            let path = ned_platform::path::shown(std::path::Path::new(&program));
            Ok(Value::from(path.as_ref()))
        }
        "private" => {
            let [Value::Str(path)] = &args[..] else {
                return Err("private takes a path".into());
            };
            match test_tools::private_to_owner(std::path::Path::new(path.as_ref())) {
                Ok(Some(private)) => Ok(Value::Bool(private)),
                Ok(None) => Err("this system cannot tell who may read a file".into()),
                Err(err) => Err(format!("{path}: {err}")),
            }
        }
        "posix_shell" => {
            let env = &h.core().services().env;
            for (name, value) in test_tools::posix_shell_vars() {
                env.set_user_var(name, Some(value));
            }
            Ok(Value::Nil)
        }
        "wait_idle" => {
            let ms = args
                .first()
                .and_then(duration_from_ms)
                .ok_or("wait_idle takes milliseconds")?;
            Ok(Value::Bool(wait_until(ms, || jobs.list().is_empty())))
        }
        _ => Err(super::unknown("proc", call)),
    }
}

/// Keep the observer alive so its own job cannot mask a leak in the nested editor.
fn crash_editor(scenario: &std::path::Path, root: &std::path::Path) -> std::io::Result<()> {
    use std::io;
    use std::process::Command;

    let private = crate::headless::isolation::Isolation::new()?;
    let exe = std::env::current_exe()?;
    let name = format!("ned-editor{}", std::env::consts::EXE_SUFFIX);
    let editor = exe
        .ancestors()
        .skip(1)
        .take(2)
        .map(|dir| dir.join(&name))
        .find(|path| path.is_file())
        .ok_or_else(|| io::Error::other("ned-editor is not built"))?;
    let dirs = private.dirs();
    let mut command = Command::new(editor);
    command
        .arg("--test")
        .arg(scenario)
        .current_dir(private.root())
        .env("NED_APPNAME", dirs.app())
        .env("NED_CONFIG_DIR", dirs.config())
        .env("NED_STATE_DIR", dirs.state())
        .env("NED_DATA_DIR", dirs.data())
        .env("NED_CACHE_DIR", dirs.cache())
        .env("HOME", private.home())
        .env("USERPROFILE", private.home())
        .env("APPDATA", private.home().join("Roaming"))
        .env("LOCALAPPDATA", private.home().join("Local"));
    for var in ["TEMP", "TMP", "TMPDIR", "XDG_RUNTIME_DIR"] {
        command.env(var, dirs.runtime());
    }
    let mut child = ned_base::spawn_lock::spawn(&mut command)?;
    let pid = child.id();
    let snapshot = || test_tools::fixture_processes(root, pid);
    let inspector = ned_platform::proc::inspector();
    let began = Instant::now();
    let started = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(io::Error::other(format!("nested editor exited early: {status}")));
            }
            Err(err) => break Err(err),
            Ok(None) => {}
        }
        match snapshot() {
            Ok(processes)
                if processes
                    .iter()
                    .any(|(_, image)| image.eq_ignore_ascii_case("ping.exe")) =>
            {
                break Ok(processes
                    .into_iter()
                    .filter_map(|(pid, image)| inspector.start_token(pid).map(|token| (pid, token, image)))
                    .collect::<Vec<_>>());
            }
            Err(err) => break Err(err),
            _ if began.elapsed() > Duration::from_secs(30) => {
                break Err(io::Error::other("the terminal never started ping"));
            }
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    child.kill()?;
    child.wait()?;
    drop(child);
    let observed = started?;
    let ended = Instant::now();
    loop {
        let mut live = snapshot()?;
        for (pid, token, name) in &observed {
            if ned_platform::ipc::process_alive(*pid)
                && inspector.start_token(*pid) == Some(*token)
                && !live.iter().any(|(p, _)| p == pid)
            {
                live.push((*pid, name.clone()));
            }
        }
        if live.is_empty() {
            return Ok(());
        }
        if ended.elapsed() > Duration::from_secs(5) {
            return Err(io::Error::other(format!(
                "processes survived editor {pid}: {live:?}"
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn run(h: &Harness, args: &[Value], limit: Duration) -> Result<Value, String> {
    let argv = argv(args).ok_or("expected a program and its arguments, as strings")?;
    let io = JobIo::Pipes {
        stdin: false,
        stdout: Capture::Collect { limit: RUN_COLLECT },
        stderr: Capture::Collect { limit: RUN_COLLECT },
    };
    let finished = finish(h, spec(h, argv, io), limit)?;
    let mut fields = exit_fields(finished.exit);
    fields.extend([
        ("stdout", text(&finished.stdout)),
        ("stderr", text(&finished.stderr)),
        ("truncated", Value::Bool(finished.truncated)),
    ]);
    Ok(map(fields))
}

fn pty(h: &Harness, args: &[Value]) -> Result<Value, String> {
    let (argv, io) = terminal_job(args)?;
    let finished = finish(h, spec(h, argv, io), call_limit())?;
    let mut fields = exit_fields(finished.exit);
    fields.extend([
        ("output", terminal_text(&finished.stdout)),
        ("truncated", Value::Bool(finished.truncated)),
    ]);
    Ok(map(fields))
}

fn spawn(h: &mut Harness, args: &[Value]) -> Result<Value, String> {
    let (argv, io) = terminal_job(args)?;
    let terminal = Arc::new(Mutex::new(Terminal::default()));
    let spec = spec(h, argv, io);
    let cancel = spec.cancel.clone();
    let handle = h
        .core()
        .services()
        .jobs
        .spawn(spec, Box::new(TerminalSink(Arc::clone(&terminal))));
    register(h, Spawned { handle, terminal }, &cancel, call_limit())
}

fn register(h: &mut Harness, job: Spawned, cancel: &CancelToken, limit: Duration) -> Result<Value, String> {
    let guard = job.handle.terminate_on_drop();
    h.services_runtime()
        .block_on(async { tokio::time::timeout(limit, job.handle.started()).await })
        .map_err(|_| {
            // A queued supervisor checks cancellation before it starts a local process.
            // Its kill channel alone is read only once the process runs.
            cancel.cancel();
            format!("the job did not start within {limit:?}")
        })?
        .map_err(|err| err.to_string())?;
    h.spawned.push(job);
    guard.disarm();
    let number = h.spawned.len();
    Ok(Value::Int(i64::try_from(number).unwrap_or(i64::MAX)))
}

fn finish(h: &Harness, spec: JobSpec, limit: Duration) -> Result<Finished, String> {
    let job = h.core().services().jobs.run(spec);
    h.services_runtime()
        .block_on(async { tokio::time::timeout(limit, job).await })
        .map_err(|_| format!("the job did not end within {limit:?}"))?
        .map_err(|err| err.to_string())
}

fn spec(h: &Harness, argv: Vec<OsString>, io: JobIo) -> JobSpec {
    let label = argv
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let (session, kill) = match io {
        JobIo::Pipes { .. } => (Session::Group, KillPolicy::immediate()),
        JobIo::Pty { .. } => (Session::New, KillPolicy::terminal()),
    };
    JobSpec {
        program: test_tools::posix_program(&argv[0]),
        args: argv[1..].to_vec(),
        cwd: h.fixture().dir().to_path_buf(),
        context: ChildContext::Job,
        extra_env: posix_path(h, ChildContext::Job),
        io,
        input: None,
        label,
        session,
        owner: Owner::Editor,
        kill,
        cancel: CancelToken::detached(),
        query_on_exit: false,
    }
}

/// A job's PATH replaces the policy's. Prepend Git for Windows' tools to the child's
/// effective PATH so the harness keeps user overrides and the helper directory.
pub(super) fn posix_path(h: &Harness, context: ChildContext) -> Vec<(OsString, Option<OsString>)> {
    if test_tools::posix_bin().is_none() {
        return Vec::new();
    }
    let env = h.core().services().env.build(context, &[]);
    let path = ned_platform::env::var(&env, "PATH").map(ToOwned::to_owned);
    test_tools::path_with_posix_bin(path)
        .map(|path| (OsString::from("PATH"), Some(path)))
        .into_iter()
        .collect()
}

fn terminal_job(args: &[Value]) -> Result<(Vec<OsString>, JobIo), String> {
    let (options, argv) = match args.split_last() {
        Some((Value::Map(options), argv)) => (Some(&**options), argv),
        _ => (None, args),
    };
    let argv =
        self::argv(argv).ok_or("a program and its arguments, as strings, then the terminal's options")?;
    let option = |key: &str| options.and_then(|options| options.get(key));
    let cols = option("cols").unwrap_or(&Value::Int(80));
    let rows = option("rows").unwrap_or(&Value::Int(24));
    let size = cells(cols, rows).ok_or("cols and rows are numbers of cells")?;
    let profile = match option("profile").map(Value::as_str) {
        None | Some(Some("dumb")) => PtyProfile::Dumb,
        Some(Some("xterm")) => PtyProfile::Xterm256,
        Some(_) => return Err("profile is \"dumb\" or \"xterm\"".into()),
    };
    Ok((argv, JobIo::Pty { size, profile }))
}

fn argv(args: &[Value]) -> Option<Vec<OsString>> {
    args.iter()
        .map(|arg| arg.as_str().map(OsString::from))
        .collect::<Option<Vec<_>>>()
        .filter(|argv| !argv.is_empty())
}

fn cells(cols: &Value, rows: &Value) -> Option<PtySize> {
    let count = |value: &Value| value.as_int().and_then(|n| u16::try_from(n).ok());
    Some(PtySize::of_cells(count(cols)?, count(rows)?, CELL.0, CELL.1))
}

fn with_job(
    h: &Harness,
    args: &[Value],
    f: impl FnOnce(&Spawned, &[Value]) -> Result<Value, String>,
) -> Result<Value, String> {
    let (number, rest) = args.split_first().ok_or("which job?")?;
    let job = number
        .as_int()
        .and_then(|n| usize::try_from(n).ok())
        .and_then(|n| n.checked_sub(1))
        .and_then(|index| h.spawned.get(index))
        .ok_or_else(|| format!("no job {number:?} was spawned"))?;
    f(job, rest)
}

fn exit_fields(exit: ExitInfo) -> Vec<(&'static str, Value)> {
    let (code, signal) = match exit.status {
        ExitStatus::Code(code) => (Value::Int(i64::from(code)), Value::Nil),
        ExitStatus::Signal(signal) => (Value::Nil, Value::Int(i64::from(signal))),
        ExitStatus::NotStarted => (Value::Nil, Value::Nil),
    };
    vec![("code", code), ("signal", signal)]
}

fn text(bytes: &[u8]) -> Value {
    Value::Str(Arc::from(String::from_utf8_lossy(bytes).as_ref()))
}

/// Strip escape sequences added by the Windows pseudoconsole.
fn terminal_text(bytes: &[u8]) -> Value {
    Value::Str(Arc::from(
        ned_platform::test_tools::pty_text(&String::from_utf8_lossy(bytes)).as_ref(),
    ))
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    super::poll_until(limit, POLL, |_| done())
}

pub(in crate::headless) struct Spawned {
    handle: JobHandle,
    terminal: Arc<Mutex<Terminal>>,
}

#[derive(Default)]
struct Terminal {
    output: Vec<u8>,
}

struct TerminalSink(Arc<Mutex<Terminal>>);

impl OutputSink for TerminalSink {
    fn batch(&mut self, batch: OutputBatch) {
        let mut terminal = self.0.lock();
        let room = RUN_COLLECT.saturating_sub(terminal.output.len());
        terminal
            .output
            .extend_from_slice(&batch.bytes[..room.min(batch.bytes.len())]);
    }

    fn exited(&mut self, _info: &ExitInfo) {}
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::headless::harness::{ClockMode, HarnessOpts};
    use crate::headless::isolation::runners_home;

    fn harness() -> Harness {
        Harness::new(HarnessOpts {
            clock: ClockMode::Real,
            services: services(),
            ..HarnessOpts::default()
        })
        .expect("the harness starts")
    }

    fn strings(args: &[&str]) -> Vec<Value> {
        args.iter().map(|a| Value::Str(Arc::from(*a))).collect()
    }

    #[test]
    fn a_failed_scenario_drains_its_terminal_jobs() {
        let mut h = harness();
        spawn(&mut h, &strings(&["cat"])).expect("a running terminal");
        let child = h.spawned[0].handle.clone();
        let jobs = h.core().services().jobs.clone();
        let failed = crate::headless::lua::run_on(h, "failure", "error('stop')", Default::default());
        assert!(failed.is_err());
        assert!(child.was_stopped());
        assert!(child.is_done());
        assert!(jobs.is_drained());
    }

    #[test]
    fn a_timed_out_spawn_cancels_the_queued_job() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let jobs = ned_proc::Jobs::start(rt.handle().clone(), Arc::default()).unwrap();
        let mut h = harness();
        let (argv, io) = terminal_job(&strings(&["/bin/sh", "-c", "exit 0"])).unwrap();
        let terminal = Arc::new(Mutex::new(Terminal::default()));
        let spec = spec(&h, argv, io);
        let cancel = spec.cancel.clone();
        let handle = jobs.spawn(spec, Box::new(TerminalSink(terminal.clone())));
        let job = Spawned {
            handle: handle.clone(),
            terminal,
        };
        assert!(register(&mut h, job, &cancel, Duration::ZERO).is_err());
        assert!(h.spawned.is_empty());
        assert!(matches!(
            rt.block_on(handle.started()),
            Err(ned_proc::JobError::Cancelled)
        ));
    }

    #[test]
    fn children_get_a_private_home_and_never_the_users_history() {
        if !ned_platform::test_tools::unix_only(
            "MSYS sh shows HOME in its own spelling (/c/…), and Windows has no passwd home to compare with.",
        ) {
            return;
        }
        let mut h = harness();
        let script =
            "echo \"$HOME\"; echo \"${HISTFILE-unset}\"; echo \"${ZDOTDIR-unset}\"; echo \"$XDG_DATA_HOME\"";
        let finished = call(&mut h, "run", strings(&["/bin/sh", "-c", script])).expect("runs");
        let Value::Map(fields) = finished else {
            panic!("expected process output");
        };
        let out = fields.get("stdout").and_then(Value::as_str).unwrap();
        let lines: Vec<&Path> = out.lines().map(Path::new).collect();
        assert_eq!(lines.len(), 4, "{out}");
        assert_eq!(lines[1], Path::new("unset"), "bash's history follows the home");
        assert_eq!(lines[2], Path::new("unset"));
        // Children inherit xtask's private home. Plain `cargo test` needs the harness's home.
        let own = std::env::var_os("HOME");
        if runners_home().is_none() {
            let home = h.isolation().home();
            assert_eq!(lines[0], home);
            assert_eq!(lines[3].parent(), home.parent(), "{out}");
            let identity = std::fs::read_to_string(home.join(".gitconfig")).expect("a git identity");
            assert!(identity.contains("email ="), "{identity}");
        } else {
            assert_eq!(Some(lines[0].as_os_str()), own.as_deref());
        }
    }
}
