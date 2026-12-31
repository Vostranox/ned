// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned.compile` starts output runs in Lua call order even when project settings or a
//! leading `cd` glob require asynchronous lookup. Named buffers also need project settings.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use ned_base::{BufferId, CancelToken, ColumnUnit, Prio};
use ned_core::command::dispatch::{ResolvedCall, run_outermost};
use ned_core::command::invocation::{InvokeOrigin, Prefix};
use ned_core::files::wsl::learn_default;
use ned_core::project::ProjectRoot;
use ned_core::project::ask::{self, Ready, Use};
use ned_core::project::config;
use ned_core::project::root::{cached_root, find_root};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::{AsyncCx, CmdError, CmdFlags, Cx, Editor};
use ned_display::KeySeq;
use ned_lua::LuaModule;
use ned_lua::api::buffer::Buffer;
use ned_lua::error::from_kinded;
use ned_lua::mlua::{self, Lua, Table, UserData, UserDataMethods};
use ned_lua::module::{cancellable, task_cancel};
use ned_platform::remote::wsl::{self, Feature};
use ned_search::locus::{ColumnSource, Origin, RuleSpec, Severity};
use tokio::sync::Notify;

use crate::buffer::Status;
use crate::request::{self, CompileRequest};
use crate::{input, prompt, run};

const STUBS: &str = r#"
class ned.CompileRun -- A compilation started by `ned.compile.run`.
afn ned.CompileRun:wait(): {code?: integer, signal?: integer, ok: boolean, stopped?: boolean} -- Returns the exit code or signal, `stopped` on a stop request, or `ok = false` if launch failed. For a terminal, waits only for `terminal.run` to return.
fn ned.CompileRun:buffer(): ned.Buffer? -- Its output buffer; nil until it started (a run waiting for its project root or its `cd` directory) and for a run in a terminal.
fn ned.compile.run(spec: {command: string, cwd?: string, buffer?: string, mode?: string, profile?: "dumb", terminal?: boolean}): ned.CompileRun -- Starts a compilation without asking, in the buffer of its project; a run going in that buffer stops. `mode` selects a compilation mode such as `results`. `terminal` runs it in a terminal buffer (`terminal.run`).
fn ned.compile.send_input(text: string) -- Writes a line to the running compilation of the current buffer or of the last one.
fn ned.compile.rule(spec: {name: string, regex: string, severity?: "error"|"warning"|"info", link?: string, unit?: "byte"|"char"|"utf16"|"display"}) -- Adds a locus rule before the built-in ones; groups `file`, `line`, `col`, `eline`, `ecol`, `warn`, `info`.
"#;

const RUN_KEYS: [&str; 6] = ["command", "cwd", "buffer", "mode", "profile", "terminal"];

struct CompileModule;

impl LuaModule for CompileModule {
    fn name(&self) -> &'static str {
        "compile"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set("run", lua.create_function(run)?)?;
        table.set("send_input", lua.create_function(send_input)?)?;
        table.set("rule", lua.create_function(rule)?)
    }

    fn stubs(&self) -> &'static str {
        STUBS
    }
}

#[derive(Clone, Debug)]
enum Start {
    /// Its buffer and its own result, even after the buffer is reused.
    Output(BufferId, Rc<run::Completion>),
    Terminal,
    Failed(CmdError),
}

#[derive(Default)]
struct Started {
    start: RefCell<Option<Start>>,
    ready: Notify,
}

impl Started {
    fn set(&self, start: Start) {
        *self.start.borrow_mut() = Some(start);
        self.ready.notify_waiters();
    }

    async fn get(&self) -> Start {
        loop {
            let ready = self.ready.notified();
            if let Some(start) = self.start.borrow().clone() {
                return start;
            }
            ready.await;
        }
    }
}

struct CompileRun(Rc<Started>);

#[derive(Default)]
struct LastStart(Weak<Started>);

impl LastStart {
    fn enqueue(&mut self, started: &Rc<Started>) -> Option<Rc<Started>> {
        std::mem::replace(&mut self.0, Rc::downgrade(started))
            .upgrade()
            .filter(|before| before.start.borrow().is_none())
    }
}

