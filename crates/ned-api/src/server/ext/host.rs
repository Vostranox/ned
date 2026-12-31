// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each extension run owns a load unit. Rollback removes its registrations, but
//! user option values survive restarts. Generations must stay unique across removal
//! and re-addition so a late exit cannot end a new run.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use futures_util::future::{Either, LocalBoxFuture, select};
use ned_api_proto::methods::EXTENSION_TOKEN_ENV;
use ned_base::{CancelToken, OptionId, UnitId, WireId};
use ned_core::command::Args;
use ned_core::keymap::Binding;
use ned_core::keymap::map;
use ned_core::option::store::{self, SetRequest};
use ned_core::option::{DefaultValue, IntUnit, OptFlags, OptScope, OptType, OptionDef, ScopeMask, Source};
use ned_core::registry::OwnerClass;
use ned_core::unit;
use ned_core::value::{Callback, Value};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, TaskScope};
use ned_proc::{Capture, ChildContext, ExitInfo, ExitStatus, JobIo, JobSpec, KillPolicy, Owner, Session};

use super::link::{Answer, Link, Run};
use super::output::Tail;
use crate::methods::{from_json, to_json};
use crate::server::identity::roles;
use crate::server::server;

/// At this threshold, only a rebuild or manual restart brings the extension back.
pub(crate) const CRASHES: usize = 3;

const CRASH_WINDOW: Duration = Duration::from_secs(60);

const POLL: Duration = Duration::from_millis(500);

/// Time allowed for a requested shutdown before killing the process.
const GRACE: Duration = Duration::from_secs(2);

const DOC_LINE: usize = 80;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionSpec {
    pub name: Arc<str>,
    /// Its program: a path, or a name looked up in the children's `PATH`.
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    /// Keys are full option names. Values apply when the extension defines each option.
    pub options: BTreeMap<Arc<str>, serde_json::Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    /// Waiting for the server to listen.
    Waiting,
    Starting,
    Running,
    Restarting,
    Failed,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Waiting => "waiting",
            State::Starting => "starting",
            State::Running => "running",
            State::Restarting => "restarting",
            State::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub name: Arc<str>,
    pub state: State,
    pub pid: Option<u32>,
    /// Restarts after crashes, including a failed extension restarted by a rebuild.
    pub restarts: u32,
    pub program: PathBuf,
    pub error: Option<String>,
}

struct Ext {
    spec: ExtensionSpec,
    state: State,
    generation: u64,
    unit: Option<UnitId>,
    job: Option<ned_proc::JobHandle>,
    pid: Option<u32>,
    crashes: VecDeque<Instant>,
    restarts: u32,
    error: Option<String>,
    start_error: Option<String>,
    options: HashMap<Arc<str>, serde_json::Value>,
    poller: CancelToken,
}

impl Ext {
    fn run(&self) -> Run {
        Run {
            name: Arc::clone(&self.spec.name),
            generation: self.generation,
        }
    }
}

#[derive(Default)]
pub(crate) struct Host {
    pub(crate) link: Arc<Link>,
    exts: Vec<Ext>,
    generations: u64,
}

impl Host {
    fn get(&mut self, name: &str) -> Option<&mut Ext> {
        self.exts.iter_mut().find(|e| &*e.spec.name == name)
    }

    fn current(&mut self, run: &Run) -> Option<&mut Ext> {
        self.get(&run.name).filter(|e| e.generation == run.generation)
    }
}

fn host(ed: &mut Editor) -> &mut Host {
    ed.ext.get_or_default::<Host>()
}

pub(crate) fn link(ed: &mut Editor) -> Arc<Link> {
    Arc::clone(&host(ed).link)
}

pub fn list(ed: &mut Editor) -> Vec<Listed> {
    host(ed)
        .exts
        .iter()
        .map(|e| Listed {
            name: Arc::clone(&e.spec.name),
            state: e.state,
            pid: e.pid,
            restarts: e.restarts,
            program: e.spec.program.clone(),
            error: e.error.clone(),
        })
        .collect()
}

