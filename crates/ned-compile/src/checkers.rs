// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Command checkers supply diagnostics until a language server claims the buffer.
//! Background checks for the same project command share one process.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ned_base::{BufferId, CancelToken, ColumnUnit, Prio, SubId, TimerId, UnitId, Version};
use ned_core::command::args::cancellable;
use ned_core::diagnostics::map::{CLAIMED, RELEASED, publish};
use ned_core::diagnostics::{
    self, CheckerDef, CheckerDir, CheckerInput, DiagSource, DiagTags, Diagnostic, Severity, checkers,
    define_checker, is_command_checker,
};
use ned_core::event::bus::{Scope, SubOptions, Subscription, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::files::save::{DiskVersion, held_for_batch, take_batch_saves};
use ned_core::files::sync;
use ned_core::files::visit::VISITED;
use ned_core::option::opt;
use ned_core::project::ask::{self, Ready, Use};
use ned_core::project::config::{self, LOADED_EVENT, Table};
use ned_core::project::root::{belongs_to, cached_root, display_name, find_root, normalize};
use ned_core::project::trust;
use ned_core::redisplay::modeline::WorkerActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::languages::language_def;
use ned_core::{AsyncCx, Callback, CmdError, Cx, Editor, TaskScope, Value};
use ned_proc::output::shown::ShownText;
use ned_proc::spec::Capture;
use ned_proc::{ChildContext, Collector, JobError, JobIo, JobSpec, KillPolicy, Owner, Session, find_program};
use ned_search::locus::columns::{DISPLAY8, end_position, position, unit_for_command};
use ned_search::locus::{EndColumn, Locus, LocusParser, RuleSet};
use ned_text::Text;
use serde_json::Value as Json;
use tokio::sync::Notify;
use tokio_util::bytes::Bytes;

const IDLE: Duration = Duration::from_millis(750);

/// Shared jobs can block all later saves. Explicit checks have their own stop command.
const PROJECT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

const PROGRESS_LIMIT: usize = 400;

/// The collector and progress observer limit raw bytes. Replacing invalid UTF-8 can grow the text.
const OUTPUT_LIMIT: usize = 8 << 20;

ned_core::declare_options! {
    /// The program each command checker runs, by checker name. In place of the checker's own: a path (`~` is
    /// your home directory), or a name looked up in `PATH` (`env.path_prepend` included), given the checker's
    /// arguments. The built-in checkers are `c/c++-clang` (clang on C) and `c++-clang` (clang on C++; it runs
    /// the program of `c/c++-clang` unless it has its own), `sh-shellcheck` (shellcheck), `python-ruff`
    /// (ruff), `rust-clippy` (cargo) and `go-vet` (go); a checker of `ned.lsp.diagnostics.checker{…}` goes by
    /// the name it was given. A checker whose program is not installed is skipped, so naming one that is
    /// makes it the buffer's. A project's value applies to its buffers; a change applies to the checks
    /// started from then on.
    pub PROGRAMS: BTreeMap<Arc<str>, Arc<str>> = "lsp.checker_programs", default BTreeMap::new(),
        scopes GLOBAL | PROJECT,
        example BTreeMap::from([(Arc::from("c/c++-clang"), Arc::from("/opt/llvm/bin/clang"))]);
}

fn builtin(
    name: &str,
    languages: &[&str],
    command: &[&str],
    input: CheckerInput,
    dir: CheckerDir,
    problems: i32,
) -> CheckerDef {
    let (program, args) = command.split_first().map_or(("", &[][..]), |(p, a)| (*p, a));
    CheckerDef {
        name: Arc::from(name),
        languages: languages.iter().map(|l| Arc::from(*l)).collect(),
        program: Arc::from(program),
        args: args.iter().map(|a| Arc::from(*a)).collect(),
        input,
        dir,
        problem_exits: Some(Arc::from([problems])),
        owner: UnitId::default(),
    }
}

const CLIPPY: &str = "rust-clippy";

/// Clippy can run the project's build scripts, procedural macros and compiler wrapper.
fn runs_project_code(def: &CheckerDef) -> bool {
    &*def.name == CLIPPY
}

fn builtins() -> [CheckerDef; 6] {
    const CLANG: [&str; 5] = [
        "clang",
        "-fsyntax-only",
        "-fno-color-diagnostics",
        "-fno-caret-diagnostics",
        "-fno-diagnostics-fixit-info",
    ];
    let clang = |language: &'static str| {
        let mut command = CLANG.to_vec();
        command.extend(["-x", language, "-"]);
        command
    };
    [
        builtin(
            "c/c++-clang",
            &["c"],
            &clang("c"),
            CheckerInput::Stdin,
            CheckerDir::File,
            1,
        ),
        builtin(
            "c++-clang",
            &["cpp"],
            &clang("c++"),
            CheckerInput::Stdin,
            CheckerDir::File,
            1,
        ),
        builtin(
            "sh-shellcheck",
            &["bash"],
            &["shellcheck", "--format=gcc", "-"],
            CheckerInput::Stdin,
            CheckerDir::File,
            1,
        ),
        builtin(
            "python-ruff",
            &["python"],
            &[
                "ruff",
                "check",
                "--output-format=concise",
                "--stdin-filename",
                "{file}",
                "-",
            ],
            CheckerInput::Stdin,
            CheckerDir::File,
            1,
        ),
        builtin(
            CLIPPY,
            &["rust"],
            &["cargo", "clippy", "--quiet", "--message-format=short"],
            CheckerInput::File,
            CheckerDir::Root,
            101,
        ),
        builtin(
            "go-vet",
            &["go"],
            &["go", "vet", "."],
            CheckerInput::File,
            CheckerDir::File,
            1,
        ),
    ]
}

#[derive(Default)]
struct Runs {
    unit: UnitId,
    running: HashMap<BufferId, ActiveCheck>,
    /// Fingerprint the command and failure instead of retaining potentially large checker output.
    failures: HashMap<BufferId, u64>,
    projects: HashMap<ProjectCheck, ProjectRun>,
    requested: u64,
    /// Source of the last verified set for each checked buffer.
    verified: HashMap<BufferId, DiagSource>,
    activity: HashMap<BufferId, WorkerActivity>,
    /// `buffer.changed` subscription and idle timer for stdin checks.
    idle: HashMap<BufferId, IdleCheck>,
    deferred: HashMap<BufferId, Trigger>,
    /// Wait for a save, an explicit request or project trust.
    untrusted: HashSet<BufferId>,
    /// Projects whose warning has already appeared.
    told: HashSet<PathBuf>,
}

struct ActiveCheck {
    cancel: CancelToken,
    configuration: u64,
}

struct IdleCheck {
    sub: SubId,
    timer: Option<TimerId>,
    /// The most recent buffer version already submitted for checking.
    submitted: Version,
}

fn fingerprint(value: impl Hash) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

/// Wait for checker lookup across one save batch on one host so its files share a run.
#[derive(Default)]
struct Joins {
    pending: AtomicUsize,
    settled: Notify,
}

