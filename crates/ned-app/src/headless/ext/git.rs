// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Git scenarios use real processes and wall-clock waits. Isolate configuration, identities
//! and dates so fixtures produce the same commits on every machine.

use std::cell::RefCell;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use ned_base::{CancelToken, InterruptState};
use ned_core::Services;
use ned_core::redisplay::DisplayUpdate;
use ned_core::value::Value;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::{GitConfig, GitDeps, GitService, ProgramTrust, RepoHandle, RepoSnapshot, Scopes, WriteOp};
use ned_platform::watch::WatchHub;
use ned_proc::{
    Capture, ChildContext, Collector, EnvPolicy, ExitInfo, ExitStatus, Finished, JobHandle, JobIo, JobSpec,
    Jobs, KillPolicy, OutputStream, Owner, Session,
};
use tokio::sync::{Notify, Semaphore};

use super::{count, map, proc};
use crate::assemble::{ServiceContext, ServiceOverrides};
use crate::headless::harness::{FIXTURE_STEP, Harness, call_limit};
use crate::headless::isolation::Isolation;

fn testdata() -> Option<PathBuf> {
    Some(ned_platform::path::checkout_root()?.join("tests/data/git"))
}

/// The whole script has the scenario runner's default time limit, even if it keeps making progress.
const FIXTURE_LIMIT: Duration = Duration::from_secs(120);

/// Keep at most 1 MiB each of stdout and stderr.
const COLLECT: usize = 1 << 20;

/// Limit concurrent fixture setup across harnesses without throttling editor operations.
static FIXTURE_BUILDS: Semaphore = Semaphore::const_new(3);

thread_local! {
    static ENGINE: RefCell<Option<Engine>> = const { RefCell::new(None) };
    static FIXTURES: RefCell<usize> = const { RefCell::new(0) };
}

struct Engine {
    /// Keep this address unique across harnesses on the same thread.
    /// This `Arc` keeps the old state alive so the next harness
    /// cannot have its address.
    harness: Arc<InterruptState>,
    service: GitService,
    repos: Vec<RepoHandle>,
}

pub fn services() -> ServiceOverrides {
    ServiceOverrides {
        jobs: Some(Arc::new(|cx: &ServiceContext<'_>| {
            isolate(cx.env);
            Jobs::start(cx.rt.clone(), Arc::clone(cx.env)).unwrap_or_else(|err| {
                tracing::warn!(target: "ned_app", %err, "the git scenarios run without processes");
                Jobs::null()
            })
        })),
        watch: Some(Arc::new(|cx: &ServiceContext<'_>| {
            WatchHub::start(Arc::clone(cx.clock)).unwrap_or_else(|err| {
                tracing::warn!(target: "ned_app", %err, "the git scenarios run on the inert watch hub");
                WatchHub::inert()
            })
        })),
        ..ServiceOverrides::default()
    }
}

pub fn isolate(env: &EnvPolicy) {
    for (name, value) in isolation() {
        env.set_user_var(name, Some(value));
    }
}