/// Rolling back `owner` stops and removes the extension.
pub fn add(cx: &mut Cx<'_>, spec: ExtensionSpec, owner: UnitId) -> Result<(), String> {
    let name = Arc::clone(&spec.name);
    if host(cx.editor()).get(&name).is_some() {
        return Err(format!("extension `{name}` was added already"));
    }
    let poller = CancelToken::detached();
    poll_program(cx, &spec, poller.clone());
    let options = spec
        .options
        .iter()
        .map(|(name, value)| (Arc::clone(name), value.clone()))
        .collect();
    host(cx.editor()).exts.push(Ext {
        spec,
        state: State::Waiting,
        generation: 0,
        unit: None,
        job: None,
        pid: None,
        crashes: VecDeque::new(),
        restarts: 0,
        error: None,
        start_error: None,
        options,
        poller,
    });
    let removed = Arc::clone(&name);
    cx.editor()
        .units
        .record(owner, Box::new(move |cx: &mut Cx<'_>| remove(cx, &removed)));
    if server(cx.editor()).is_some() {
        launch(cx, &name);
    }
    Ok(())
}

pub fn remove(cx: &mut Cx<'_>, name: &str) {
    let ed = cx.editor();
    let Some(at) = host(ed).exts.iter().position(|e| &*e.spec.name == name) else {
        return;
    };
    let ext = host(ed).exts.remove(at);
    ext.poller.cancel();
    if let Some(job) = &ext.job {
        job.terminate();
    }
    end_run(cx, &ext.run(), ext.unit, ext.pid);
}

pub fn restart(cx: &mut Cx<'_>, name: &str) -> Result<(), String> {
    if host(cx.editor()).get(name).is_none() {
        return Err(format!("no extension `{name}`"));
    }
    start_again(cx, name);
    Ok(())
}

/// Returns true for an immediate launch. A new generation invalidates any pending start.
fn start_again(cx: &mut Cx<'_>, name: &str) -> bool {
    let Some(ext) = host(cx.editor()).get(name) else {
        return false;
    };
    ext.crashes.clear();
    match (ext.state, &ext.job) {
        (State::Waiting, _) => false,
        (State::Starting | State::Running | State::Restarting, Some(job)) => {
            ext.state = State::Restarting;
            job.terminate();
            false
        }
        (State::Starting | State::Running | State::Restarting | State::Failed, _) => {
            launch(cx, name);
            true
        }
    }
}

pub(crate) fn on_server(cx: &mut Cx<'_>) {
    let waiting: Vec<Arc<str>> = host(cx.editor())
        .exts
        .iter()
        .filter(|e| e.state == State::Waiting)
        .map(|e| Arc::clone(&e.spec.name))
        .collect();
    for name in waiting {
        launch(cx, &name);
    }
}

fn launch(cx: &mut Cx<'_>, name: &str) {
    let Some(server) = server(cx.editor()) else {
        if let Some(ext) = host(cx.editor()).get(name) {
            ext.state = State::Waiting;
        }
        return;
    };
    let host = host(cx.editor());
    host.generations += 1;
    let generation = host.generations;
    let Some(ext) = host.get(name) else {
        return;
    };
    ext.generation = generation;
    ext.state = State::Starting;
    ext.start_error = None;
    let run = ext.run();
    cx.spawn(TaskScope::Detached, "extension start", move |core| {
        Box::pin(async move {
            let ready = server.ready().await;
            let _ = core.update(|cx| match ready {
                Ok(_) => spawn_process(cx, &run),
                Err(why) => start_failed(cx, &run, why),
            });
        })
    });
}

fn start_failed(cx: &mut Cx<'_>, run: &Run, why: String) {
    let Some(ext) = host(cx.editor())
        .current(run)
        .filter(|e| e.state == State::Starting)
    else {
        return;
    };
    ext.state = State::Failed;
    ext.error = Some(why.clone());
    cx.editor()
        .message(format!("Extension {} cannot start: {why}", run.name));
}

fn spawn_process(cx: &mut Cx<'_>, run: &Run) {
    let (jobs, rt, core) = {
        let sv = cx.services();
        (sv.jobs.clone(), sv.rt.clone(), sv.core.clone())
    };
    if host(cx.editor())
        .current(run)
        .filter(|e| e.state == State::Starting)
        .is_none()
    {
        return;
    }
    let token = match link(cx.editor()).issue(run) {
        Ok(token) => token,
        Err(err) => return start_failed(cx, run, err.to_string()),
    };
    let ed = cx.editor();
    let Some(ext) = host(ed).current(run) else {
        return;
    };
    let spec = job_spec(&ext.spec, &token);
    let tail = Tail::default();
    let job = jobs.spawn(spec, Box::new(tail.clone()));
    ext.job = Some(job.clone());
    let unit_name = format!("extension {}", run.name);
    let unit = ed.units.open(&unit_name);
    if let Some(ext) = host(ed).current(run) {
        ext.unit = Some(unit);
    }
    let run = run.clone();
    rt.spawn(async move {
        let started = job.started().await;
        let starting = run.clone();
        core.apply("extension started", move |cx| {
            started_process(cx, &starting, started.map_err(|e| e.to_string()));
        });
        let info = job.exited().await;
        core.apply("extension exited", move |cx| exited(cx, &run, &info, &tail));
    });
}

fn job_spec(spec: &ExtensionSpec, token: &str) -> JobSpec {
    JobSpec {
        program: spec.program.clone().into_os_string(),
        args: spec.args.clone(),
        cwd: spec.cwd.clone(),
        context: ChildContext::Job,
        extra_env: vec![
            (OsString::from(EXTENSION_TOKEN_ENV), Some(OsString::from(token))),
            (OsString::from("NED_EXTENSION"), Some(OsString::from(&*spec.name))),
        ],
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Stream,
            stderr: Capture::Stream,
        },
        input: None,
        label: format!("extension {}", spec.name),
        session: Session::Group,
        owner: Owner::Feature("extensions"),
        kill: KillPolicy::server(GRACE),
        cancel: CancelToken::detached(),
        query_on_exit: false,
    }
}

fn started_process(cx: &mut Cx<'_>, run: &Run, started: Result<u32, String>) {
    let ed = cx.editor();
    let registry = roles(ed);
    let link = link(ed);
    let Some(ext) = host(ed).current(run) else {
        return;
    };
    match started {
        Ok(pid) => {
            ext.pid = Some(pid);
            if ext.state == State::Starting {
                ext.state = State::Running;
            }
            // Extensions run with the same access as user-typed commands.
            if let Some(roles) = registry {
                roles.register_command(pid);
            }
            link.started(run);
        }
        Err(err) => ext.start_error = Some(format!("cannot start: {err}")),
    }
}

fn exited(cx: &mut Cx<'_>, run: &Run, info: &ExitInfo, tail: &Tail) {
    // Removal already ended an obsolete run. Its PID may now belong to another process.
    let Some(ext) = host(cx.editor()).current(run) else {
        return;
    };
    let (state, unit, pid) = (ext.state, ext.unit.take(), ext.pid.take());
    ext.job = None;
    end_run(cx, run, unit, pid);
    if state == State::Restarting {
        launch(cx, &run.name);
        return;
    }
    let why = ext_error(cx.editor(), run, info, tail);
    crashed(cx, &run.name, why);
}

fn ext_error(ed: &mut Editor, run: &Run, info: &ExitInfo, tail: &Tail) -> String {
    let ended = match info.status {
        ExitStatus::Code(code) => format!("exit code {code}"),
        ExitStatus::Signal(signal) => format!("signal {signal}"),
        ExitStatus::NotStarted => "it did not start".to_owned(),
    };
    let last = tail.last_line();
    let why = match (&host(ed).current(run).and_then(|e| e.start_error.take()), last) {
        (Some(error), _) => format!("{ended}: {error}"),
        (None, Some(line)) => format!("{ended}: {line}"),
        (None, None) => ended,
    };
    if !tail.is_empty() {
        tracing::warn!(target: "ned_api", extension = %run.name, output = %tail.text(), "an extension ended");
    }
    why
}

fn crashed(cx: &mut Cx<'_>, name: &str, why: String) {
    let now = cx.services().clock.now();
    let Some(ext) = host(cx.editor()).get(name) else {
        return;
    };
    ext.crashes.retain(|at| now.duration_since(*at) < CRASH_WINDOW);
    ext.crashes.push_back(now);
    ext.error = Some(why.clone());
    if ext.crashes.len() >= CRASHES {
        ext.state = State::Failed;
        cx.editor().message(format!(
            "Extension {name} stopped ({why}); it crashed {CRASHES} times in a minute and starts again when its program changes"
        ));
        return;
    }
    ext.restarts += 1;
    cx.editor()
        .message(format!("Extension {name} stopped ({why}); starting it again"));
    launch(cx, name);
}

fn end_run(cx: &mut Cx<'_>, run: &Run, unit: Option<UnitId>, pid: Option<u32>) {
    let ed = cx.editor();
    link(ed).end(run);
    if let (Some(roles), Some(pid)) = (roles(ed), pid) {
        roles.forget(pid);
    }
    if let Some(unit) = unit {
        unit::rollback(cx, unit);
    }
}

fn rebuilt(cx: &mut Cx<'_>, name: &str, poller: &CancelToken) {
    if poller.is_cancelled() {
        return;
    }
    let Some(state) = host(cx.editor()).get(name).map(|e| e.state) else {
        return;
    };
    match state {
        State::Waiting => {}
        State::Failed => {
            if start_again(cx, name)
                && let Some(ext) = host(cx.editor()).get(name)
            {
                ext.restarts += 1;
            }
        }
        State::Starting | State::Running | State::Restarting => {
            start_again(cx, name);
            cx.editor()
                .message(format!("Extension {name}'s program changed; starting it again"));
        }
    }
}

type Stamp = (Option<SystemTime>, u64);

/// Wait for two matching stamps so a rebuild can finish writing the program.
fn poll_program(cx: &mut Cx<'_>, spec: &ExtensionSpec, stop: CancelToken) {
    let (rt, core) = {
        let sv = cx.services();
        (sv.rt.clone(), sv.core.clone())
    };
    let mut program = Program {
        env: Arc::clone(&cx.services().env),
        name: spec.program.clone().into_os_string(),
        cwd: spec.cwd.clone(),
        found: None,
    };
    let name = Arc::clone(&spec.name);
    rt.spawn(async move {
        let mut seen = program.stamp().await;
        let mut changing: Option<Stamp> = None;
        loop {
            let tick = Box::pin(tokio::time::sleep(POLL));
            if let Either::Right(_) = select(tick, Box::pin(stop.cancelled())).await {
                return;
            }
            let now = program.stamp().await;
            if now.is_none() || now == seen {
                changing = None;
                continue;
            }
            if changing != now {
                changing = now;
                continue;
            }
            seen = now;
            changing = None;
            let name = Arc::clone(&name);
            let poller = stop.clone();
            core.apply("extension rebuilt", move |cx| rebuilt(cx, &name, &poller));
        }
    });
}

/// The poller must resolve the same executable as the job launcher.
struct Program {
    env: Arc<ned_proc::EnvPolicy>,
    name: OsString,
    cwd: PathBuf,
    found: Option<PathBuf>,
}

impl Program {
    /// Repeat the lookup while the program is missing so a later install triggers a restart.
    async fn stamp(&mut self) -> Option<Stamp> {
        if self.found.is_none() {
            let (name, cwd) = (self.name.clone(), self.cwd.clone());
            let env = self.env.build(ChildContext::Job, &[]);
            #[expect(
                clippy::disallowed_methods,
                reason = "looks for the program on a blocking thread"
            )]
            let found = tokio::task::spawn_blocking(move || {
                ned_proc::find_program(&name, ned_proc::env::var(&env, "PATH"), &cwd).ok()
            })
            .await;
            self.found = found.ok().flatten();
        }
        let meta = tokio::fs::metadata(self.found.as_ref()?).await;
        let Ok(meta) = meta else {
            self.found = None;
            return None;
        };
        Some((meta.modified().ok(), meta.len()))
    }
}