impl Joins {
    async fn settled(&self) {
        loop {
            let settled = self.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if self.pending.load(Ordering::SeqCst) == 0 {
                return;
            }
            settled.await;
        }
    }
}

struct Joining(Arc<Joins>);

impl Joining {
    fn new(joins: &Arc<Joins>) -> Self {
        joins.pending.fetch_add(1, Ordering::SeqCst);
        Joining(Arc::clone(joins))
    }
}

impl Drop for Joining {
    fn drop(&mut self) {
        if self.0.pending.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.settled.notify_waiters();
        }
    }
}

/// The working directory includes the SSH host or WSL distribution for a remote job.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ProjectCheck {
    cwd: PathBuf,
    program: Arc<str>,
    args: Arc<[Arc<str>]>,
    env: Vec<(OsString, OsString)>,
}

#[derive(Clone)]
struct Subscriber {
    target: Target,
    /// Paths in checker output use the host's spelling, without the editor's remote prefix.
    file: PathBuf,
    parse_dir: PathBuf,
    checker: CheckerDef,
    cancel: CancelToken,
    requested: u64,
}

struct ProjectRun {
    subscribers: HashMap<BufferId, Subscriber>,
    cancel: CancelToken,
}

impl Runs {
    /// Returns true to the single caller that will supervise this command until its queue is empty.
    fn subscribe(&mut self, key: &ProjectCheck, sub: Subscriber) -> bool {
        use std::collections::hash_map::Entry;
        let (run, first) = match self.projects.entry(key.clone()) {
            Entry::Occupied(entry) => (entry.into_mut(), false),
            Entry::Vacant(entry) => (
                entry.insert(ProjectRun {
                    subscribers: HashMap::new(),
                    cancel: CancelToken::detached(),
                }),
                true,
            ),
        };
        run.subscribers.insert(sub.target.buffer, sub);
        first
    }

    /// A save during the run makes its output stale for the whole project.
    fn completed(&mut self, key: &ProjectCheck, launched: u64) -> Option<Vec<Subscriber>> {
        let run = self.projects.get_mut(key)?;
        run.subscribers.retain(|_, s| !s.cancel.is_cancelled());
        if run.subscribers.values().any(|s| s.requested > launched) {
            return None;
        }
        self.projects
            .remove(key)
            .map(|r| r.subscribers.into_values().collect())
    }
}

fn column_unit(program: &str) -> ColumnUnit {
    let name = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    unit_for_command(name).unwrap_or(match name {
        "ruff" => ColumnUnit::Char,
        _ => DISPLAY8,
    })
}

#[derive(Clone, Debug)]
struct Target {
    buffer: BufferId,
    path: PathBuf,
    dir: PathBuf,
    version: Version,
    text: Text,
    env: Vec<(OsString, Option<OsString>)>,
}

/// File checkers read the saved text. Its version must still be in the buffer's change history.
fn file_snapshot(ed: &mut Editor, target: &Target) -> Option<(Version, Text)> {
    ed.flush(target.buffer);
    let buffer = ed.buffers.get(target.buffer)?;
    if buffer.file.as_ref()?.path != target.path {
        return None;
    }
    if !buffer.modified() {
        return Some((buffer.version(), buffer.text().clone()));
    }
    let sync = sync::state(ed, target.buffer)?;
    DiskVersion::synced(sync)?;
    let (version, text) = sync.saved_source(buffer)?;
    if buffer.changes().oldest()? > version {
        return None;
    }
    Some((version, text.clone()))
}

/// Mode settings take precedence over language settings.
fn keys(ed: &Editor, b: BufferId) -> Vec<Arc<str>> {
    let mode = ed
        .buffers
        .get(b)
        .and_then(|buffer| ed.reg.modes.get(buffer.major))
        .map(|m| Arc::clone(&m.name));
    let language = language_def(ed, b).map(|def| Arc::clone(&def.name));
    mode.into_iter().chain(language).collect()
}

fn project_checker(key: &str, entry: &Json, language: &Arc<str>) -> Option<CheckerDef> {
    let argv = config::argv(entry)?;
    let (program, args) = argv.split_first()?;
    let text = |name: &str| entry.get(name).and_then(Json::as_str);
    Some(CheckerDef {
        name: Arc::from(format!("[checker.{key}]")),
        languages: Arc::from([Arc::clone(language)]),
        program: Arc::from(*program),
        args: args.iter().map(|a| Arc::from(*a)).collect(),
        input: match text("input") {
            Some("file") => CheckerInput::File,
            _ => CheckerInput::Stdin,
        },
        dir: match text("dir") {
            Some("root") => CheckerDir::Root,
            _ => CheckerDir::File,
        },
        problem_exits: entry.get("problem_exits").and_then(Json::as_array).map(|codes| {
            codes
                .iter()
                .filter_map(|code| i32::try_from(code.as_i64()?).ok())
                .collect()
        }),
        owner: UnitId::default(),
    })
}

fn candidates(cx: &mut Cx<'_>, b: BufferId, why: Trigger) -> Option<(Vec<CheckerDef>, Target)> {
    let ed = cx.editor();
    if !opt(ed, diagnostics::ENABLE, b, Default::default()) || ed.diagnostics.claimed(b).is_some() {
        return None;
    }
    let buffer = ed.buffers.get(b)?;
    let path = buffer.file.as_ref()?.path.clone();
    let language = language_def(ed, b)?.name.clone();
    let dir = path
        .parent()
        .map_or_else(|| buffer.dir.clone(), Path::to_path_buf);
    let project = config::trusted(ed, &dir);
    let keys = keys(ed, b);
    let defs: Vec<CheckerDef> = match project.as_ref().and_then(|p| p.program(Table::Checker, &keys)) {
        Some((key, entry)) => project_checker(key, entry, &language).into_iter().collect(),
        None => {
            let programs = opt(ed, PROGRAMS, b, Default::default());
            checkers(ed)
                .iter()
                .filter(|def| def.checks(&language))
                .map(|def| match configured_program(&programs, &def.name) {
                    Some(program) => CheckerDef {
                        program: Arc::from(program),
                        ..def.clone()
                    },
                    None => def.clone(),
                })
                .collect()
        }
    };
    // A nested command can see the caller's edits before they have a version.
    // Leave that transaction alone if there is no checker to run.
    if why == Trigger::Requested && !defs.is_empty() {
        ned_core::edit::commit::commit_current(cx);
    }
    let ed = cx.editor();
    ed.flush(b);
    let buffer = ed.buffers.get(b)?;
    Some((
        defs,
        Target {
            buffer: b,
            path,
            dir,
            version: buffer.version(),
            text: buffer.text().clone(),
            env: project.map_or_else(Vec::new, |p| p.variables()),
        },
    ))
}

/// A `c/c++-clang` override covers C++ unless `c++-clang` has its own.
fn configured_program<'a>(programs: &'a BTreeMap<Arc<str>, Arc<str>>, name: &str) -> Option<&'a str> {
    let named = |name: &str| programs.get(name).map(|p| p.trim()).filter(|p| !p.is_empty());
    named(name).or_else(|| (name == "c++-clang").then(|| named("c/c++-clang")).flatten())
}