pub fn isolation() -> [(&'static str, OsString); 8] {
    let config = testdata().map_or_else(
        || PathBuf::from(ned_platform::path::NULL_DEVICE),
        |dir| dir.join("gitconfig"),
    );
    [
        ("GIT_CONFIG_GLOBAL", config.into_os_string()),
        ("GIT_CONFIG_NOSYSTEM", "1".into()),
        ("GIT_AUTHOR_NAME", "Research Bot".into()),
        ("GIT_AUTHOR_EMAIL", "research@example.invalid".into()),
        ("GIT_COMMITTER_NAME", "Research Bot".into()),
        ("GIT_COMMITTER_EMAIL", "research@example.invalid".into()),
        ("GIT_AUTHOR_DATE", "2026-01-02T10:00:00+0900".into()),
        ("GIT_COMMITTER_DATE", "2026-01-02T10:00:00+0900".into()),
    ]
}

pub fn call(h: &mut Harness, call: &str, args: Vec<Value>) -> Result<Value, String> {
    // A wait must not spend its deadline on the first Git version check.
    if !matches!(call, "wait" | "wait_idle" | "busy") {
        engine(h)?;
    }
    match call {
        "fixture" => fixture(h, &args),
        "fixture_step" => {
            let (dir, argv) = git_args(&args)?;
            fixture_step(h, dir, &argv)?;
            Ok(Value::Nil)
        }
        "git" => {
            let (dir, argv) = git_args(&args)?;
            git(h, dir, &argv)
        }
        "open" => open(h, &args),
        "refresh" => with_repo(h, &args, |repo, _| {
            // A pending index.lock removal needs the watch debounce timer to fire
            // before Git can answer, even when the test requests an explicit refresh.
            let refresh = h.with_running_clock(repo.refreshed(Scopes::all()));
            let snapshot = block_on(h, refresh)?.map_err(|err| err.to_string())?;
            Ok(Value::Int(count(snapshot.generation.0)))
        }),
        "status" => with_repo(h, &args, |repo, _| {
            Ok(Value::from(collapsed(&repo.snapshot()).as_str()))
        }),
        "snapshot" => with_repo(h, &args, |repo, _| Ok(summary(&repo.snapshot()))),
        "stage" | "unstage" => with_repo(h, &args, |repo, rest| {
            let paths: Vec<RepoPath> = rest
                .iter()
                .filter_map(Value::as_str)
                .map(RepoPath::from)
                .collect();
            if paths.is_empty() || paths.len() != rest.len() {
                return Err(format!("{call} takes a repository and paths"));
            }
            let op = if call == "stage" {
                WriteOp::stage(&paths)
            } else {
                WriteOp::unstage(&paths, repo.snapshot().head.unborn)
            };
            // A contended lock must exhaust Git's retries before the fixture
            // returns. Otherwise a timed-out write could run after unlock.
            let outcome =
                block_on(h, h.with_running_clock(repo.write(op)))?.map_err(|err| err.to_string())?;
            Ok(Value::Int(count(outcome.write)))
        }),
        "wait_idle" => with_repo(h, &args, |repo, rest| {
            let limit = limit(rest.first());
            Ok(Value::Bool(super::poll_until(
                limit,
                Duration::from_millis(10),
                |left| idle_within(h, repo.is_idle(), left),
            )))
        }),
        "hold_display" => h.update(|cx| {
            let [Value::Bool(hold)] = args.as_slice() else {
                return Err("hold_display takes a boolean".into());
            };
            let ed = cx.editor();
            let view = ed.focused_frame().and_then(|f| ed.focused_view(f));
            let id = view
                .and_then(|v| ed.views.get(v))
                .ok_or("no focused view")?
                .buffer;
            let buffer = ed.buffers.get_mut(id).ok_or("no buffer")?;
            if *hold {
                let display = DisplayUpdate::current(buffer).unwrap_or_default();
                display.begin(buffer);
                buffer.ext.insert(display);
            } else {
                buffer.ext.remove::<DisplayUpdate>();
            }
            Ok(Value::Nil)
        }),
        "lock" | "unlock" => lock(&args, call == "lock"),
        "busy" => {
            // Advancing the manual clock could time out the write before we see it waiting.
            let limit = limit(args.first());
            Ok(Value::Bool(h.wait_for(waiting, limit).is_ok()))
        }
        "wait" => wait(h, limit(args.first())),
        _ => Err(super::unknown("git", call)),
    }
}

fn limit(arg: Option<&Value>) -> Duration {
    arg.and_then(Value::as_int)
        .and_then(|ms| u64::try_from(ms).ok())
        .map_or_else(call_limit, Duration::from_millis)
}

fn lock(args: &[Value], take: bool) -> Result<Value, String> {
    let [Value::Str(dir)] = args else {
        return Err("lock and unlock take a worktree".into());
    };
    let lock = Path::new(dir.as_ref()).join(".git/index.lock");
    let done = if take {
        std::fs::write(&lock, b"")
    } else {
        std::fs::remove_file(&lock)
    };
    done.map_err(|err| format!("{}: {err}", lock.display()))?;
    Ok(Value::Nil)
}

fn waiting(h: &Harness) -> bool {
    h.core()
        .read(|r| ned_git_ui::sections::waiting_for_lock(r.editor()))
        .unwrap_or(false)
}

fn idle_within(h: &Harness, idle: impl Future<Output = bool>, left: Duration) -> bool {
    h.services_runtime()
        .block_on(async { tokio::time::timeout(left, idle).await.unwrap_or(false) })
}

fn wait(h: &mut Harness, limit: Duration) -> Result<Value, String> {
    let service = editor_service(h)?;
    let mut calm = 0;
    Ok(Value::Bool(super::poll_until(
        limit,
        Duration::from_millis(5),
        |left| {
            let start = Instant::now();
            if h.settle_within(left).is_err() {
                return false;
            }
            let idle = service
                .repos()
                .iter()
                .all(|repo| idle_within(h, repo.is_idle(), left.saturating_sub(start.elapsed())));
            let settled = h
                .core()
                .read(|r| {
                    ned_git_ui::sections::settled(r.editor())
                        && ned_agents::review::buffer::checkpoints_idle(r.editor())
                })
                .unwrap_or(false);
            calm = if idle && settled { calm + 1 } else { 0 };
            calm == 2
        },
    )))
}

/// Wait for Git on the test thread, with the harness's service deadline.
pub fn block_on<T>(h: &Harness, f: impl Future<Output = T>) -> Result<T, String> {
    let limit = call_limit();
    h.services_runtime()
        .block_on(async { tokio::time::timeout(limit, f).await })
        .map_err(|_| format!("git did not answer within {limit:?}"))
}

fn fixture(h: &Harness, args: &[Value]) -> Result<Value, String> {
    let (name, clean) = match args {
        [Value::Str(name)] if name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') => {
            (name.as_ref(), false)
        }
        [Value::Str(name), Value::Str(mode)] if &**name == "demo" && &**mode == "clean" => ("demo", true),
        _ => return Err("fixture takes the name of a fixture".into()),
    };
    let script = testdata().map(|dir| dir.join("fixtures").join(format!("{name}.sh")));
    let Some(script) = script.filter(|path| path.is_file()) else {
        return Err(format!("no git fixture {name}"));
    };
    let n = FIXTURES.with_borrow_mut(|n| {
        *n += 1;
        *n
    });
    let dir = h.fixture().dir().join("git").join(format!("{name}-{n}"));
    let extra_env = proc::posix_path(h, ChildContext::Job);
    let mut argv = vec![posix(&script), posix(&dir), "--progress".into()];
    if clean {
        argv.push("--clean".into());
    }
    let mut spec = job_spec(
        ned_platform::test_tools::posix_sh(),
        argv,
        ChildContext::Job,
        extra_env,
        h.fixture().dir(),
    );
    // Let the shell reap the interrupted git writer before killing the group outright.
    spec.kill = KillPolicy::git_write();
    let _permit = fixture_slot(h)?;
    if name == "demo" && std::env::var_os("NED_TEST_GIT_DEMO").is_none() {
        run_demo(h, spec)
    } else {
        run_fixture(h, spec)
    }
    .map_err(|err| format!("fixture {name} {err}"))?;
    Ok(Value::from(dir.join(name).to_string_lossy().as_ref()))
}

