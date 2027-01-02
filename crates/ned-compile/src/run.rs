// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Run shell commands in compilation buffers. Wait for the last output batch before
//! reporting the outcome and firing `compile.finished`.

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use globset::GlobBuilder;
use ned_base::{BufferId, CancelToken, ViewId};
use ned_core::command::StaticPlace;
use ned_core::command::args::Args;
use ned_core::command::invocation::Invocation;
use ned_core::editor::Editor;
use ned_core::event::bus::{BufferKinds, Scope, SubOptions, Subscription, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::files::wsl::learn_default;
use ned_core::keymap::describe::KeyNames;
use ned_core::option::{Opt, OptScope, OptValue, store};
use ned_core::project::ProjectRoot;
use ned_core::project::ask::{self, Use};
use ned_core::project::config;
use ned_core::project::root::{cached_root, find_root};
use ned_core::prompt::choice;
use ned_core::prompt::{self, Asker, KeyAnswer};
use ned_core::redisplay::modeline::{RunningActivity, WorkNotice, WorkerActivity};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::shell::{self, env_entry, output};
use ned_core::value::{Callback, Handle, Value};
use ned_core::view::display_rule::StreamsOutput;
use ned_core::view::ops::cells_of;
use ned_core::view::{DisplayAction, DisplayParams, display_buffer};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Handler};
use ned_platform::pty::PTY_KEEPS_OUTPUT;
use ned_platform::remote::wsl::{self, Feature};
use ned_proc::output::batch::DecodingSink;
use ned_proc::output::sgr::RichDecoder;
use ned_proc::{
    Capture, ChildContext, EnvPolicy, ExitInfo, ExitStatus, JobHandle, JobIo, JobSpec, KillPolicy,
    OutputSink, Owner, PtyProfile, PtySize, Session,
};
use tokio::sync::Notify;

use crate::buffer::{self, OutputSpec, Status};
use crate::header::{self, State};
use crate::input;
use crate::prompt::ENVIRONMENT;
use crate::request::{self, CompileRequest};
use crate::rich;
use crate::worker;

pub use self::local_time::asctime;
pub use ned_platform::proc::signal::signal_message;

/// The PTY size when no window shows the output (a scripted run).
const DEFAULT_SIZE: (u16, u16) = (80, 24);

/// Limit matches per `cd` component to bound the next round of directory lookups.
const GLOB_DIRS: usize = 256;

struct Run {
    generation: u64,
    job: JobHandle,
    echo: Option<input::Echo>,
    request: CompileRequest,
    started: Instant,
    /// The run's sequence number across all buffers, starting at 1.
    order: u64,
    started_at: String,
    ended_at: Option<String>,
    /// Where its header's status starts ([`header::text`]).
    status_at: usize,
    completion: Rc<Completion>,
    notice: Option<WorkNotice>,
    /// Shows the stop request even when another buffer covers the compilation.
    stopping: Option<WorkerActivity>,
    /// Keep the previous generation's status for a late [`wait`].
    previous: Option<(u64, Status)>,
}

/// A run's result outlives its output when Lua keeps a handle. Closing a live buffer
/// wakes waiters with no result.
#[derive(Debug, Default)]
pub(crate) struct Completion {
    status: Cell<Option<Status>>,
    done: Notify,
}

impl Completion {
    fn running(&self) -> bool {
        self.status.get() == Some(Status::Running)
    }

    pub(crate) async fn wait(&self) -> Option<Status> {
        let done = self.done.notified();
        if self.running() {
            done.await;
        }
        self.status.get()
    }
}

#[derive(Default)]
struct Runs(HashMap<BufferId, Run>);

#[derive(Default)]
struct RunCount(u64);

/// Map each spare buffer to the requested name so later runs can reuse it.
#[derive(Default)]
struct Spares(HashMap<BufferId, Arc<str>>);

pub const BUSY_MAP: &str = "question:compile-running";

const BUSY_KILL: &str = "compile.busy_kill";

const BUSY_ANOTHER: &str = "compile.busy_another";

fn run_of(ed: &Editor, b: BufferId) -> Option<&Run> {
    ed.ext.get::<Runs>()?.0.get(&b)
}

pub(crate) fn live_job(ed: &Editor, b: BufferId) -> Option<JobHandle> {
    live_input(ed, b).map(|(job, _)| job)
}

pub(crate) fn live_input(ed: &Editor, b: BufferId) -> Option<(JobHandle, Option<input::Echo>)> {
    run_of(ed, b)
        .filter(|run| run.completion.running())
        .map(|run| (run.job.clone(), run.echo.clone()))
}

pub(crate) fn completion(ed: &Editor, b: BufferId) -> Rc<Completion> {
    run_of(ed, b)
        .map(|run| Rc::clone(&run.completion))
        .unwrap_or_default()
}

fn request_of(ed: &Editor, b: BufferId) -> Option<&CompileRequest> {
    run_of(ed, b)
        .map(|run| &run.request)
        .or_else(|| ed.ext.get::<Remembered>()?.0.get(&b))
}