fn checking(cx: &mut Cx<'_>, target: &Target, def: &CheckerDef) -> WorkerActivity {
    let file = target
        .path
        .file_name()
        .unwrap_or(target.path.as_os_str())
        .to_string_lossy();
    let subject = format!("Checking {file} with {} ({})", def.name, def.program);
    WorkerActivity::begin(cx, subject, Some("keyboard.quit_dwim"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trigger {
    /// Never run untrusted project code automatically.
    Automatic,
    Saved,
    Requested,
}

fn check(cx: &mut Cx<'_>, b: BufferId, why: Trigger) {
    let started = check_joining(cx, b, why, None);
    // The command has already returned when a project trust question is answered.
    if !started && why == Trigger::Requested {
        let ed = cx.editor();
        if ed.diagnostics.claimed(b).is_none()
            && let Some(file) = ed.buffers.get(b).and_then(|buffer| buffer.file.as_ref())
        {
            ed.message(format!(
                "No diagnostic checker configured for {}",
                file.path.display()
            ));
        }
    }
}

fn check_joining(cx: &mut Cx<'_>, b: BufferId, why: Trigger, joining: Option<Joining>) -> bool {
    let Some((defs, target)) = candidates(cx, b, why) else {
        return false;
    };
    let ed = cx.editor();
    if matches!(why, Trigger::Requested | Trigger::Saved)
        && let Some(idle) = ed.ext.get_or_default::<Runs>().idle.get_mut(&b)
        && let Some(timer) = idle.timer.take()
    {
        ed.timers.cancel(timer);
    }
    let keys = keys(ed, b);
    // The project may supply this language's only checker. Ask before using its command.
    let command = defs
        .first()
        .map(|first| {
            std::iter::once(&first.program)
                .chain(first.args.iter())
                .map(|word| word.as_ref())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .or_else(|| {
            let files = config::files_of(cx.editor(), &target.dir)?;
            let (_, entry) = files.parsed()?.programs.program(Table::Checker, &keys)?;
            Some(config::argv(entry)?.join(" "))
        });
    if let Some(command) = command {
        let wants = Use::Program {
            table: Table::Checker,
            keys: &keys,
            command: &command,
        };
        if let Ready::Asking(asking) = ask::ready(cx, &target.dir, &wants) {
            asking.then(cx, move |cx| check(cx, b, why));
            return true;
        }
    }
    let Some(first) = defs.first() else {
        cx.editor().ext.get_or_default::<Runs>().failures.remove(&b);
        return false;
    };
    let runs = cx.editor().ext.get_or_default::<Runs>();
    runs.untrusted.remove(&b);
    // Showing the buffer must not cancel a save-triggered check.
    let under_way = runs.running.contains_key(&b);
    if under_way && runs_project_code(first) && withheld(cx, &target.dir, why) {
        return false;
    }
    let explicit = why == Trigger::Requested;
    let work = explicit.then(|| checking(cx, &target, first));
    let cancel = if explicit {
        CancelToken::quit_scoped(&cx.services().interrupt.quit)
    } else {
        CancelToken::detached()
    };
    let runs = cx.editor().ext.get_or_default::<Runs>();
    runs.activity.remove(&b);
    if let Some(work) = work {
        runs.activity.insert(b, work);
    }
    if let Some(idle) = runs.idle.get_mut(&b) {
        idle.submitted = target.version;
    }
    let active = ActiveCheck {
        cancel: cancel.clone(),
        configuration: fingerprint((&defs, &target.path, &target.env)),
    };
    if let Some(previous) = runs.running.insert(b, active) {
        previous.cancel.cancel();
    }
    runs.requested += 1;
    let requested = runs.requested;
    cx.spawn(TaskScope::Detached, "lsp.diagnostics_check", move |core| {
        Box::pin(async move {
            if let Err(err) = run(&core, defs, target, &cancel, requested, why, joining).await {
                let _ = core.update(|cx| finish(cx, b, &cancel, Err(&err)));
            }
        })
    });
    true
}

fn withheld(cx: &mut Cx<'_>, dir: &Path, why: Trigger) -> bool {
    why == Trigger::Automatic && !trust::is_trusted_code(cx.editor(), dir)
}

/// Wait for language server lookup before warning. A server claim can make the check unnecessary.
async fn tell_withheld(core: &AsyncCx, target: &Target, def: &CheckerDef) -> Result<(), CmdError> {
    let lookup = core.read(|r| r.editor().ext.get::<diagnostics::ServerLookup>().copied())?;
    if let Some(lookup) = lookup {
        (lookup.0)(core.clone(), target.buffer).await;
    }
    core.update(|cx| {
        let ed = cx.editor();
        // `stop_checking` hears of a claim only as the batch's events run.
        if ed.diagnostics.claimed(target.buffer).is_some() {
            return;
        }
        let root = cached_root(ed, &target.dir).flatten();
        // Reading the project files may establish trust.
        let read = root
            .as_ref()
            .is_none_or(|root| config::files(ed, &root.dir).is_some());
        let dir = root.map_or_else(|| target.dir.clone(), |root| root.dir);
        let runs = ed.ext.get_or_default::<Runs>();
        if read && runs.untrusted.contains(&target.buffer) && runs.told.insert(dir) {
            let name = display_name(ed, &target.dir);
            ed.message(format!(
                "Not checked with {}, which builds {name} and runs its code: save the file or use \\[lsp.diagnostics_check]",
                def.name
            ));
        }
    })?;
    Ok(())
}

fn project_loaded(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    // The root follows a `nil` buffer argument.
    let Some(root) = args.iter().find_map(Value::as_str).map(PathBuf::from) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let waiting: Vec<BufferId> = ed
        .ext
        .get_or_default::<Runs>()
        .untrusted
        .iter()
        .copied()
        .collect();
    for b in waiting {
        let ed = cx.editor();
        if ed
            .buffers
            .get(b)
            .is_some_and(|buffer| belongs_to(ed, &buffer.dir, &root))
        {
            check_shown(cx, b, Trigger::Automatic);
        }
    }
    Ok(Value::Nil)
}

type Checked = (Arc<str>, Version, Vec<Diagnostic>);

fn finish(cx: &mut Cx<'_>, b: BufferId, cancel: &CancelToken, result: Result<Option<Checked>, &CmdError>) {
    let runs = cx.editor().ext.get_or_default::<Runs>();
    let Some(active) = runs.running.get(&b).filter(|a| a.cancel.same(cancel)) else {
        return;
    };
    let configuration = active.configuration;
    runs.running.remove(&b);
    let work = runs.activity.remove(&b);
    if result.is_ok() && !cancel.is_cancelled() {
        runs.failures.remove(&b);
    }
    let outcome = match result {
        Ok(Some((source, version, set))) if !cancel.is_cancelled() => {
            if cx.editor().diagnostics.claimed(b).is_some() {
                return;
            }
            let n = set.len();
            let checked = DiagSource::Checker(source.clone());
            if !publish(cx, b, checked.clone(), Some(version), set) {
                return;
            }
            if let Some(old) = cx
                .editor()
                .ext
                .get_or_default::<Runs>()
                .verified
                .insert(b, checked.clone())
                && old != checked
            {
                publish(cx, b, old, None, Vec::new());
            }
            format!("{source}: {n} diagnostics")
        }
        Ok(None) => return,
        Err(err) if !cancel.is_cancelled() => {
            let mut line = err.to_string();
            if work.is_none() {
                let failure = fingerprint((configuration, &line));
                if runs.failures.insert(b, failure) == Some(failure) {
                    return;
                }
            }
            let ed = cx.editor();
            let source = ed.ext.get::<Runs>().and_then(|r| r.verified.get(&b)).cloned();
            if source.is_some_and(|s| ed.diagnostics.mark_stale(b, &s)) {
                cx.emit(ned_core::diagnostics::map::changed_kind(), Some(b), Vec::new());
                line.push_str(" (previous diagnostics are stale)");
            }
            if work.is_none() {
                cx.editor().message(line.as_str());
            }
            line
        }
        _ => "Check stopped".to_owned(),
    };
    if let Some(work) = work {
        work.finish(cx, &outcome);
    }
}

async fn run(
    core: &AsyncCx,
    defs: Vec<CheckerDef>,
    mut target: Target,
    cancel: &CancelToken,
    requested: u64,
    why: Trigger,
    joining: Option<Joining>,
) -> Result<(), CmdError> {
    let services = core.services().clone();
    let first = defs[0].clone();
    let dir = target.dir.clone();
    let remote = ned_platform::fs::ssh::RemoteName::parse(&dir);
    let needs_root = defs
        .iter()
        .any(|d| d.dir == CheckerDir::Root || (why == Trigger::Automatic && runs_project_code(d)));
    let root = if needs_root {
        cancellable(cancel, find_root(core, &dir)).await??.map(|r| r.dir)
    } else {
        None
    };
    let programs = defs.iter().map(|d| &*d.program).collect::<Vec<_>>().join(", ");
    // A relative program or PATH entry must mean the same thing at lookup and at launch.
    let mut candidates = defs.into_iter().map(move |def| {
        let cwd = match def.dir {
            CheckerDir::File => &dir,
            CheckerDir::Root => root.as_ref().unwrap_or(&dir),
        };
        (def, cwd.clone())
    });
    let mut home = PathBuf::new();
    let found = if remote.is_some() {
        let (conn, _) = ned_platform::remote::connection_of(&target.dir)
            .ok_or_else(|| CmdError::user(format!("No connection to {}", target.dir.display())))?;
        let error = |e| CmdError::user(format!("Checking {programs} on {}: {e}", conn.label()));
        let info = cancellable(cancel, ned_platform::remote::host::ready(&conn))
            .await?
            .map_err(error)?;
        home = info.home.clone();
        let mut found = None;
        for (def, cwd) in candidates {
            cancel.check()?;
            let dir = checker_path(&cwd, &home);
            let probe = info.installed_in(&conn, &dir, &def.program);
            if cancellable(cancel, probe).await?.map_err(error)? {
                found = Some((def, cwd));
                break;
            }
        }
        found
    } else {
        let path = ned_proc::env::var(&services.env.build(ChildContext::Compile, &target.env), "PATH")
            .map(OsStr::to_owned);
        #[expect(clippy::disallowed_methods, reason = "looks for the programs on the I/O pool")]
        let installed = services
            .cpu
            .run(Prio::Io, cancel.clone(), move |_| {
                candidates
                    .find(|(def, cwd)| find_program(OsStr::new(&*def.program), path.as_deref(), cwd).is_ok())
            })
            .await?;
        installed
    };
    let Some((def, cwd)) = found else {
        if why == Trigger::Requested {
            return Err(CmdError::user(format!(
                "Checker {} is not installed ({})",
                first.name, first.program
            )));
        }
        core.update(|cx| finish(cx, target.buffer, cancel, Ok(None)))?;
        return Ok(());
    };
    cancel.check()?;
    if runs_project_code(&def) && why == Trigger::Automatic {
        let held = core.update(|cx| {
            let held = withheld(cx, &target.dir, why);
            if held {
                finish(cx, target.buffer, cancel, Ok(None));
                cx.editor()
                    .ext
                    .get_or_default::<Runs>()
                    .untrusted
                    .insert(target.buffer);
            }
            held
        })?;
        if held {
            return tell_withheld(core, &target, &def).await;
        }
    }
    // Progress follows the requested buffer version even when the checker reads an older file.
    let explicit = (why == Trigger::Requested).then_some(target.version);
    if explicit.is_some() && def.name != first.name {
        core.update(|cx| {
            let work = checking(cx, &target, &def);
            cx.editor()
                .ext
                .get_or_default::<Runs>()
                .activity
                .insert(target.buffer, work);
        })?;
    }
    if def.input == CheckerInput::File {
        let Some((version, text)) = core.update(|cx| file_snapshot(cx.editor(), &target))? else {
            core.update(|cx| finish(cx, target.buffer, cancel, Ok(None)))?;
            return Ok(());
        };
        target.version = version;
        target.text = text;
    }
    let project = def.input == CheckerInput::File && def.args.iter().all(|arg| !arg.contains("{file}"));
    let mut parse_dir = checker_path(&cwd, &home);
    if &*def.name == CLIPPY {
        parse_dir = cargo_workspace(core, &parse_dir, remote.as_ref(), cancel).await?;
    }
    let sub = Subscriber {
        file: checker_path(&target.path, &home),
        parse_dir,
        target,
        checker: def,
        cancel: cancel.clone(),
        requested,
    };
    // Explicit checks need independent progress and cancellation.
    if project && explicit.is_none() {
        let mut env = services.env.build(ChildContext::Compile, &sub.target.env);
        env.sort();
        let key = ProjectCheck {
            cwd,
            program: sub.checker.program.clone(),
            args: sub.checker.args.clone(),
            env,
        };
        return run_project(core, key, sub, joining).await;
    }
    // Other checks in the save batch needn't wait for a process they can't share.
    drop(joining);
    if sub.checker.input == CheckerInput::Stdin {
        cancel.check()?;
        core.update(|cx| watch_idle(cx, &sub.target))?;
    }
    let owner = Owner::Buffer(sub.target.buffer);
    let result = output(core, &cwd, &sub, owner, cancel, explicit).await;
    distribute(core, sub.parse_dir.clone(), result, vec![sub], project).await
}

/// Request time determines which run can serve a buffer, even if checker lookup finishes later.
/// Requests after launch share one follow-up run.
async fn run_project(
    core: &AsyncCx,
    key: ProjectCheck,
    sub: Subscriber,
    joining: Option<Joining>,
) -> Result<(), CmdError> {
    let start = core.update(|cx| cx.editor().ext.get_or_default::<Runs>().subscribe(&key, sub))?;
    let joins = joining.as_ref().map(|joining| Arc::clone(&joining.0));
    drop(joining);
    if !start {
        return Ok(());
    }
    if let Some(joins) = joins {
        joins.settled().await;
    }
    loop {
        let work = core.update(|cx| {
            let runs = cx.editor().ext.get_or_default::<Runs>();
            let run = runs.projects.get_mut(&key)?;
            run.subscribers.retain(|_, s| !s.cancel.is_cancelled());
            let sub = run.subscribers.values().next()?;
            run.cancel = CancelToken::detached();
            Some((
                runs.requested,
                sub.clone(),
                run.cancel.clone(),
                Owner::Unit(runs.unit),
            ))
        })?;
        let Some((launched, spec, cancel, owner)) = work else {
            core.update(|cx| cx.editor().ext.get_or_default::<Runs>().projects.remove(&key))?;
            return Ok(());
        };
        let result = {
            let job = output(core, &key.cwd, &spec, owner, &cancel, None);
            tokio::pin!(job);
            match tokio::time::timeout(PROJECT_TIMEOUT, job.as_mut()).await {
                Ok(result) => result,
                Err(_) => {
                    // Wait for termination before starting the latest pending check.
                    cancel.cancel();
                    let _ = job.await;
                    Err(CmdError::user(format!(
                        "{} timed out. Run \\[lsp.diagnostics_check] to check without a time limit",
                        spec.checker.name
                    )))
                }
            }
        };
        let Some(subs) =
            core.update(|cx| cx.editor().ext.get_or_default::<Runs>().completed(&key, launched))?
        else {
            continue;
        };
        return distribute(core, spec.parse_dir, result, subs, true).await;
    }
}

async fn output(
    core: &AsyncCx,
    cwd: &Path,
    sub: &Subscriber,
    owner: Owner,
    cancel: &CancelToken,
    explicit: Option<Version>,
) -> Result<Option<ned_proc::Finished>, CmdError> {
    let services = core.services();
    let (target, def) = (&sub.target, &sub.checker);
    let file = sub.file.to_string_lossy();
    let args = def
        .args
        .iter()
        .map(|a| OsString::from(a.replace("{file}", file.as_ref())))
        .collect();
    let input = if def.input == CheckerInput::Stdin {
        let text = target.text.clone();
        Some(
            services
                .cpu
                .run(Prio::Background, cancel.clone(), move |_| {
                    Bytes::from(text.slice(0..text.len()).to_cow().into_owned())
                })
                .await?,
        )
    } else {
        None
    };
    let spec = JobSpec {
        program: OsString::from(&*def.program),
        args,
        cwd: cwd.to_owned(),
        context: ChildContext::Compile,
        extra_env: target.env.clone(),
        io: JobIo::Pipes {
            stdin: def.input == CheckerInput::Stdin,
            stdout: Capture::Stream,
            stderr: Capture::MergeIntoStdout,
        },
        input,
        label: format!("checker {}", def.name),
        session: Session::Group,
        owner,
        kill: KillPolicy::immediate(),
        cancel: cancel.clone(),
        query_on_exit: false,
    };
    let collector = Collector::limited(OUTPUT_LIMIT);
    let sink = if let Some(version) = explicit {
        collector.observed(progress(core, sub, version))
    } else {
        collector.sink()
    };
    let handle = services.jobs.spawn(spec, sink);
    match handle.started().await {
        Ok(_) => {}
        Err(JobError::Unsupported) if explicit.is_none() => return Ok(None),
        Err(JobError::Cancelled) => return Err(CmdError::Cancelled),
        Err(err) => return Err(CmdError::user(format!("{}: {err}", def.name))),
    }
    let exit = handle.exited().await;
    if cancel.is_cancelled() || handle.was_stopped() {
        return Err(CmdError::Cancelled);
    }
    // A wrapper can exit before the child writing the diagnostics closes the pipe.
    if !collector.stdout_ended() {
        return Err(CmdError::user(format!("{} returned incomplete output", def.name)));
    }
    Ok(Some(collector.finish(exit)))
}

/// Process output uses host paths, while the job and project key retain the remote name.
fn checker_path(path: &Path, home: &Path) -> PathBuf {
    ned_platform::fs::ssh::RemoteName::parse(path).map_or_else(|| path.to_owned(), |r| r.host_path(home))
}

/// Cargo prints short diagnostics from the workspace root even when run in a member.
async fn cargo_workspace(
    core: &AsyncCx,
    cwd: &Path,
    remote: Option<&ned_platform::fs::ssh::RemoteName>,
    cancel: &CancelToken,
) -> Result<PathBuf, CmdError> {
    let mut package = None;
    for dir in cwd.ancestors() {
        let mut path = dir.join("Cargo.toml");
        if let Some(host) = remote {
            path = host.with_path(&path).to_path();
        }
        let read = core.services().vfs.read_max(&path, 1 << 20);
        let Ok(bytes) = cancellable(cancel, read).await? else {
            continue;
        };
        let Ok(manifest) = toml::from_slice::<toml::Table>(&bytes) else {
            continue;
        };
        if manifest.get("workspace").is_some_and(toml::Value::is_table) {
            return Ok(dir.to_path_buf());
        }
        if let Some(table) = manifest.get("package").and_then(toml::Value::as_table) {
            if let Some(root) = table.get("workspace").and_then(toml::Value::as_str) {
                return Ok(normalize(&dir.join(root)));
            }
            package.get_or_insert(dir);
        }
    }
    Ok(package.unwrap_or(cwd).to_path_buf())
}

fn reported_path(locus: &Locus, cwd: &Path) -> Option<PathBuf> {
    let file = locus.file.as_deref()?;
    let dir = locus
        .dir
        .as_deref()
        .map_or_else(|| cwd.to_owned(), |d| cwd.join(d));
    Some(normalize(&dir.join(file)))
}

fn project_diagnostics<'a>(
    parsed: &'a ned_search::locus::Settled,
    cwd: &Path,
) -> HashMap<PathBuf, Vec<&'a Locus>> {
    let mut by_path: HashMap<PathBuf, Vec<&Locus>> = HashMap::new();
    for locus in &parsed.loci {
        if let Some(path) = reported_path(locus, cwd) {
            by_path.entry(path).or_default().push(locus);
        }
    }
    by_path
}

async fn distribute(
    core: &AsyncCx,
    cwd: PathBuf,
    output: Result<Option<ned_proc::Finished>, CmdError>,
    subs: Vec<Subscriber>,
    project: bool,
) -> Result<(), CmdError> {
    let output = match output {
        Ok(Some(output)) => output,
        other => {
            core.update(|cx| {
                for sub in subs {
                    finish(cx, sub.target.buffer, &sub.cancel, other.as_ref().map(|_| None));
                }
            })?;
            return Ok(());
        }
    };
    let results = core
        .services()
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            let finished = output;
            let output = ShownText::of(&finished.stdout, usize::MAX).0;
            let parsed = LocusParser::parse(RuleSet::builtin(), &output);
            let by_path = project.then(|| project_diagnostics(&parsed, &cwd));
            subs.into_iter()
                .map(|sub| {
                    let t = &sub.target;
                    if sub.cancel.is_cancelled() {
                        return (t.buffer, t.path.clone(), sub.cancel, Ok(None));
                    }
                    let set = if let Some(by_path) = &by_path {
                        diagnostics_for(
                            &output,
                            by_path.get(&normalize(&sub.file)).into_iter().flatten().copied(),
                            &sub.checker,
                            &t.text,
                        )
                    } else {
                        file_diagnostics(&output, &parsed, &sub.checker, &sub.file, &cwd, &t.text)
                    };
                    let valid = by_path
                        .as_ref()
                        .map_or(!set.is_empty(), |files| !files.is_empty());
                    let result = verified(&finished, &output, &sub.checker, valid)
                        .map(|()| Some((sub.checker.name, t.version, set)));
                    (t.buffer, sub.target.path, sub.cancel, result)
                })
                .collect::<Vec<_>>()
        })
        .await?;
    core.update(|cx| {
        for (b, path, cancel, result) in results {
            if cx
                .editor()
                .buffers
                .get(b)
                .and_then(|buf| buf.file.as_ref())
                .is_none_or(|f| f.path != path)
            {
                finish(cx, b, &cancel, Ok(None));
                continue;
            }
            match result {
                Ok(set) => finish(cx, b, &cancel, Ok(set)),
                Err(err) => finish(cx, b, &cancel, Err(&err)),
            }
        }
    })?;
    Ok(())
}

fn verified(
    output: &ned_proc::Finished,
    text: &str,
    def: &CheckerDef,
    has_diagnostics: bool,
) -> Result<(), CmdError> {
    let status = output.exit.status;
    // A problem exit code without diagnostics can mean the checker failed.
    let reports_problems = reports_problems(status, def.problem_exits.as_deref());
    let failure = if output.truncated {
        Some("output was truncated".to_owned())
    } else if status == ned_proc::ExitStatus::Code(0) || (reports_problems && has_diagnostics) {
        None
    } else {
        let lines = text.lines().map(str::trim).filter(|s| !s.is_empty());
        let reason = lines
            .clone()
            .find(|s| s.to_ascii_lowercase().contains("error"))
            .or_else(|| lines.clone().next())
            .unwrap_or("no diagnostic output");
        Some(format!(
            "{}: {reason}",
            crate::run::exit_message(status, output.exit.core_dumped)
        ))
    };
    match failure {
        Some(reason) => Err(CmdError::user(format!("{} failed: {reason}", def.name))),
        None => Ok(()),
    }
}

fn reports_problems(status: ned_proc::ExitStatus, codes: Option<&[i32]>) -> bool {
    match (status, codes) {
        (ned_proc::ExitStatus::Code(code), Some(codes)) => codes.contains(&code),
        (ned_proc::ExitStatus::Code(_), None) => true,
        _ => false,
    }
}

/// Shows complete diagnostic lines as they arrive. Only the final, verified output replaces the store.
fn progress(core: &AsyncCx, sub: &Subscriber, version: Version) -> ned_proc::Observer {
    let sender = core.services().core.clone();
    let target = sub.target.clone();
    let def = sub.checker.clone();
    let cwd = sub.parse_dir.clone();
    let file = sub.file.clone();
    let cancel = sub.cancel.clone();
    let mut output = ShownText::new(usize::MAX);
    let mut parsed = 0;
    let mut remaining = OUTPUT_LIMIT;
    let mut shown = 0;
    Box::new(move |_, bytes| {
        if remaining == 0 || shown == PROGRESS_LIMIT || cancel.is_cancelled() {
            return;
        }
        let bytes = &bytes[..remaining.min(bytes.len())];
        remaining -= bytes.len();
        output.push(bytes);
        let (start, update) = output.take_update();
        let Some(last) = update.rfind('\n') else {
            return;
        };
        let end = start + last + 1;
        let lines = parse(&output.as_str()[parsed..end], &def, &file, &cwd, &target.text);
        parsed = end;
        if lines.is_empty() {
            return;
        }
        let lines: Vec<_> = lines.into_iter().take(PROGRESS_LIMIT - shown).collect();
        shown += lines.len();
        let (b, token) = (target.buffer, cancel.clone());
        sender.apply("checker progress", move |cx| {
            let ed = cx.editor();
            ed.flush(b);
            if !token.is_cancelled()
                && ed.buffers.get(b).is_some_and(|buf| buf.version() == version)
                && ed
                    .ext
                    .get::<Runs>()
                    .and_then(|r| r.running.get(&b))
                    .is_some_and(|a| a.cancel.same(&token))
            {
                for d in lines {
                    ed.message(format!("{}: {}: {}", d.source, d.severity.name(), d.message));
                }
            }
        });
    })
}

fn parse(output: &str, def: &CheckerDef, path: &Path, cwd: &Path, text: &Text) -> Vec<Diagnostic> {
    let settled = LocusParser::parse(RuleSet::builtin(), output);
    file_diagnostics(output, &settled, def, path, cwd, text)
}

fn file_diagnostics(
    output: &str,
    settled: &ned_search::locus::Settled,
    def: &CheckerDef,
    path: &Path,
    cwd: &Path,
    text: &Text,
) -> Vec<Diagnostic> {
    diagnostics_for(
        output,
        settled.loci.iter().filter(|l| about(l, def.input, path, cwd)),
        def,
        text,
    )
}

fn diagnostics_for<'a>(
    output: &str,
    loci: impl Iterator<Item = &'a Locus>,
    def: &CheckerDef,
    text: &Text,
) -> Vec<Diagnostic> {
    let unit = column_unit(&def.program);
    let mut out = Vec::new();
    for locus in loci {
        let Some(line) = locus.line else {
            continue;
        };
        let start = position(text, line, locus.col, unit, 1);
        let end = match locus.end_col {
            Some(end) => end_position(text, locus.end_line.unwrap_or(line), end, unit, 1),
            None => match locus.end_line {
                Some(end_line) => end_position(text, end_line, EndColumn::LineEnd, unit, 1),
                None => start,
            },
        };
        let (message, code) = message_of(output, locus);
        out.push(Diagnostic {
            range: start..end.max(start),
            severity: match locus.severity {
                ned_search::locus::Severity::Error => Severity::Error,
                ned_search::locus::Severity::Warning => Severity::Warning,
                ned_search::locus::Severity::Info => Severity::Info,
            },
            message: Arc::from(message),
            source: Arc::clone(&def.name),
            code: code.map(Arc::from),
            tags: DiagTags::empty(),
            item: None,
        });
    }
    out.sort_by_key(|d| (d.range.start, d.range.end));
    out
}