/// Git for Windows' sh takes paths with `/` separators.
fn posix(path: &Path) -> OsString {
    OsString::from(path.to_string_lossy().replace('\\', "/"))
}

/// Only the first build holds the lock while Git prepares the shared history.
/// Each thread keeps the seed alive until it exits.
fn run_demo(h: &Harness, mut spec: JobSpec) -> Result<(), String> {
    static SHARED: parking_lot::Mutex<Weak<Isolation>> = parking_lot::Mutex::new(Weak::new());
    thread_local! {
        static SEED: RefCell<Option<Arc<Isolation>>> = const { RefCell::new(None) };
    }
    let mut shared = SHARED.lock();
    let seed = match shared.upgrade() {
        Some(seed) => {
            drop(shared);
            seed
        }
        None => {
            let seed = Arc::new(Isolation::new().map_err(|e| e.to_string())?);
            *shared = Arc::downgrade(&seed);
            seed
        }
    };
    spec.extra_env
        .push(("NED_TEST_GIT_DEMO".into(), Some(posix(&seed.root().join("demo")))));
    run_fixture(h, spec)?;
    SEED.set(Some(seed));
    Ok(())
}

fn run_fixture(h: &Harness, spec: JobSpec) -> Result<(), String> {
    let finished = run_job(h, spec)?;
    if finished.exit.success() {
        return Ok(());
    }
    Err(format!(
        "failed ({:?}):\n{}{}",
        finished.exit.status,
        String::from_utf8_lossy(&finished.stdout),
        String::from_utf8_lossy(&finished.stderr)
    ))
}