impl UserData for CompileRun {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("buffer", |_, this, ()| {
            Ok(match &*this.0.start.borrow() {
                Some(Start::Output(b, _)) => Some(Buffer::new(*b)),
                _ => None,
            })
        });
        methods.add_async_method("wait", |lua, this, ()| wait(lua, Rc::clone(&this.0)));
    }
}

fn door(lua: &Lua) -> mlua::Result<AsyncCx> {
    ned_lua::module::core(lua)
}

struct RunSpec {
    command: String,
    cwd: Option<String>,
    buffer: Option<String>,
    mode: String,
    terminal: bool,
    profile: Option<ned_proc::PtyProfile>,
}

impl RunSpec {
    fn of(table: &Table) -> mlua::Result<RunSpec> {
        for pair in table.pairs::<String, mlua::Value>() {
            let (key, _) = pair?;
            if !RUN_KEYS.contains(&key.as_str()) {
                return Err(mlua::Error::runtime(format!(
                    "ned.compile.run: unknown key `{key}`"
                )));
            }
        }
        let profile: Option<String> = table.get("profile")?;
        if profile.as_deref().is_some_and(|p| p != "dumb") {
            return Err(mlua::Error::runtime(
                "ned.compile.run: only the `dumb` profile is available",
            ));
        }
        Ok(RunSpec {
            profile: profile.map(|_| ned_proc::PtyProfile::Dumb),
            command: table.get("command")?,
            cwd: table.get("cwd")?,
            buffer: table.get("buffer")?,
            mode: table
                .get::<Option<String>>("mode")?
                .unwrap_or_else(|| crate::buffer::COMPILATION_MODE.to_owned()),
            terminal: table.get::<Option<bool>>("terminal")?.unwrap_or(false),
        })
    }

    fn request(&self, dir: PathBuf, project: Option<ProjectRoot>) -> CompileRequest {
        let mut request = match &self.buffer {
            Some(name) => CompileRequest::new(&self.command, dir, name),
            None => CompileRequest::automatic(&self.command, dir, project),
        };
        request.mode = self.mode.as_str().into();
        request.profile = self.profile;
        request
    }
}

fn run(lua: &Lua, table: Table) -> mlua::Result<CompileRun> {
    let spec = RunSpec::of(&table)?;
    let started = Rc::new(Started::default());
    door(lua)?
        .update(|cx| start(cx, spec, &started))
        .map_err(from_kinded)?
        .map_err(from_kinded)?;
    Ok(CompileRun(started))
}

/// Recording a refusal wakes later runs waiting for this one.
fn start(cx: &mut Cx<'_>, spec: RunSpec, started: &Rc<Started>) -> Result<(), CmdError> {
    let result = start_or_defer(cx, spec, started);
    if let Err(err) = &result {
        started.set(Start::Failed(err.clone()));
    }
    result
}

fn start_or_defer(cx: &mut Cx<'_>, spec: RunSpec, started: &Rc<Started>) -> Result<(), CmdError> {
    let ed = cx.editor();
    let dir = spec.cwd.as_ref().map_or_else(
        || {
            let view = ned_core::list::target::selected_window(ed).unwrap_or_default();
            ned_core::view::buffer_dir(ed, view)
        },
        PathBuf::from,
    );
    if spec.terminal {
        return in_terminal(cx, &spec.command, &dir, started);
    }
    let mode = crate::buffer::output_mode(ed, &spec.mode)?;
    let ready = cached_root(ed, &dir)
        .filter(|root| root.as_ref().is_none_or(|root| settings_ready(ed, root)))
        .map(|root| spec.request(dir.clone(), root));
    if ready.is_none()
        && let Some(name) = &spec.buffer
    {
        // Refuse an edit in progress before deferring a named run.
        run::check_editing(ed, mode.find(ed, name, None))?;
    }
    let before = ed.ext.get_or_default::<LastStart>().enqueue(started);
    let busy = ready
        .as_ref()
        .is_some_and(|request| run::busy_run(ed, request.destination(ed, mode)).is_some());
    let glob = ready.as_ref().is_some_and(|request| {
        request::starts_with_cd(&spec.command) && {
            let settings = run::Settings::of(cx.editor(), request);
            request::cd_glob(&spec.command, &dir, &settings.job_env(&cx.services().env, &dir)).is_some()
        }
    });
    let lookup = ready
        .as_ref()
        .is_some_and(|request| wsl::line_needs_default(Feature::Compile, &request.dir, &request.command));
    match ready {
        Some(request) if !glob && !lookup && before.is_none() && !busy => {
            match ask::ready(cx, &request.dir, &Use::Process(&request.command)) {
                Ready::Now => {
                    let b = run::start_now(cx, request)?;
                    started.set(output_start(cx, b));
                }
                // Either answer to the project trust prompt lets the run start.
                Ready::Asking(asking) => {
                    let (later, stopped) = (Rc::clone(started), Rc::clone(started));
                    asking.then_or(
                        cx,
                        move |cx| {
                            let start = run::start_now(cx, request)
                                .map_or_else(Start::Failed, |b| output_start(cx, b));
                            later.set(start);
                        },
                        move |_| stopped.set(Start::Failed(CmdError::Cancelled)),
                    );
                }
            }
        }
        ready => {
            let later = Rc::clone(started);
            cx.spawn(TaskScope::Detached, "compile-run", move |core| {
                Box::pin(async move {
                    if let Some(before) = before {
                        before.get().await;
                    }
                    let start = start_later(&core, spec, dir, ready)
                        .await
                        .unwrap_or_else(Start::Failed);
                    later.set(start);
                })
            });
        }
    }
    Ok(())
}