pub(crate) fn last_request(ed: &Editor, b: BufferId) -> Option<CompileRequest> {
    let mut request = request_of(ed, b)?.clone();
    request.output = Some(b);
    Some(request)
}

#[derive(Default)]
struct Remembered(HashMap<BufferId, CompileRequest>);

/// Keep restored or imported commands until the buffer's first run.
pub(crate) fn remember(ed: &mut Editor, b: BufferId, request: CompileRequest) {
    ed.ext.get_or_default::<Remembered>().0.insert(b, request);
}

#[derive(Default)]
struct Latest(Option<CompileRequest>);

pub(crate) fn latest_request(ed: &Editor) -> Option<CompileRequest> {
    let mut request = ed.ext.get::<Latest>()?.0.clone()?;
    request.output = request.output.filter(|&id| ed.buffers.get(id).is_some());
    Some(request)
}

/// Wait for project trust decisions before launch. A busy buffer requires an asker.
pub async fn start(
    core: &AsyncCx,
    request: CompileRequest,
    asker: Option<Asker>,
) -> Result<BufferId, CmdError> {
    start_with(core, request, asker, false).await
}

/// Among idle buffers for the same project and mode, prefer the one whose last run
/// started most recently. Ask only when the requested buffer and its spares are busy.
pub async fn start_reusing(
    core: &AsyncCx,
    request: CompileRequest,
    asker: Option<Asker>,
) -> Result<BufferId, CmdError> {
    start_with(core, request, asker, true).await
}

async fn start_with(
    core: &AsyncCx,
    mut request: CompileRequest,
    asker: Option<Asker>,
    reuse: bool,
) -> Result<BufferId, CmdError> {
    ask::settled(core, &request.dir, Use::Process(&request.command)).await?;
    learn_default(core, Feature::Compile, &request.dir, &request.command).await?;
    local_time::load(core).await;
    let home = Arc::clone(&request.buffer);
    let (mode, busy) = core.read(|r| {
        let ed = r.editor();
        let mode = buffer::output_mode(ed, &request.mode)?;
        let named = request.destination(ed, mode);
        let target = if reuse {
            idle_buffer(ed, &request, named)
        } else {
            named
        };
        if target != named
            && let Some(spare) = target.and_then(|b| run_of(ed, b))
        {
            request.buffer = Arc::clone(&spare.request.buffer);
        }
        request.output = target;
        Ok::<_, CmdError>((mode, busy_run(ed, target)))
    })??;
    let mut spare = false;
    let mut restart = None;
    if let Some((b, generation)) = busy {
        let name = core.read(|r| {
            r.editor()
                .buffers
                .get(b)
                .map_or_else(|| request.buffer.clone(), |buf| buf.name().clone())
        })?;
        let asker =
            asker.ok_or_else(|| CmdError::user(format!("Cannot have two processes in {name} at once")))?;
        let cancel = asker.cancel.clone();
        if ask_busy(core, asker, &request.mode, b).await? == Busy::Kill {
            // The supervisor finishes stopping the old job even if the restart is cancelled.
            let interrupt = core.keep_interruptible(&cancel);
            ned_core::command::cancellable(&cancel, stop_and_wait(core, b, generation)).await??;
            restart = Some((cancel, interrupt));
        } else {
            spare = true;
            request.output = None;
            request.buffer = core.read(|r| {
                let ed = r.editor();
                Arc::from(request::another_buffer(&request.command, |name| {
                    ed.buffers.by_name(name).is_some()
                        || mode.find(ed, name, request.project.as_deref()).is_some()
                }))
            })?;
        }
    }
    let settings = core.read(|r| Settings::of(r.editor(), &request))?;
    let out_dir = output_dir(core, &request, &settings).await?;
    core.update(|cx| {
        if let Some((cancel, _)) = &restart {
            cancel.check()?;
        }
        let b = start_in(cx, request, out_dir, settings)?;
        if spare {
            cx.editor().ext.get_or_default::<Spares>().0.insert(b, home);
        }
        Ok(b)
    })?
}

/// Return the busy target if no buffer is idle so the caller can offer to stop its job.
fn idle_buffer(ed: &Editor, request: &CompileRequest, named: Option<BufferId>) -> Option<BufferId> {
    let mut best = named.filter(|&b| live_job(ed, b).is_none());
    let spares = ed.ext.get::<Spares>().map(|s| {
        s.0.iter()
            .filter(|&(_, home)| *home == request.buffer)
            .map(|(b, _)| *b)
    });
    for b in spares
        .into_iter()
        .flatten()
        .filter(|&b| Some(b) != named && !buffer::visits_file(ed, b))
    {
        let Some(run) = run_of(ed, b).filter(|run| {
            !run.completion.running()
                && run.request.mode == request.mode
                && run.request.project == request.project
        }) else {
            continue;
        };
        if best
            .and_then(|b| run_of(ed, b))
            .is_none_or(|current| run.order > current.order)
        {
            best = Some(b);
        }
    }
    best.or(named)
}

pub(crate) fn busy_run(ed: &Editor, target: Option<BufferId>) -> Option<(BufferId, u64)> {
    let b = target?;
    let run = run_of(ed, b)?;
    run.completion.running().then_some((b, run.generation))
}