/// Only the shell fixture reports new steps on stdout. Output from an individual Git
/// command must never renew its own deadline.
fn run_job(h: &Harness, spec: JobSpec) -> Result<Finished, String> {
    let output = Collector::new(&spec.io);
    let progress = Arc::new(Notify::new());
    let sink = if spec.context == ChildContext::Git {
        output.sink()
    } else {
        let step = Arc::clone(&progress);
        output.observed(Box::new(move |stream, _| {
            if stream == OutputStream::Stdout {
                step.notify_one();
            }
        }))
    };
    let spawn = Instant::now();
    let job = h.core().services().jobs.spawn(spec, sink);
    let guard = job.terminate_on_drop();
    let exit = h
        .services_runtime()
        .block_on(wait_for_job(&job, &progress, spawn));
    guard.disarm();
    match exit {
        Ok(exit) => Ok(output.finish(exit)),
        Err(why) => {
            let finished = output.finish(ExitInfo::NOT_STARTED);
            Err(format!(
                "{why}:\n{}{}",
                String::from_utf8_lossy(&finished.stdout),
                String::from_utf8_lossy(&finished.stderr)
            ))
        }
    }
}

/// The supervisor measures exit from spawn, before the I/O thread drains the pipes and
/// delivers the result. Timeout reports distinguish those times even when termination ends the job.
async fn wait_for_job(job: &JobHandle, progress: &Notify, spawn: Instant) -> Result<ExitInfo, String> {
    let mut started = None;
    let done = fixture_exit(
        async {
            let pid = job.started().await?;
            started = Some((pid, spawn.elapsed()));
            Ok::<_, ned_proc::JobError>(job.exited().await)
        },
        progress,
        tokio::time::Instant::now() + FIXTURE_LIMIT,
    )
    .await;
    let why = match done {
        Ok(result) => return result.map_err(|err| err.to_string()),
        Err(reason) => reason,
    };
    let elapsed = spawn.elapsed();
    let (start, state) = match started {
        None => ("pending".to_owned(), "waiting for spawn"),
        Some((pid, at)) => {
            let state = if ned_platform::ipc::process_alive(pid) {
                "PID present"
            } else {
                "PID gone"
            };
            (format!("+{at:?}"), state)
        }
    };
    job.terminate();
    let (exit, delivered) = match tokio::time::timeout(call_limit(), job.exited()).await {
        Ok(info) => {
            let exit = if info.status == ExitStatus::NotStarted {
                "not started".to_owned()
            } else {
                format!("+{:?}", info.duration)
            };
            (exit, format!("+{:?}", spawn.elapsed()))
        }
        Err(_) => ("unknown".to_owned(), "pending".to_owned()),
    };
    Err(format!(
        "{why} ({state} at +{elapsed:?} before termination, spawn +0s -> started {start} -> exit {exit} -> delivered {delivered})"
    ))
}

async fn fixture_exit<T>(
    exit: impl Future<Output = T>,
    progress: &Notify,
    deadline: tokio::time::Instant,
) -> Result<T, String> {
    let total = tokio::time::sleep_until(deadline);
    tokio::pin!(exit, total);
    loop {
        // After a scheduling delay the timer and a queued notification can both be ready.
        // Observe completion first. Progress beats the idle timer, never the overall cap.
        tokio::select! {
            biased;
            result = &mut exit => return Ok(result),
            () = &mut total => return Err(format!("exceeded {FIXTURE_LIMIT:?}")),
            () = progress.notified() => {},
            () = tokio::time::sleep(FIXTURE_STEP) => return Err(format!("made no progress for {FIXTURE_STEP:?}")),
        }
    }
}

pub fn fixture_step(h: &Harness, dir: &Path, args: &[&str]) -> Result<(), String> {
    let finished = run_git(h, dir, args)?;
    if !finished.exit.success() {
        return Err(format!(
            "git {args:?} exited with {:?}: {}",
            finished.exit.status,
            String::from_utf8_lossy(&finished.stderr)
        ));
    }
    Ok(())
}