fn about(locus: &Locus, input: CheckerInput, path: &Path, cwd: &Path) -> bool {
    let Some(file) = locus.file.as_deref() else {
        return false;
    };
    if input == CheckerInput::Stdin && (file == "<stdin>" || file == "-") {
        return true;
    }
    reported_path(locus, cwd).is_some_and(|reported| reported == normalize(path))
}

/// Look for codes after the severity (`error[E0425]`), at the end (`[SC2086]`) or up front (`F401`).
fn message_of(output: &str, locus: &Locus) -> (String, Option<String>) {
    let rest = &output[locus.spans.whole.end.min(output.len())..];
    let line = rest.split('\n').next().unwrap_or("");
    let mut text = line.trim_start_matches([':', ' ']).trim_end();
    let mut code = None;
    for word in ["error", "warning", "note", "info", "help"] {
        if let Some(after) = text.strip_prefix(word) {
            text = after;
            break;
        }
    }
    if let Some(bracketed) = text.strip_prefix('[')
        && let Some((inside, after)) = bracketed.split_once(']')
    {
        code = Some(inside.to_owned());
        text = after;
    }
    text = text.trim_start_matches([':', ' ']);
    if code.is_none()
        && let Some(open) = text.rfind(" [")
        && text.ends_with(']')
    {
        code = Some(text[open + 2..text.len() - 1].to_owned());
        text = &text[..open];
    }
    if code.is_none()
        && let Some((first, after)) = text.split_once(' ')
        && first.len() > 1
        && first.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && first
            .chars()
            .skip_while(char::is_ascii_uppercase)
            .all(|c| c.is_ascii_digit())
        && first.chars().any(|c| c.is_ascii_digit())
    {
        code = Some(first.to_owned());
        text = after.trim_start_matches("[*] ");
    }
    (text.to_owned(), code)
}