fn output_start(cx: &mut Cx<'_>, b: BufferId) -> Start {
    Start::Output(b, run::completion(cx.editor(), b))
}

/// A marker walk alone does not read the project's files.
fn settings_ready(ed: &Editor, root: &ProjectRoot) -> bool {
    config::files(ed, &root.dir).is_some() || config::policy(ed) == config::Policy::Off
}

/// A detached Lua start has no invocation to interrupt while it waits for the project.
async fn launch_project(core: &AsyncCx, dir: &Path) -> Result<Option<ProjectRoot>, CmdError> {
    let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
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

async fn start_later(
    core: &AsyncCx,
    spec: RunSpec,
    dir: PathBuf,
    ready: Option<CompileRequest>,
) -> Result<Start, CmdError> {
    let request = match ready {
        Some(request) => request,
        None => {
            let project = launch_project(core, &dir).await?;
            spec.request(dir, project)
        }
    };
    ask::settled(core, &request.dir, Use::Process(&request.command)).await?;
    learn_default(core, Feature::Compile, &request.dir, &request.command).await?;
    let settings = core.read(|r| run::Settings::of(r.editor(), &request))?;
    let out_dir = run::output_dir(core, &request, &settings).await?;
    let busy = core.read(|r| {
        let ed = r.editor();
        let mode = crate::buffer::output_mode(ed, &request.mode)?;
        Ok::<_, CmdError>(run::busy_run(ed, request.destination(ed, mode)))
    })??;
    if let Some((b, generation)) = busy {
        run::stop_and_wait(core, b, generation).await?;
    }
    core.update(|cx| {
        let b = run::start_in(cx, request, out_dir, settings)?;
        Ok(output_start(cx, b))
    })?
}

fn in_terminal(
    cx: &mut Cx<'_>,
    command: &str,
    dir: &std::path::Path,
    started: &Rc<Started>,
) -> Result<(), CmdError> {
    let env = std::sync::Arc::clone(&cx.services().env);
    let ed = cx.editor();
    // Without `ned-term`, the `terminal.run` placeholder runs nothing.
    let id = ed
        .reg
        .commands
        .id("terminal.run")
        .filter(|&id| {
            ed.reg
                .commands
                .get(id)
                .is_some_and(|def| !def.flags.contains(CmdFlags::PLACEHOLDER))
        })
        .ok_or_else(|| CmdError::user("terminal.run is not available yet"))?;
    let place = ned_core::list::target::selected_window(ed).zip(ed.focused_frame());
    let (view, frame) = place.ok_or_else(|| CmdError::user("No window to run the command in"))?;
    let buffer = ed.views.get(view).map(|v| v.buffer).unwrap_or_default();
    let (program, args) = ned_core::shell::command_line(ed, &env, buffer, command);
    let argv = prompt::argv_of(program, args);
    let call = ResolvedCall {
        command: id,
        keys: KeySeq::Keys(std::iter::empty().collect()),
        origin: InvokeOrigin::Lua,
        input: Default::default(),
        args: Some(prompt::terminal_args(ed, &argv, dir)),
        prefix: Some(Prefix::default()),
        shift_translated: false,
        frame,
        view,
        press: None,
    };
    let before = ed.ext.get_or_default::<LastStart>().enqueue(started);
    let later = Rc::clone(started);
    cx.spawn(TaskScope::Detached, "compile-terminal", move |core| {
        Box::pin(async move {
            if let Some(before) = before {
                before.get().await;
            }
            let start = match run_outermost(&core, call).await {
                Ok(_) => Start::Terminal,
                Err(err) => Start::Failed(err),
            };
            later.set(start);
        })
    });
    Ok(())
}

/// `run:wait()` reports the output run's status or the result of launching the terminal.
async fn wait(lua: Lua, started: Rc<Started>) -> mlua::Result<Table> {
    let result = lua.create_table()?;
    let cancel = task_cancel(&lua)?;
    let completion = match cancellable(&cancel, started.get()).await? {
        Start::Output(_, completion) => completion,
        Start::Terminal => {
            result.set("ok", true)?;
            return Ok(result);
        }
        Start::Failed(err) => return Err(from_kinded(err)),
    };
    let status = cancellable(&cancel, completion.wait()).await?;
    match status {
        Some(Status::Exited(code)) => {
            result.set("code", code)?;
            result.set("ok", code == 0)?;
        }
        Some(Status::Signaled(signal)) => {
            result.set("signal", signal)?;
            result.set("ok", false)?;
        }
        Some(Status::Idle) => {
            result.set("stopped", true)?;
            result.set("ok", false)?;
        }
        Some(Status::NotStarted | Status::Running) | None => result.set("ok", false)?,
    }
    Ok(result)
}

fn send_input(lua: &Lua, text: String) -> mlua::Result<()> {
    let core = door(lua)?;
    let job = core
        .update(|cx| {
            let ed = cx.editor();
            let current = ned_core::list::target::selected_window(ed)
                .and_then(|v| ed.views.get(v))
                .map(|v| v.buffer);
            let b = run::target_buffer(ed, current, run::Target::Last)?;
            input::sender(ed, b)
        })
        .map_err(from_kinded)?;
    let to = job.ok_or_else(|| mlua::Error::runtime("No compilation process is running"))?;
    input::write_line(&core, &to, &text).map_err(from_kinded)
}

fn rule(lua: &Lua, spec: Table) -> mlua::Result<()> {
    let severity = match spec.get::<Option<String>>("severity")?.as_deref() {
        None => None,
        Some("error") => Some(Severity::Error),
        Some("warning") => Some(Severity::Warning),
        Some("info") => Some(Severity::Info),
        Some(other) => return Err(mlua::Error::runtime(format!("unknown severity `{other}`"))),
    };
    let unit = match spec.get::<Option<String>>("unit")?.as_deref() {
        None => None,
        Some("byte") => Some(ColumnUnit::Byte),
        Some("char") => Some(ColumnUnit::Char),
        Some("utf16") => Some(ColumnUnit::Utf16),
        Some("display") => Some(ned_search::locus::columns::DISPLAY8),
        Some(other) => return Err(mlua::Error::runtime(format!("unknown column unit `{other}`"))),
    };
    let rule = RuleSpec {
        name: spec.get("name")?,
        regex: spec.get("regex")?,
        severity,
        link: spec.get("link")?,
        column: ColumnSource::Group,
        unit,
        highlights: Vec::new(),
        origin: Origin::User,
    };
    door(lua)?
        .update(|cx| {
            let ed = cx.editor();
            let (unit, _) = ned_lua::module::owner(lua, ed)?;
            request::register_rule(ed, rule, Some(unit)).map_err(from_kinded)?;
            ned_lua::unit::apply_after_reload(cx, "compile.rule", prebuild_rules);
            Ok(())
        })
        .map_err(from_kinded)?
}

/// Compile the combined rules after reload to avoid delaying the first output.
pub(crate) fn prebuild_rules(cx: &mut Cx<'_>) {
    if let Some(rules) = request::user_rules(cx.editor()) {
        let services = cx.services();
        let built = services
            .cpu
            .run(Prio::Background, CancelToken::detached(), move |_| {
                drop(rules.get())
            });
        // Dropping the future can cancel a queued job.
        services.rt.spawn(async move {
            let _ = built.await;
        });
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_lua::module::register(reg, CompileModule)
}