fn run_git(h: &Harness, dir: &Path, args: &[&str]) -> Result<Finished, String> {
    // A status poll must not take the index lock while the command under
    // test is updating it (for example, during stash cleanup).
    let mut argv: Vec<_> = args.iter().map(OsString::from).collect();
    if args.first() == Some(&"status") {
        argv.insert(0, "--no-optional-locks".into());
    }
    let spec = job_spec("git".into(), argv, ChildContext::Git, Vec::new(), dir);
    let _permit = fixture_slot(h)?;
    run_job(h, spec).map_err(|err| format!("git {args:?}: {err}"))
}

fn git_args(args: &[Value]) -> Result<(&Path, Vec<&str>), String> {
    let error = "expected a directory and Git arguments, as strings";
    let (dir, rest) = args.split_first().ok_or(error)?;
    let argv = rest
        .iter()
        .map(Value::as_str)
        .collect::<Option<_>>()
        .ok_or(error)?;
    Ok((Path::new(dir.as_str().ok_or(error)?), argv))
}

fn git(h: &Harness, dir: &Path, args: &[&str]) -> Result<Value, String> {
    let finished = run_git(h, dir, args)?;
    let code = match finished.exit.status {
        ExitStatus::Code(code) => Value::Int(i64::from(code)),
        ExitStatus::Signal(_) | ExitStatus::NotStarted => Value::Nil,
    };
    Ok(map([
        ("code", code),
        (
            "stdout",
            Value::from(String::from_utf8_lossy(&finished.stdout).as_ref()),
        ),
        (
            "stderr",
            Value::from(String::from_utf8_lossy(&finished.stderr).as_ref()),
        ),
    ]))
}

/// Time spent waiting for other fixtures must not count against this job's timeout.
fn fixture_slot(h: &Harness) -> Result<tokio::sync::SemaphorePermit<'static>, String> {
    h.services_runtime()
        .block_on(FIXTURE_BUILDS.acquire())
        .map_err(|err| err.to_string())
}

fn job_spec(
    program: OsString,
    args: Vec<OsString>,
    context: ChildContext,
    mut extra_env: Vec<(OsString, Option<OsString>)>,
    cwd: &Path,
) -> JobSpec {
    // Each init and clone needs hooks/ and info/, but copying the host's sample hooks
    // into every worktree, bare remote and submodule adds dozens of small writes.
    extra_env.push((
        "GIT_TEMPLATE_DIR".into(),
        Some(
            testdata()
                .map(|dir| dir.join("template").into_os_string())
                .unwrap_or_default(),
        ),
    ));
    JobSpec {
        label: format!("{} (git scenario)", program.to_string_lossy()),
        program,
        args,
        cwd: cwd.to_path_buf(),
        context,
        extra_env,
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Collect { limit: COLLECT },
            stderr: Capture::Collect { limit: COLLECT },
        },
        input: None,
        session: Session::Group,
        owner: Owner::Feature("git-scenario"),
        kill: KillPolicy::immediate(),
        cancel: CancelToken::detached(),
        query_on_exit: false,
    }
}

fn open(h: &Harness, args: &[Value]) -> Result<Value, String> {
    let [Value::Str(dir)] = args else {
        return Err("open takes a directory".into());
    };
    let service = engine(h)?;
    let repo = block_on(h, service.open(&PathBuf::from(dir.as_ref())))?.map_err(|err| err.to_string())?;
    let number = ENGINE.with_borrow_mut(|engine| {
        engine.as_mut().map_or(0, |engine| {
            engine.repos.push(repo);
            engine.repos.len()
        })
    });
    Ok(Value::Int(count(number as u64)))
}

fn engine(h: &Harness) -> Result<GitService, String> {
    let services = h.core().services();
    let current = ENGINE.with_borrow(|engine| {
        engine
            .as_ref()
            .filter(|current| Arc::ptr_eq(&current.harness, &services.interrupt))
            .map(|current| current.service.clone())
    });
    if let Some(service) = current {
        return Ok(service);
    }
    let service = editor_service(h)?;
    // Cache the Git version before opening a worktree. While `xcrun` starts Git on macOS,
    // `settle` can advance the manual clock past the input gate deadline and send keys
    // to the previous buffer.
    let _ = block_on(h, service.version());
    ENGINE.with_borrow_mut(|engine| {
        *engine = Some(Engine {
            harness: Arc::clone(&services.interrupt),
            service: service.clone(),
            repos: Vec::new(),
        });
    });
    Ok(service)
}