fn check_shown(cx: &mut Cx<'_>, b: BufferId, why: Trigger) {
    if cx.editor().view_showing(b).is_some() {
        check(cx, b, why);
    } else {
        defer(cx.editor(), b, why);
    }
}

/// A deferred save keeps priority over later automatic checks.
fn defer(ed: &mut Editor, b: BufferId, why: Trigger) {
    let waiting = ed.ext.get_or_default::<Runs>().deferred.entry(b).or_insert(why);
    if why == Trigger::Saved {
        *waiting = why;
    }
}

fn undefer(ed: &mut Editor, b: BufferId) {
    ed.ext.get_or_default::<Runs>().deferred.remove(&b);
}

fn check_deferred(cx: &mut Cx<'_>) {
    let saves = take_batch_saves(cx.editor());
    if !saves.is_empty() {
        check_batch(cx, saves);
    }
    let ed = cx.editor();
    let Some(runs) = ed.ext.get::<Runs>() else {
        return;
    };
    if runs.deferred.is_empty() {
        return;
    }
    let shown: Vec<(BufferId, Trigger)> = runs
        .deferred
        .iter()
        .map(|(b, why)| (*b, *why))
        .filter(|(b, _)| ed.view_showing(*b).is_some())
        .collect();
    let gone: Vec<BufferId> = runs
        .deferred
        .keys()
        .copied()
        .filter(|&b| ed.buffers.get(b).is_none())
        .collect();
    for b in gone {
        undefer(cx.editor(), b);
    }
    for (b, why) in shown {
        undefer(cx.editor(), b);
        check(cx, b, why);
    }
}