fn owner_of(ed: &mut Editor, inv: &Invocation) -> Option<Run> {
    let owner = ed.reg.commands.get(inv.command)?.owner;
    host(ed).exts.iter().find(|e| e.unit == Some(owner)).map(Ext::run)
}

fn run_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let call = core
            .update(|cx| {
                let ed = cx.editor();
                let run = owner_of(ed, &inv)?;
                let name = ed.reg.commands.get(inv.command)?.name.to_string();
                let prefix = inv.prefix.is_given().then(|| inv.prefix.numeric());
                let answer = link(ed).push(&run, &name, prefix, Some(inv.buffer.to_wire()))?;
                Some((run, answer))
            })
            .map_err(|err| CmdError::user(err.to_string()))?;
        let Some((run, answer)) = call else {
            return Err(CmdError::user("The extension of this command is not running"));
        };
        let answered = match select(Box::pin(answer), Box::pin(inv.cancel.cancelled())).await {
            Either::Left((answered, _)) => answered,
            Either::Right(_) => return Err(CmdError::Cancelled),
        };
        match answered {
            Ok(Answer::Done(Some(message))) => core
                .update(|cx| cx.editor().message(message))
                .map_err(|err| CmdError::user(err.to_string())),
            Ok(Answer::Done(None)) => Ok(()),
            Ok(Answer::Failed(error)) => Err(CmdError::user(error)),
            Err(_) => Err(CmdError::user(format!(
                "Extension {} stopped before it answered",
                run.name
            ))),
        }
    })
}