/// Share the status buffer's service so all worktrees use one refresh limit.
fn editor_service(h: &Harness) -> Result<GitService, String> {
    h.core()
        .update(|cx| {
            if let Some(service) = cx.editor().ext.get::<GitService>() {
                return service.clone();
            }
            let trust = ned_complete::git_trust::decisions(cx);
            let service = isolated(h.core().services(), trust);
            cx.editor().ext.insert(service.clone());
            service
        })
        .map_err(|err| err.to_string())
}

fn isolated(services: &Services, trust: Arc<dyn ProgramTrust>) -> GitService {
    let deps = GitDeps {
        rt: services.rt.clone(),
        cpu: services.cpu.clone(),
        jobs: services.jobs.clone(),
        watch: services.watch.clone(),
        clock: Arc::clone(&services.clock),
        trust,
    };
    let config = GitConfig {
        local_config_only: true,
        ..GitConfig::default()
    };
    GitService::new(deps, config)
}

fn with_repo(
    h: &Harness,
    args: &[Value],
    f: impl FnOnce(&RepoHandle, &[Value]) -> Result<Value, String>,
) -> Result<Value, String> {
    let (number, rest) = args.split_first().ok_or("the call takes a repository number")?;
    let harness = &h.core().services().interrupt;
    let repo = number
        .as_int()
        .and_then(|n| usize::try_from(n).ok())
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| {
            ENGINE.with_borrow(|engine| {
                engine
                    .as_ref()
                    .filter(|engine| Arc::ptr_eq(&engine.harness, harness))
                    .and_then(|engine| engine.repos.get(i).cloned())
            })
        })
        .ok_or("no such repository")?;
    f(&repo, rest)
}

fn collapsed(snapshot: &RepoSnapshot) -> String {
    let mut out = String::new();
    let refs = &snapshot.refs;
    let mut header = |label: &str, value: String| {
        let _ = writeln!(out, "{:<10}{value}", format!("{label}:"));
    };
    if let Some(head) = &refs.head {
        header("Head", format!("{} {}", head.name, head.subject));
    }
    if let Some(upstream) = &refs.upstream {
        let label = if snapshot.head.rebase { "Rebase" } else { "Merge" };
        header(label, format!("{} {}", upstream.name, upstream.subject));
    }
    if let Some(push) = &refs.push {
        header("Push", format!("{} {}", push.name, push.subject));
    }
    if let Some(tag) = &refs.tag {
        header("Tag", format!("{} ({})", tag.tag, tag.distance));
    }
    out.push('\n');
    let logs = &snapshot.logs;
    let sections = [
        ("Untracked files".to_owned(), snapshot.status.untracked().count()),
        ("Unstaged changes".to_owned(), snapshot.unstaged.files.len()),
        ("Staged changes".to_owned(), snapshot.staged.files.len()),
        ("Stashes".to_owned(), snapshot.stashes.len()),
        (
            format!("Unmerged into {}", logs.unmerged.target),
            logs.unmerged.entries.len(),
        ),
        ("Recent commits".to_owned(), logs.recent.entries.len()),
        (
            format!("Unpulled from {}", logs.unpulled.target),
            logs.unpulled.entries.len(),
        ),
    ];
    for (title, n) in sections {
        if n > 0 {
            let _ = writeln!(out, "{title} ({n})");
        }
    }
    out
}

fn summary(snapshot: &RepoSnapshot) -> Value {
    let size = |n: usize| Value::Int(count(n as u64));
    map([
        ("generation", Value::Int(count(snapshot.generation.0))),
        ("writes", Value::Int(count(snapshot.writes))),
        ("branch", snapshot.branch().map_or(Value::Nil, Value::from)),
        ("busy", Value::Bool(snapshot.busy)),
        ("untracked", size(snapshot.status.untracked().count())),
        ("unstaged", size(snapshot.unstaged.files.len())),
        ("staged", size(snapshot.staged.files.len())),
        ("stashes", size(snapshot.stashes.len())),
        (
            "error",
            snapshot
                .error
                .as_ref()
                .map_or(Value::Nil, |err| Value::from(err.to_string().as_str())),
        ),
    ])
}