fn watch_idle(cx: &mut Cx<'_>, target: &Target) {
    let b = target.buffer;
    let ed = cx.editor();
    let runs = ed.ext.get_or_default::<Runs>();
    if runs.idle.contains_key(&b) {
        return;
    }
    let unit = runs.unit;
    let sub = ed.subscribe(Subscription {
        id: Default::default(),
        kind: EventKind::BufferChanged,
        priority: 0,
        scope: Scope::Buffer(b),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(changed)),
        owner: unit,
    });
    let idle = IdleCheck {
        sub,
        timer: None,
        submitted: target.version,
    };
    ed.ext.get_or_default::<Runs>().idle.insert(b, idle);
    // The first edit may have been delivered while we were locating the checker.
    schedule_idle(cx, b);
}

fn unwatch(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    undefer(ed, b);
    let runs = ed.ext.get_or_default::<Runs>();
    runs.activity.remove(&b);
    runs.untrusted.remove(&b);
    runs.failures.remove(&b);
    let verified = runs.verified.remove(&b);
    if let Some(source) = verified.filter(|s| ed.diagnostics.sources(b).any(|src| src == s)) {
        publish(cx, b, source, None, Vec::new());
    }
    let ed = cx.editor();
    let runs = ed.ext.get_or_default::<Runs>();
    if let Some(active) = runs.running.remove(&b) {
        active.cancel.cancel();
    }
    for run in runs.projects.values_mut() {
        if run.subscribers.remove(&b).is_some() && run.subscribers.is_empty() {
            run.cancel.cancel();
        }
    }
    let Some(idle) = runs.idle.remove(&b) else {
        return;
    };
    ed.reg.subscriptions.remove(idle.sub);
    if let Some(timer) = idle.timer {
        ed.timers.cancel(timer);
    }
}