/// Stops the generation the caller chose and waits for both exit and the last output batch.
pub(crate) async fn stop_and_wait(core: &AsyncCx, b: BufferId, generation: u64) -> Result<(), CmdError> {
    let job = core.update(|cx| {
        let job = run_of(cx.editor(), b)
            .filter(|run| run.generation == generation && run.completion.running())?
            .job
            .clone();
        stop(cx, b);
        Some(job)
    })?;
    if let Some(job) = job {
        job.exited().await;
        if wait(core, b, generation).await?.is_none() {
            return Err(CmdError::user("The compilation buffer was closed"));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Busy {
    Kill,
    Another,
}

async fn ask_busy(core: &AsyncCx, asker: Asker, mode: &str, b: BufferId) -> Result<Busy, CmdError> {
    let keys = format!(
        "\\[{BUSY_KILL}] kill and restart, \\[{BUSY_ANOTHER}] another buffer, \\[prompt.abort] cancel "
    );
    loop {
        let mode = mode.to_owned();
        if let KeyAnswer::Answer(answer) = prompt::read_buffer_choice(
            core,
            asker.clone(),
            BUSY_MAP,
            b,
            move |name| format!("A {mode} process is running in {name}: "),
            &keys,
        )
        .await?
        {
            match &*answer {
                BUSY_KILL => return Ok(Busy::Kill),
                BUSY_ANOTHER => return Ok(Busy::Another),
                _ => {}
            }
        }
    }
}

/// Skips glob expansion and WSL default lookup because both require I/O.
pub fn start_now(cx: &mut Cx<'_>, request: CompileRequest) -> Result<BufferId, CmdError> {
    let settings = Settings::of(cx.editor(), &request);
    let out_dir = request.output_dir(|| settings.job_env(&cx.services().env, &request.dir));
    start_in(cx, request, out_dir, settings)
}

/// Reusing the buffer would erase unfinished edits to grep results.
pub(crate) fn check_editing(ed: &Editor, target: Option<BufferId>) -> CmdResult {
    if target.is_some_and(|b| ned_core::list::editable::is_editing(ed, b)) {
        return Err(CmdError::user("Finish editing the results before refreshing"));
    }
    Ok(())
}

pub(crate) fn start_in(
    cx: &mut Cx<'_>,
    request: CompileRequest,
    out_dir: PathBuf,
    settings: Settings,
) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let mode = buffer::output_mode(ed, &request.mode)?;
    let existing = request.destination(ed, mode);
    check_editing(ed, existing)?;
    if let Some((b, _)) = busy_run(ed, existing) {
        return Err(CmdError::user(format!(
            "Cannot have two processes in {} at once",
            ed.buffers.get(b).map_or(&*request.buffer, |buf| buf.name())
        )));
    }
    let started = cx.services().clock.now();
    let running = State::Running(Duration::ZERO);
    let (mut text, mut status_at) = header::text(&request.command, &out_dir, running);
    // Plain `wsl` uses the default distribution even from another distribution's folder.
    if let Some(hint) = wsl::line_hint(Feature::Compile, &request.dir, &request.command) {
        text.insert_str(0, &format!("{hint}\n"));
        status_at += hint.len() + 1;
    }
    let b = buffer::create_in(
        cx,
        OutputSpec {
            name: Arc::clone(&request.buffer),
            dir: out_dir,
            mode: Arc::clone(&request.mode),
            rules: None,
            header: Some(Arc::from(text)),
            history: ned_text::HistoryPolicy::None,
        },
        existing,
        request.project.clone(),
    )?;
    let ed = cx.editor();
    crate::grep::export::detach(ed, b);
    // Size the popup before the first output arrives.
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(StreamsOutput);
    }
    let generation = buffer::output(ed, b).map_or(0, |out| out.generation);
    let profile = settings.profile;
    if let Some(out) = buffer::output_mut(ed, b) {
        out.set_command_unit(request.column_unit());
        out.rich = profile == PtyProfile::Xterm256;
    }
    let view = display_buffer(cx, b, DisplayAction::BottomPopup, DisplayParams::POPUP);
    // The new popup must start at the process mark to follow incoming output.
    buffer::follow_end(cx.editor(), b, view.as_ref().map(std::slice::from_ref));
    let size = pty_size(cx, view);
    let cancel = CancelToken::detached();
    let texts = worker::start(cx, b, cancel.clone())?;
    let (program, args) = shell::command_line_with(
        &cx.services().env,
        &settings.program,
        &settings.command_args,
        &request.command,
    );
    let (io, session) = if PTY_KEEPS_OUTPUT {
        (JobIo::Pty { size, profile }, Session::New)
    } else {
        // Windows pseudoconsoles wrap and redraw messages. Pipes preserve the original output.
        // Use a process group in ned's console so Ctrl-Break reaches the job even under `ned -t`.
        // Ctrl-Break can reach a hidden console only when ned has no console of its own.
        let pipes = JobIo::Pipes {
            stdin: true,
            stdout: Capture::Stream,
            stderr: Capture::MergeIntoStdout,
        };
        (pipes, Session::Group)
    };
    let spec = JobSpec {
        program,
        args,
        // WSL folders run on Windows unless `wsl.run_inside` opts in.
        cwd: wsl::job_dir(Feature::Compile, &request.dir).into_owned(),
        context: ChildContext::Compile,
        extra_env: settings.extra_env,
        io,
        input: None,
        label: request.command.to_string(),
        session,
        owner: Owner::Buffer(b),
        kill: KillPolicy::compile(),
        cancel,
        query_on_exit: true,
    };
    // Strip escapes even when a tool colours its output on a dumb terminal.
    let sink: Box<dyn OutputSink> = Box::new(DecodingSink::new(RichDecoder::default(), texts));
    let (sink, echo): (Box<dyn OutputSink>, _) = if PTY_KEEPS_OUTPUT {
        (sink, None)
    } else {
        let echo = input::Echo::new(sink);
        (Box::new(echo.clone()), Some(echo))
    };
    let job = cx.services().jobs.spawn(spec, sink);
    known_to_api(cx, job.clone());
    header::show(cx, b, status_at, running);
    let ed = cx.editor();
    ed.ext.get_or_default::<Latest>().0 = Some(request.clone());
    ned_core::list::locus::set_last(ed, b);
    let previous =
        run_of(ed, b).and_then(|run| run.completion.status.get().map(|status| (run.generation, status)));
    let key = KeyNames::new(ed, b).key("compile.kill");
    let notice = WorkNotice::say_literal(cx, format!("Running {} ({key} to stop)", request.command));
    let ed = cx.editor();
    let run = Run {
        generation,
        job,
        echo,
        request,
        started,
        order: {
            let count = ed.ext.get_or_default::<RunCount>();
            count.0 += 1;
            count.0
        },
        started_at: asctime(SystemTime::now()),
        ended_at: None,
        status_at,
        completion: Rc::new(Completion {
            status: Cell::new(Some(Status::Running)),
            done: Notify::new(),
        }),
        notice: Some(notice),
        stopping: None,
        previous,
    };
    ed.ext.get_or_default::<Runs>().0.insert(b, run);
    if let Some(remembered) = ed.ext.get_mut::<Remembered>() {
        remembered.0.remove(&b);
    }
    buffer::set_status(ed, b, Status::Running);
    header::follow(cx, b, generation, started);
    cx.emit(
        EventKind::Feature(Arc::from("compile.started")),
        Some(b),
        vec![Value::Handle(Handle::Buffer(b))],
    );
    Ok(b)
}

const PIPE_ENV: [(&str, &str); 2] = [("PYTHONIOENCODING", "utf-8"), ("PYTHONUNBUFFERED", "1")];

/// A marker walk alone does not read the project's files.
pub(crate) fn ready_project(ed: &Editor, dir: &Path) -> Option<Option<ProjectRoot>> {
    cached_root(ed, dir).filter(|root| root.as_ref().is_none_or(|root| settings_ready(ed, root)))
}

fn settings_ready(ed: &Editor, root: &ProjectRoot) -> bool {
    config::files(ed, &root.dir).is_some() || config::policy(ed) == config::Policy::Off
}

/// A detached Lua start has no invocation to interrupt while it waits for the project.
pub(crate) async fn launch_project(core: &AsyncCx, dir: &Path) -> Result<Option<ProjectRoot>, CmdError> {
    let quit = core.invocation().map_or_else(
        || CancelToken::quit_scoped(&core.services().interrupt.quit),
        |inv| inv.cancel,
    );
    let _activity = RunningActivity::begin_for(
        core,
        "project.root",
        format!("Finding project for {}", ned_platform::path::shown(dir)),
        Some(&quit),
    )?;
    let mut project = match core.read(|r| cached_root(r.editor(), dir))? {
        Some(root) => root,
        None => ned_core::command::cancellable(&quit, find_root(core, dir)).await??,
    };
    if let Some(root) = &mut project
        && !core.read(|r| settings_ready(r.editor(), root))?
    {
        let files = ned_core::command::cancellable(&quit, config::load(core, root)).await??;
        root.name = core.read(|r| config::name(r.editor(), &files))?;
    }
    quit.check()?;
    Ok(project)
}

/// The shell, profile and environment belong to the directory where the shell starts.
/// A leading `cd` changes only where to look for files named in the output.
#[derive(Default)]
pub(crate) struct Settings {
    program: Arc<str>,
    command_args: Vec<Arc<str>>,
    profile: PtyProfile,
    extra_env: Vec<(OsString, Option<OsString>)>,
}

fn setting<T: OptValue>(ed: &Editor, key: Opt<T>, scope: &OptScope) -> T {
    ed.reg
        .options
        .id(key.name)
        .and_then(|id| T::from_value(&store::effective(ed, id, scope)))
        .unwrap_or_else(key.default)
}

impl Settings {
    pub(crate) fn of(ed: &Editor, request: &CompileRequest) -> Self {
        let project = cached_root(ed, &request.dir).flatten();
        let mode = ned_core::mode::named(ed, &request.mode);
        let scope = match (project, mode) {
            (Some(root), Some(mode)) => OptScope::ProjectMode(root.dir, mode),
            (Some(root), None) => OptScope::Project(root.dir),
            (None, Some(mode)) => OptScope::Mode(mode),
            (None, None) => OptScope::Global,
        };
        let profile = request.profile.unwrap_or_else(|| {
            if setting(ed, rich::RICH, &scope) {
                PtyProfile::Xterm256
            } else {
                PtyProfile::Dumb
            }
        });
        let mut extra_env = Vec::new();
        if !PTY_KEEPS_OUTPUT {
            // Python on pipes needs UTF-8 and unbuffered output. The job's settings take precedence.
            extra_env.extend(
                PIPE_ENV
                    .iter()
                    .map(|(name, value)| (OsString::from(name), Some(OsString::from(value)))),
            );
        }
        extra_env.extend(config::environment(ed, &request.dir));
        extra_env.extend(
            setting(ed, ENVIRONMENT, &project_scope(ed, &request.dir))
                .iter()
                .filter_map(|s| env_entry(s)),
        );
        Self {
            program: setting(ed, shell::PROGRAM, &scope),
            command_args: setting(ed, shell::COMMAND_ARGS, &scope),
            profile,
            extra_env,
        }
    }

    pub(crate) fn job_env(&self, env: &EnvPolicy, dir: &Path) -> Vec<(OsString, OsString)> {
        let mut vars = if PTY_KEEPS_OUTPUT {
            env.build_for_pty(ChildContext::Compile, self.profile, &self.extra_env)
        } else {
            env.build(ChildContext::Compile, &self.extra_env)
        };
        if ned_platform::fs::ssh::is_remote(dir) {
            // Only explicit overrides reach the host. Leave its home to RemoteName::host_path.
            let home = self
                .extra_env
                .iter()
                .rev()
                .find(|(name, _)| name == "HOME")
                .and_then(|(_, value)| value.clone())
                .unwrap_or_else(|| "~".into());
            vars.push(("HOME".into(), home));
        }
        vars
    }
}

fn project_scope(ed: &Editor, dir: &Path) -> OptScope {
    cached_root(ed, dir)
        .flatten()
        .map_or(OptScope::Global, |root| OptScope::Project(root.dir))
}

/// `terminal.run` takes an explicit argv and applies its own project environment first.
pub(crate) fn terminal_options(
    ed: &Editor,
    env: &EnvPolicy,
    dir: &Path,
    command: &str,
) -> (Vec<OsString>, Vec<Arc<str>>) {
    let scope = project_scope(ed, dir);
    let (program, args) = shell::command_line_with(
        env,
        &setting(ed, shell::PROGRAM, &scope),
        &setting(ed, shell::COMMAND_ARGS, &scope),
        command,
    );
    (
        std::iter::once(program).chain(args).collect(),
        setting(ed, ENVIRONMENT, &scope),
    )
}

pub(crate) async fn output_dir(
    core: &AsyncCx,
    request: &CompileRequest,
    settings: &Settings,
) -> Result<PathBuf, CmdError> {
    let env = || settings.job_env(&core.services().env, &request.dir);
    if request::starts_with_cd(&request.command)
        && let Some(pattern) = request::cd_glob(&request.command, &request.dir, &env())
    {
        let _activity = ned_core::redisplay::modeline::RunningActivity::begin(
            core,
            "compile.directory",
            format!("Resolving build directory for {}", request.command),
        )?;
        let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
        let cancel = core
            .invocation()
            .map_or_else(CancelToken::detached, |inv| inv.cancel.clone());
        let matches = tokio::select! {
            biased;
            () = quit.cancelled() => return Err(CmdError::Cancelled),
            () = cancel.cancelled() => return Err(CmdError::Cancelled),
            paths = expand(core, &pattern) => paths,
        };
        if let [one] = matches.as_slice() {
            let rest = output::after_cd(&request.command);
            return Ok(output::cd_target(rest, one, &env()).unwrap_or_else(|| one.clone()));
        }
    }
    Ok(request.output_dir(env))
}

/// Two matches rule out a unique expansion. Only an explicit leading dot matches a hidden name.
async fn expand(core: &AsyncCx, pattern: &Path) -> Vec<PathBuf> {
    let vfs = Arc::clone(&core.services().vfs);
    let mut found = vec![PathBuf::new()];
    for part in pattern.components() {
        let name = part.as_os_str();
        let glob = name
            .to_str()
            .filter(|n| output::is_glob(n))
            .and_then(|n| GlobBuilder::new(n).literal_separator(true).build().ok())
            .map(|glob| glob.compile_matcher());
        let Some(glob) = glob else {
            found.iter_mut().for_each(|path| path.push(name));
            continue;
        };
        let dotted = name.as_encoded_bytes().first() == Some(&b'.');
        let mut next = Vec::new();
        for dir in &found {
            let Ok(entries) = vfs.list_dir(dir).await else {
                continue;
            };
            next.extend(
                entries
                    .iter()
                    .filter(|e| dotted || e.name.as_encoded_bytes().first() != Some(&b'.'))
                    .filter(|e| glob.is_match(&e.name))
                    .map(|e| dir.join(&e.name)),
            );
        }
        if next.len() > GLOB_DIRS {
            return Vec::new();
        }
        found = next;
    }
    let mut existing = Vec::new();
    for path in found {
        if vfs.stat(&path).await.is_ok() {
            existing.push(path);
            if existing.len() == 2 {
                break;
            }
        }
    }
    existing
}

/// Reserve one row for the window's mode line.
fn pty_size(cx: &mut Cx<'_>, view: Option<ViewId>) -> PtySize {
    let metrics = cx.services().metrics.load();
    let cells = view.and_then(|v| cells_of(cx.editor(), v, &metrics));
    let (cols, rows) = cells.map_or(DEFAULT_SIZE, |c| {
        let cols = u16::try_from(c.cols).unwrap_or(u16::MAX).max(1);
        let rows = u16::try_from(c.rows.saturating_sub(1)).unwrap_or(u16::MAX).max(1);
        (cols, rows)
    });
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// Keeps the run and its output live until the supervisor reports its exit.
fn stop(cx: &mut Cx<'_>, b: BufferId) {
    let Some(run) = run_of(cx.editor(), b).filter(|r| r.completion.running() && r.stopping.is_none()) else {
        return;
    };
    let generation = run.generation;
    let subject = format!("Stopping {}", run.request.command);
    run.job.terminate();
    let work = WorkerActivity::begin(cx, subject, None);
    if let Some(run) = cx
        .editor()
        .ext
        .get_mut::<Runs>()
        .and_then(|runs| runs.0.get_mut(&b))
    {
        run.stopping = Some(work);
    }
    tick(cx, b, generation);
}

pub(crate) fn exited(cx: &mut Cx<'_>, b: BufferId, generation: u64, exit: ExitInfo) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let Some(run) = ed
        .ext
        .get_mut::<Runs>()
        .and_then(|runs| runs.0.get_mut(&b))
        .filter(|run| run.generation == generation && run.completion.running())
    else {
        return;
    };
    let message = run.job.start_error().map_or_else(
        || exit_message(exit.status, exit.core_dumped),
        ned_proc::output::launch_reason,
    );
    let status = match exit.status {
        ExitStatus::Code(code) => Status::Exited(code),
        ExitStatus::Signal(signal) => Status::Signaled(signal),
        ExitStatus::NotStarted => Status::NotStarted,
    };
    // Lua reports a stop request as `stopped` even if the process returned an exit code or signal.
    let completion = Rc::clone(&run.completion);
    completion.status.set(Some(if run.stopping.take().is_some() {
        Status::Idle
    } else {
        status
    }));
    run.ended_at = Some(asctime(SystemTime::now()));
    run.notice = None;
    let mode = Arc::clone(&run.request.mode);
    let status_at = run.status_at;
    let elapsed = now.saturating_duration_since(run.started);
    let footer = buffer::footer(&mode, &message, &asctime(SystemTime::now()), elapsed);
    buffer::write_footer(cx, b, &footer);
    let state = match exit.status {
        ExitStatus::Code(0) => State::Finished(elapsed),
        ExitStatus::Code(code) => State::Exited(code, elapsed),
        ExitStatus::Signal(signal) => State::signaled(signal, elapsed),
        ExitStatus::NotStarted => State::NotStarted,
    };
    header::show(cx, b, status_at, state);
    let ed = cx.editor();
    buffer::set_status(ed, b, status);
    let said = format!("{} {message}", buffer::mode_name(&mode));
    ed.message_literal(said.clone());
    cx.emit(
        EventKind::Feature(Arc::from("compile.finished")),
        Some(b),
        vec![Value::Handle(Handle::Buffer(b)), Value::Str(Arc::from(said))],
    );
    completion.done.notify_waiters();
}

pub(crate) fn tick(cx: &mut Cx<'_>, b: BufferId, generation: u64) -> bool {
    let now = cx.services().clock.now();
    let Some(run) =
        run_of(cx.editor(), b).filter(|run| run.generation == generation && run.completion.running())
    else {
        return false;
    };
    let (status_at, elapsed) = (run.status_at, now.saturating_duration_since(run.started));
    let state = if run.stopping.is_some() {
        State::Stopping(elapsed)
    } else {
        State::Running(elapsed)
    };
    header::show(cx, b, status_at, state);
    true
}

fn run_note(ed: &Editor, b: BufferId) -> Option<String> {
    let run = run_of(ed, b)?;
    let mode = buffer::mode_name(&run.request.mode);
    let exit = match run.completion.status.get() {
        Some(Status::Running) => "running".to_owned(),
        Some(Status::Idle) | None => "stopped".to_owned(),
        Some(Status::NotStarted) => "failed to start".to_owned(),
        Some(Status::Exited(code)) => code.to_string(),
        Some(Status::Signaled(signal)) => format!("signal {signal}"),
    };
    let rows = [
        ("command", run.request.command.to_string()),
        ("directory", run.request.dir.display().to_string()),
        (
            "ended",
            run.ended_at.clone().unwrap_or_else(|| "not yet".to_owned()),
        ),
        ("exit", exit),
    ];
    let mut note = format!("{mode} started at {}\n", run.started_at);
    for (name, value) in rows {
        note.push_str(&format!("  {name:<12}{value}\n"));
    }
    Some(note)
}

/// Only the current and previous generations are available. A stopped run returns [`Status::Idle`].
/// Calling from an editor update fails.
pub async fn wait(core: &AsyncCx, b: BufferId, generation: u64) -> Result<Option<Status>, CmdError> {
    let state = core.read(|r| {
        run_of(r.editor(), b).map(|run| (run.generation, run.previous, Rc::clone(&run.completion)))
    })?;
    let Some((current, previous, completion)) = state else {
        return Ok(None);
    };
    if current != generation {
        return Ok(previous
            .filter(|(g, _)| *g == generation)
            .map(|(_, status)| status));
    }
    Ok(completion.wait().await)
}

pub fn exit_message(status: ExitStatus, core_dumped: bool) -> String {
    match status {
        ExitStatus::Code(0) => "finished".to_owned(),
        ExitStatus::Code(code) => format!("exited abnormally with code {code}"),
        ExitStatus::Signal(signal) if core_dumped => format!("{} (core dumped)", signal_message(signal)),
        ExitStatus::Signal(signal) => signal_message(signal),
        ExitStatus::NotStarted => "failed to start".to_owned(),
    }
}

pub(crate) enum Target {
    Running,
    /// A delayed scripted reply must fail if its intended run has finished.
    Last,
}

/// A compilation owns its process commands even after an import or restore. From other buffers
/// prefer the locus list among eligible jobs, then the most recently started one.
pub(crate) fn target_buffer(ed: &Editor, current: Option<BufferId>, target: Target) -> Option<BufferId> {
    if let Some(b) = current.filter(|b| request_of(ed, *b).is_some()) {
        return Some(b);
    }
    let preferred = ned_core::list::locus::find_buffer(ed, current);
    let runs = &ed.ext.get::<Runs>()?.0;
    runs.iter()
        .filter(|(_, run)| matches!(target, Target::Last) || run.completion.running())
        .max_by_key(|(b, run)| (Some(**b) == preferred, run.order))
        .map(|(b, _)| *b)
}

/// On Unix the process group gets SIGINT, then SIGKILL after a second if still running.
fn kill(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let b = target_buffer(ed, Some(inv.buffer), Target::Running)
        .ok_or_else(|| CmdError::user("No compilation buffer"))?;
    live_job(ed, b).ok_or_else(|| CmdError::user("The compilation process is not running"))?;
    stop(cx, b);
    Ok(())
}

fn forget(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    if let Some(run) = ed.ext.get_mut::<Runs>().and_then(|runs| runs.0.remove(b))
        && run.completion.running()
    {
        run.job.terminate();
        run.completion.status.set(None);
        run.completion.done.notify_waiters();
    }
    if let Some(remembered) = ed.ext.get_mut::<Remembered>() {
        remembered.0.remove(b);
    }
    if let Some(spares) = ed.ext.get_mut::<Spares>() {
        spares.0.remove(b);
    }
    Ok(Value::Nil)
}

/// Outside a list, `locus.next` uses the compilation most recently started or selected.
fn shown(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let b = ed
        .focused_frame()
        .and_then(|frame| ed.focused_view(frame))
        .and_then(|view| ed.views.get(view))
        .map(|view| view.buffer);
    if let Some(b) = b.filter(|b| run_of(ed, *b).is_some())
        && ned_core::list::locus::find_buffer(ed, None) != Some(b)
    {
        ned_core::list::locus::set_last(ed, b);
    }
    Ok(Value::Nil)
}

pub(crate) fn subscribe(
    reg: &mut Registrar<'_>,
    kind: EventKind,
    kinds: BufferKinds,
    callback: fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>,
) {
    let owner = reg.unit();
    subscribe_with(
        reg,
        Subscription {
            id: ned_base::SubId::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(callback)),
            owner,
        },
        SubOptions {
            kinds: Some(kinds),
            about: None,
        },
    );
}

/// Import into a fresh buffer to avoid disrupting a concurrent compile.
fn import_command(cx: &mut Cx<'_>, command: ned_core::term::CommandOutput) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let mode = buffer::output_mode(ed, buffer::COMPILATION_MODE)?;
    let name = request::another_buffer(&command.line, |name| {
        ed.buffers.by_name(name).is_some() || mode.find(ed, name, None).is_some()
    });
    let request = CompileRequest {
        unconfirmed: true,
        ..CompileRequest::new(&command.line, command.dir.clone(), &name)
    };
    let out_dir = output::terminal_dir(&command.line, &command.dir);
    let message = command.exit.map_or_else(
        || "finished (status unknown)".to_owned(),
        |code| exit_message(ExitStatus::Code(code), false),
    );
    let duration = command.elapsed.unwrap_or_default();
    let state = match command.exit {
        Some(0) => State::Finished(duration),
        Some(code) => State::Exited(code, duration),
        None => State::FinishedUnknown,
    };
    let (header, status_at) = header::text(&command.line, &out_dir, state);
    let b = buffer::create(
        cx,
        OutputSpec {
            name: Arc::clone(&request.buffer),
            dir: out_dir,
            mode: Arc::clone(&request.mode),
            rules: None,
            header: Some(Arc::from(header)),
            history: ned_text::HistoryPolicy::None,
        },
    )?;
    if let Some(out) = buffer::output_mut(cx.editor(), b) {
        out.set_command_unit(request.column_unit());
    }
    header::show(cx, b, status_at, state);
    let ended = asctime(command.ended);
    let footer = match command.elapsed {
        Some(elapsed) => buffer::footer(&request.mode, &message, &ended, elapsed),
        None => format!("{} {message} at {ended}", buffer::mode_name(&request.mode)),
    };
    buffer::append(cx, b, &command.output)?;
    buffer::finish(cx, b, Some(&footer))?;
    if let Some(code) = command.exit {
        buffer::set_status(cx.editor(), b, Status::Exited(code));
    }
    cx.editor().ext.get_or_default::<Latest>().0 = Some(request.clone());
    remember(cx.editor(), b, request);
    ned_core::list::locus::set_last(cx.editor(), b);
    ned_core::list::target::show(cx, b, ned_core::list::Visit::Here)?;
    cx.editor()
        .message_literal(format!("Imported terminal output into {name}"));
    Ok(b)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.extension(ned_core::term::ImportCommandOutput(import_command));
    reg.command(CommandDef::anywhere(
        "compile.kill",
        "Interrupt the compilation and force it to stop if it keeps running.",
        Handler::Sync(kill),
    ))?;
    choice::install_map(reg, BUSY_MAP);
    reg.command(choice::answer(
        StaticPlace::States(&["question:compile-running"]),
        BUSY_KILL,
        "In the question a compile (`compile.project`) asks when every compilation buffer it may use is \
         running: stop the compilation in its buffer and run the new one there.",
    ))?;
    reg.command(choice::answer(
        StaticPlace::States(&["question:compile-running"]),
        BUSY_ANOTHER,
        "In the question a compile (`compile.project`) asks when every compilation buffer it may use is \
         running: run the new one in another buffer, named after the command's first word.",
    ))?;
    ned_core::help::define_buffer_note(reg, run_note);
    subscribe(reg, EventKind::BufferKilled, BufferKinds::SPECIAL, forget);
    subscribe(reg, EventKind::CommandPost, BufferKinds::all(), shown);
    subscribe(reg, EventKind::FocusChanged, BufferKinds::all(), shown);
    Ok(())
}

pub mod local_time {
    use std::time::SystemTime;

    use ned_core::AsyncCx;
    use ned_core::runtime::services;
    use ned_platform::time;

    /// Early Lua runs use UTC until the local zone loads.
    pub fn asctime(t: SystemTime) -> String {
        time::current_time_string(time::local().unwrap_or(&time::UTC), t)
    }

    pub(super) async fn load(core: &AsyncCx) {
        services::local_zone(&core.services().cpu).await;
    }
}

/// Builds count as user commands so `ned -c` and `ned FILE` can call ned as the user.
fn known_to_api(cx: &mut Cx<'_>, job: JobHandle) {
    let Some(roles) = ned_api::server::identity::roles(cx.editor()) else {
        return;
    };
    cx.spawn(
        ned_core::runtime::TaskScope::Detached,
        "compile.api_role",
        move |_| {
            Box::pin(async move {
                if let Ok(pid) = job.started().await {
                    roles.register_command(pid);
                    job.exited().await;
                    roles.forget(pid);
                }
            })
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cmd_build_keeps_the_literal_directory_for_relative_results() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        for file in ["build[1]/main.cpp", "build1/main.cpp"] {
            h.fixture().write(file, "alpha\n").unwrap();
        }
        let command = "cd /d build[1] && rg -n -H alpha main.cpp";
        let request = CompileRequest::new(command, h.path(""), "grep");
        let dir = h.run("directory", |core| async move {
            output_dir(&core, &request, &Settings::default()).await.unwrap()
        });
        assert_eq!(dir, Some(h.path("build[1]")));
    }

    #[test]
    fn a_remote_build_changes_directory_on_its_own_host() {
        let env = EnvPolicy::new([("HOME".into(), "/local/user".into())]);
        let settings = Settings {
            extra_env: vec![env_entry("BUILD=/srv/build").unwrap()],
            ..Settings::default()
        };
        for (command, expected) in [
            ("cd $BUILD && make", "/srv/build"),
            ("cd /opt/build; make", "/opt/build"),
            ("cd ~/build; make", "/home/dev/build"),
            ("cd; make", "/home/dev"),
            ("cd $HOME/build; make", "/home/dev/build"),
            ("cd ../../src; make", "/src"),
        ] {
            let request = CompileRequest::new(command, "/ssh:h:/work".into(), "compile");
            let dir = request.output_dir(|| settings.job_env(&env, &request.dir));
            let name = ned_platform::fs::ssh::RemoteName::parse(&dir).expect("still remote");
            assert_eq!(name.prefix(), "/ssh:h:");
            assert_eq!(
                name.host_path(Path::new("/home/dev")),
                Path::new(expected),
                "{command}"
            );
        }
    }
}