fn with_unit<R>(
    cx: &mut Cx<'_>,
    run: &Run,
    f: impl FnOnce(&mut ned_core::Registrar<'_>) -> Result<R, String>,
) -> Result<R, String> {
    let ed = cx.editor();
    let unit = host(ed)
        .current(run)
        .and_then(|e| e.unit)
        .ok_or_else(|| format!("extension {} is not running", run.name))?;
    let mut reg = ned_core::Registrar::new(ed, unit, OwnerClass::Package);
    f(&mut reg)
}

pub(crate) fn register_command(cx: &mut Cx<'_>, run: &Run, name: &str, doc: &str) -> Result<(), String> {
    let summary = doc.lines().next().unwrap_or_default().trim();
    if summary.is_empty() || summary.chars().count() > DOC_LINE {
        return Err(format!(
            "command `{name}`: the doc's first line must say what it does in at most {DOC_LINE} characters"
        ));
    }
    with_unit(cx, run, |reg| {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run_command)))
            .map(|_| ())
            .map_err(|err| err.to_string())
    })
}

pub(crate) fn bind(
    cx: &mut Cx<'_>,
    run: &Run,
    keymap: &str,
    keys: &str,
    command: &str,
) -> Result<(), String> {
    if cx.editor().reg.commands.id(command).is_none() {
        return Err(format!("no command `{command}`"));
    }
    with_unit(cx, run, |reg| {
        map::bind(reg, keymap, keys, Binding::command(command))
            .map(|_| ())
            .map_err(|err| err.to_string())
    })
}