fn changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = args.first().and_then(Value::as_buffer) {
        schedule_idle(cx, b);
    }
    Ok(Value::Nil)
}

fn schedule_idle(cx: &mut Cx<'_>, b: BufferId) {
    let due = cx.services().clock.now() + IDLE;
    let ed = cx.editor();
    let Some(version) = ed.buffers.get(b).map(|buffer| buffer.version()) else {
        return;
    };
    let Some(idle) = ed.ext.get_or_default::<Runs>().idle.get_mut(&b) else {
        return;
    };
    // A nested diagnostics_check can commit the edit and start checking it before
    // buffer.changed is delivered. An idle rerun would cancel that explicit check.
    if version == idle.submitted {
        return;
    }
    if let Some(previous) = idle.timer.take() {
        ed.timers.cancel(previous);
    }
    let sub = idle.sub;
    idle.timer = Some(ed.timers.add(
        due,
        None,
        Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
            let ed = cx.editor();
            if ed
                .buffers
                .get(b)
                .is_some_and(|buffer| buffer.version() == version)
                && let Some(idle) = ed.ext.get_or_default::<Runs>().idle.get_mut(&b)
                && idle.sub == sub
                && idle.timer.take().is_some()
                && idle.submitted != version
            {
                check_shown(cx, b, Trigger::Automatic);
            }
            Ok(Value::Nil)
        })),
    ));
}

fn check_soon(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = args.first().and_then(Value::as_buffer) {
        check_shown(cx, b, Trigger::Automatic);
    }
    Ok(Value::Nil)
}

/// Batch membership is recorded at save time because the batch may end before this event.
fn saved(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = args.first().and_then(Value::as_buffer)
        && !held_for_batch(cx.editor(), b)
    {
        check_shown(cx, b, Trigger::Saved);
    }
    Ok(Value::Nil)
}

/// Group by host so a reconnect or password prompt cannot stall other hosts.
/// Skip buffers edited since the save because file checkers would read stale text.
fn check_batch(cx: &mut Cx<'_>, saves: Vec<(BufferId, Version)>) {
    let mut hosts: HashMap<Option<String>, Arc<Joins>> = HashMap::new();
    for (b, version) in saves {
        let ed = cx.editor();
        let Some(buffer) = ed.buffers.get(b).filter(|buffer| buffer.version() == version) else {
            continue;
        };
        let host = buffer
            .file
            .as_ref()
            .and_then(|file| ned_platform::fs::ssh::RemoteName::parse(&file.path))
            .map(|remote| remote.prefix());
        if ed.view_showing(b).is_some() {
            let joining = Joining::new(hosts.entry(host).or_default());
            check_joining(cx, b, Trigger::Saved, Some(joining));
        } else {
            defer(cx.editor(), b, Trigger::Saved);
        }
    }
}

fn stop_checking(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = args.first().and_then(Value::as_buffer) {
        unwatch(cx, b);
    }
    Ok(Value::Nil)
}

/// Disabling checkers must preserve diagnostics published by scripts under other names.
fn toggled(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let on = opt(ed, diagnostics::ENABLE, BufferId::default(), Default::default());
    let buffers: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(_, b)| b.file.is_some())
        .map(|(id, _)| id)
        .collect();
    for b in buffers {
        if on {
            check_shown(cx, b, Trigger::Automatic);
        } else {
            unwatch(cx, b);
            let ed = cx.editor();
            let sources: Vec<DiagSource> = ed
                .diagnostics
                .sources(b)
                .filter(|s| is_command_checker(ed, s))
                .cloned()
                .collect();
            for source in sources {
                publish(cx, b, source, None, Vec::new());
            }
        }
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    for def in builtins() {
        define_checker(reg, def);
    }
    let unit = reg.unit();
    reg.extension(Runs {
        unit,
        ..Runs::default()
    });
    let hook =
        |kind: EventKind, callback: fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>| Subscription {
            id: Default::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(callback)),
            owner: unit,
        };
    reg.on(hook(EventKind::Feature(Arc::from(VISITED)), check_soon));
    reg.extension(diagnostics::RequestCheck(|cx, b| {
        check_joining(cx, b, Trigger::Requested, None)
    }));
    reg.on(hook(EventKind::Feature(Arc::from(CLAIMED)), stop_checking));
    reg.on(hook(EventKind::Feature(Arc::from(RELEASED)), check_soon));
    reg.on(hook(EventKind::Feature(Arc::from(LOADED_EVENT)), project_loaded));
    reg.on(hook(EventKind::BufferSaved, saved));
    reg.on(hook(EventKind::BufferKilled, stop_checking));
    reg.background("diagnostics.deferred_checks", check_deferred);
    subscribe_with(
        reg,
        hook(EventKind::AnyOptionChanged, toggled),
        SubOptions {
            about: Some(Arc::from("lsp.diagnostics")),
            ..SubOptions::default()
        },
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(name: &str, program: &str, input: CheckerInput) -> CheckerDef {
        builtin(name, &["x"], &[program], input, CheckerDir::File, 1)
    }

    #[test]
    fn shared_remote_diagnostics_match_absolute_subscriber_paths() {
        use ned_platform::fs::ssh::RemoteName;
        let home = Path::new("/home/example");
        let output = "./a.go:4:2: invalid argument\nb.go:1:1: unresolved name\n";
        let parsed = LocusParser::parse(RuleSet::builtin(), output);
        for dir in ["/ssh:h:~/project", "/ssh:h:project", "/ssh:h:/work/project"] {
            let cwd = Path::new(dir);
            let path = RemoteName::parse(&cwd.join("a.go"))
                .expect("remote")
                .host_path(home);
            let files = project_diagnostics(&parsed, &checker_path(cwd, home));
            let hits = files.get(&normalize(&path)).expect("subscriber's file");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].line, Some(4));
        }
    }

    fn messages(diags: &[Diagnostic]) -> Vec<(std::ops::Range<usize>, Severity, String, Option<String>)> {
        diags
            .iter()
            .map(|d| {
                (
                    d.range.clone(),
                    d.severity,
                    d.message.to_string(),
                    d.code.as_deref().map(str::to_owned),
                )
            })
            .collect()
    }

    #[test]
    fn two_project_files_share_a_launch_and_saves_during_it_share_one_rerun() {
        use ned_base::WireId;
        let mut runs = Runs::default();
        let key = ProjectCheck {
            cwd: PathBuf::from("work"),
            program: Arc::from("fake"),
            args: Arc::from([]),
            env: Vec::new(),
        };
        let buffer = |n: u64| BufferId::from_wire((1u64 << 32) + n).expect("live id");
        let request = |n, requested| Subscriber {
            file: key.cwd.join(format!("{n}.rs")),
            parse_dir: key.cwd.clone(),
            target: Target {
                buffer: buffer(n),
                path: key.cwd.join(format!("{n}.rs")),
                dir: key.cwd.clone(),
                version: Version::default(),
                text: Text::default(),
                env: Vec::new(),
            },
            checker: def("project-check", "fake", CheckerInput::File),
            cancel: CancelToken::detached(),
            requested,
        };
        assert!(runs.subscribe(&key, request(1, 1)));
        assert!(!runs.subscribe(&key, request(2, 2)));
        let launched = 2;
        assert!(!runs.subscribe(&key, request(1, 3)));
        assert!(!runs.subscribe(&key, request(1, 4)));
        assert!(runs.completed(&key, launched).is_none());
        let checked = runs.completed(&key, 4).expect("second run is current");
        assert_eq!(checked.len(), 2);
        assert!(
            checked
                .iter()
                .any(|s| s.target.buffer == buffer(1) && s.requested == 4)
        );
        assert!(
            checked
                .iter()
                .any(|s| s.target.buffer == buffer(2) && s.requested == 2)
        );
        assert!(runs.projects.is_empty());
    }

    #[test]
    fn the_progress_limit_does_not_hide_a_final_error() {
        let mut output = "<stdin>:1:1: warning: earlier\n".repeat(PROGRESS_LIMIT);
        output.push_str("<stdin>:2:1: error: last\n");
        let found = parse(
            &output,
            &def("c/c++-clang", "clang", CheckerInput::Stdin),
            Path::new("/w/a.c"),
            Path::new("/w"),
            &Text::from("a\nb\n"),
        );
        assert_eq!(found.len(), PROGRESS_LIMIT + 1);
        assert_eq!(found.last().unwrap().severity, Severity::Error);
    }

    #[test]
    fn clang_on_its_input_reports_byte_columns() {
        let text = Text::from("int main() {\n\tint x = y;\n}\n");
        let output = "<stdin>:2:10: error: use of undeclared identifier 'y'\n\
                      <stdin>:2:6: warning: unused variable 'x' [-Wunused-variable]\n\
                      other.h:1:1: error: elsewhere\n2 errors generated.\n";
        let found = parse(
            output,
            &def("c/c++-clang", "clang", CheckerInput::Stdin),
            Path::new("/w/a.c"),
            Path::new("/w"),
            &text,
        );
        assert_eq!(
            messages(&found),
            [
                (
                    18..18,
                    Severity::Warning,
                    "unused variable 'x'".to_owned(),
                    Some("-Wunused-variable".to_owned())
                ),
                (
                    22..22,
                    Severity::Error,
                    "use of undeclared identifier 'y'".to_owned(),
                    None
                ),
            ]
        );
    }
}