pub(crate) fn define_option(
    cx: &mut Cx<'_>,
    run: &Run,
    name: &str,
    doc: &str,
    default: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let ty = option_type(default).ok_or_else(|| {
        format!(
            "option `{name}`: a default is a boolean, an integer, a number, a string or a list of strings"
        )
    })?;
    let link = link(cx.editor());
    let kept = host(cx.editor())
        .current(run)
        .and_then(|e| e.options.get(name).cloned());
    let (changed, option) = (run.clone(), Arc::<str>::from(name));
    let apply = move |cx: &mut Cx<'_>, args: &[Value]| {
        if let Some(value) = args.first() {
            let value = to_json(value);
            if let Some(ext) = host(cx.editor()).get(&changed.name) {
                ext.options.insert(Arc::clone(&option), value.clone());
            }
            link.changed(&changed, &option, value);
        }
        Ok(Value::Nil)
    };
    let def = OptionDef {
        id: OptionId(0),
        name: Arc::from(name),
        ty,
        unit: IntUnit::Plain,
        default: DefaultValue::Value(from_json(default)),
        doc: Arc::from(doc),
        group: Arc::from(name.split('.').next().unwrap_or(name)),
        scopes: ScopeMask::GLOBAL,
        apply: Some(Callback::Rust(Rc::new(apply))),
        flags: OptFlags::empty(),
        owner: UnitId::default(),
    };
    let id = with_unit(cx, run, |reg| reg.option(def).map_err(|err| err.to_string()))?;
    if let Some(kept) = kept {
        let request = SetRequest {
            option: id,
            scope: OptScope::Global,
            value: Some(from_json(&kept)),
            source: Source::Session,
        };
        if let Err(err) = store::set_now(cx, request) {
            cx.editor().message(format!(
                "Extension {}: option {name} keeps its default: {err}",
                run.name
            ));
        }
    }
    let value = store::value(cx.editor(), id, None, None);
    Ok(to_json(&value))
}

fn option_type(value: &serde_json::Value) -> Option<OptType> {
    use serde_json::Value as Json;
    Some(match value {
        Json::Bool(_) => OptType::Bool,
        Json::Number(n) if n.is_i64() => OptType::Int {
            min: i64::MIN,
            max: i64::MAX,
        },
        Json::Number(_) => OptType::Number {
            min: f64::MIN,
            max: f64::MAX,
        },
        Json::String(_) => OptType::Str,
        Json::Array(items) if items.iter().all(serde_json::Value::is_string) => {
            OptType::List(Box::new(OptType::Str))
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "the test thread prepares files and waits for the editor"
    )]

    use super::*;

    fn hello() -> ExtensionSpec {
        ExtensionSpec {
            name: "hello".into(),
            program: "hello".into(),
            args: Vec::new(),
            cwd: PathBuf::new(),
            options: BTreeMap::new(),
        }
    }

    #[test]
    fn a_removed_runs_exit_and_rebuild_leave_its_replacement_alone() {
        use crate::server::identity::Roles;
        use ned_app::headless::{Harness, HarnessOpts};
        let mut h = Harness::new(HarnessOpts::default()).unwrap();
        h.update(|cx| {
            let roles = cx.editor().ext.get_or_default::<Roles>().clone();
            let owner = cx.editor().units.open("test extension");
            let spec = hello();
            add(cx, spec.clone(), owner).unwrap();
            let ext = host(cx.editor()).get("hello").unwrap();
            ext.generation = 1;
            ext.state = State::Starting;
            let old = ext.run();
            let poller = ext.poller.clone();
            started_process(cx, &old, Ok(123));
            remove(cx, "hello");
            add(cx, spec, owner).unwrap();
            let ext = host(cx.editor()).get("hello").unwrap();
            ext.generation = 2;
            ext.state = State::Starting;
            let current = ext.run();
            let session = ned_base::SessionId::default();
            roles.register_agent(123, session);
            exited(cx, &old, &ExitInfo::NOT_STARTED, &Tail::default());
            assert_eq!(roles.identify(Some(123), 42, |_| None).session, Some(session));
            rebuilt(cx, "hello", &poller);
            start_failed(cx, &old, "obsolete".into());
            assert_eq!(list(cx.editor())[0].state, State::Starting);
            start_failed(cx, &current, "server down".into());
            let listed = list(cx.editor());
            assert_eq!(listed[0].state, State::Failed);
            assert_eq!(listed[0].error.as_deref(), Some("server down"));
            remove(cx, "hello");
        });
    }
}
