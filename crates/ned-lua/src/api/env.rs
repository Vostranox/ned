// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned.env` sets the environment for child processes. Session overrides last until
//! `env.vars` changes the same name. Job output streamed to buffers bypasses the Lua heap
//! and the per-stream collection limit.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::future::{Future, poll_fn};
use std::path::PathBuf;
use std::pin::pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

use futures_util::future::{Either, select};
use mlua::{AnyUserData, Function, Lua, MultiValue, Table, UserData, UserDataFields, UserDataMethods};
use ned_base::{BatchLimits, BatchSink, BatchSource, BufferId, CancelToken, ErrorKind, Merge, WireId};
use ned_core::command::args::cancellable;
use ned_core::edit::{Caps, Origin};
use ned_core::editor::Editor;
use ned_core::project::config;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::{AsyncCx, BatchApply, Cx, Progress};
use ned_platform::env::same_name;
use ned_platform::fs::Bytes;
use ned_proc::output::batch::ByteBatch;
use ned_proc::output::utf8::Utf8Decoder;
use ned_proc::{
    Capture, ChildContext, EnvPolicy, ExitInfo, ExitStatus, JobHandle, JobIo, JobSpec, KillPolicy,
    OutputBatch, OutputSink, OutputStream, Owner, PtyProfile, PtySize, Session,
};

use super::spawn::{Wakeup, run_reported};
use super::{calling_task, field};
use crate::error;
use crate::unit::{self, SlotOwners};
use crate::vm::Shared;

/// `job.run` applies this byte limit separately to each collected stream.
pub const MAX_OUTPUT: usize = 8 << 20;

const PTY_SIZE: PtySize = PtySize {
    rows: 24,
    cols: 80,
    pixel_width: 0,
    pixel_height: 0,
};

const SPAWN_KEYS: [&str; 11] = [
    "cmd",
    "cwd",
    "env",
    "pty",
    "stdout",
    "stderr",
    "on_stdout",
    "on_stderr",
    "on_exit",
    "kill",
    "cancel_on_quit",
];

fn policy(lua: &Lua) -> mlua::Result<Arc<EnvPolicy>> {
    Ok(Arc::clone(&super::core(lua)?.services().env))
}

/// The value children started now get for `name` (on Windows without regard to case: `Path` is `PATH`).
fn children_value(env: &EnvPolicy, name: &OsStr) -> Option<OsString> {
    env.build(ChildContext::Job, &[])
        .into_iter()
        .find(|(var, _)| same_name(var, name))
        .map(|(_, value)| value)
}

/// `Some(None)` explicitly unsets the variable. `None` restores inheritance.
fn restore_user_var(env: &EnvPolicy, name: OsString, previous: Option<Option<OsString>>) {
    match previous {
        Some(value) => env.set_user_var(name, value),
        None => env.clear_user_var(&name),
    }
}

#[derive(Default)]
struct EnvOwners {
    changes: SlotOwners<OsString, Option<Option<OsString>>>,
    revisions: RefCell<HashMap<OsString, u64>>,
}

impl EnvOwners {
    fn check(&self, env: &EnvPolicy, key: &OsString) {
        let mut revisions = self.revisions.borrow_mut();
        if revisions.get(key).copied() != env.session_revision(key) {
            self.changes.forget(key);
            revisions.remove(key);
        }
    }

    fn remember(&self, env: &EnvPolicy, key: OsString) {
        if let Some(at) = env.session_revision(&key) {
            self.revisions.borrow_mut().insert(key, at);
        } else {
            self.revisions.borrow_mut().remove(&key);
        }
    }

    fn of(lua: &Lua) -> mlua::Result<Rc<EnvOwners>> {
        lua.app_data_ref::<Rc<EnvOwners>>()
            .map(|o| Rc::clone(&o))
            .ok_or_else(|| mlua::Error::runtime("ned.env is not installed"))
    }
}

/// Rollback must preserve later writes to the same variable.
fn set_var(lua: &Lua, name: &str, value: Option<OsString>) -> mlua::Result<()> {
    if name.is_empty() || name.contains('=') || name.contains('\0') {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("ned.env: {name:?} is not a variable name"),
        ));
    }
    let env = policy(lua)?;
    let owners = EnvOwners::of(lua)?;
    let key = ned_platform::env::name_key(OsStr::new(name));
    let unit = Shared::of(lua)?.units.recording();
    if let Some(unit) = unit {
        super::update(lua, |cx, _| {
            owners.check(&env, &key);
            owners.changes.record(key.clone(), unit, env.session_var(&key));
            env.set_user_var(name, value);
            owners.remember(&env, key.clone());
            cx.editor().units.record(
                unit,
                Box::new(move |_| {
                    owners.check(&env, &key);
                    if let Some(previous) = owners.changes.restore(&key, unit) {
                        restore_user_var(&env, key.clone(), previous);
                        owners.remember(&env, key);
                    }
                }),
            );
        })?;
    } else {
        owners.changes.forget(&key);
        owners.revisions.borrow_mut().remove(&key);
        env.set_user_var(name, value);
    }
    Ok(())
}

fn get(lua: &Lua, name: String) -> mlua::Result<Option<String>> {
    Ok(children_value(&*policy(lua)?, OsStr::new(&name)).map(|v| v.to_string_lossy().into_owned()))
}

fn set(lua: &Lua, (name, value): (String, Option<String>)) -> mlua::Result<()> {
    set_var(lua, &name, value.map(OsString::from))
}

fn unset(lua: &Lua, name: String) -> mlua::Result<()> {
    set_var(lua, &name, None)
}

#[derive(Clone, Copy)]
enum End {
    Front,
    Back,
}

/// Prepending moves an existing entry to the front. Appending leaves it in place.
/// The path options still surround the user's path.
fn add_to_path(lua: &Lua, dir: &str, end: End, api: &str) -> mlua::Result<()> {
    let env = policy(lua)?;
    let path = env.user_path().unwrap_or_default();
    let dir = PathBuf::from(ned_core::exec::expand_home(dir));
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&path)
        .filter(|_| !path.is_empty())
        .collect();
    match end {
        End::Front => {
            dirs.retain(|entry| *entry != dir);
            dirs.insert(0, dir);
        }
        End::Back if !dirs.contains(&dir) => dirs.push(dir),
        End::Back => {}
    }
    let joined = std::env::join_paths(dirs)
        .map_err(|err| error::raise(lua, ErrorKind::InvalidArgument, format!("{api}: {err}")))?;
    set_var(lua, "PATH", Some(joined))
}

fn path_prepend(lua: &Lua, dir: String) -> mlua::Result<()> {
    add_to_path(lua, &dir, End::Front, "ned.env.path_prepend")
}

fn path_append(lua: &Lua, dir: String) -> mlua::Result<()> {
    add_to_path(lua, &dir, End::Back, "ned.env.path_append")
}

pub(crate) fn default_dir(ed: &Editor) -> Option<PathBuf> {
    let view = ed.views.get(super::view::focused(ed)?)?;
    ed.buffers.get(view.buffer).map(|b| view.directory(b).to_owned())
}

#[derive(Clone)]
struct Command {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    env: Vec<(OsString, Option<OsString>)>,
}

impl Command {
    fn read(lua: &Lua, api: &str, argv: &Table, opts: Option<&Table>) -> mlua::Result<Command> {
        let mut words = argv
            .sequence_values::<String>()
            .map(|word| word.map(OsString::from))
            .collect::<mlua::Result<Vec<_>>>()?
            .into_iter();
        let Some(program) = words.next() else {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("{api}: an empty command"),
            ));
        };
        let cwd = field::<String>(opts, "cwd")?.map(PathBuf::from);
        let mut env = Vec::new();
        if let Some(vars) = field::<Table>(opts, "env")? {
            for pair in vars.pairs::<String, mlua::Value>() {
                let (name, value) = pair?;
                let value = match value {
                    mlua::Value::Boolean(false) | mlua::Value::Nil => None,
                    other => Some(OsString::from(other.to_string()?)),
                };
                env.push((OsString::from(name), value));
            }
        }
        Ok(Command {
            program,
            args: words.collect(),
            cwd,
            env,
        })
    }

    /// The job's own environment overrides the trusted project's `[env]`.
    fn spec(self, ed: &Editor, io: JobIo, owner: Owner, kill: KillPolicy, cancel: CancelToken) -> JobSpec {
        let label = std::iter::once(self.program.to_string_lossy().into_owned())
            .chain(self.args.iter().map(|a| a.to_string_lossy().into_owned()))
            .collect::<Vec<_>>()
            .join(" ");
        let cwd = self
            .cwd
            .or_else(|| default_dir(ed))
            .unwrap_or_else(|| PathBuf::from("/"));
        let mut extra_env = config::environment(ed, &cwd);
        extra_env.extend(self.env);
        JobSpec {
            program: self.program,
            args: self.args,
            cwd,
            context: ChildContext::Job,
            extra_env,
            io,
            input: None,
            label,
            session: Session::Group,
            owner,
            kill,
            cancel,
            query_on_exit: false,
        }
    }
}

fn owner(shared: &Shared) -> Owner {
    shared.units.recording().map_or(Owner::Editor, Owner::Unit)
}

fn exit_table(lua: &Lua, exit: &ExitInfo) -> mlua::Result<Table> {
    let table = lua.create_table_with_capacity(0, 2)?;
    match exit.status {
        ExitStatus::Code(code) => table.set("code", code)?,
        ExitStatus::Signal(signal) => {
            table.set("code", 128 + signal)?;
            table.set("signal", signal)?;
        }
        ExitStatus::NotStarted => table.set("code", -1)?,
    }
    Ok(table)
}

fn job_error(api: &str, err: &ned_proc::JobError) -> mlua::Error {
    match err {
        ned_proc::JobError::Cancelled => error::cancelled(),
        other => mlua::Error::external(error::ApiError {
            kind: ned_base::Kinded::kind(other),
            message: format!("{api}: {other}"),
        }),
    }
}

fn too_large(max: usize) -> mlua::Error {
    mlua::Error::external(error::ApiError {
        kind: ErrorKind::TooLarge,
        message: format!("ned.job.run: the output exceeded max_output ({max} bytes)"),
    })
}

/// Poison recovery is safe here because each change is one assignment or append.
fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

struct OnDrop(Option<Box<dyn FnOnce() + Send>>);

impl OnDrop {
    fn new(then: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(then)))
    }
}

impl Drop for OnDrop {
    fn drop(&mut self) {
        if let Some(then) = self.0.take() {
            then();
        }
    }
}

struct BufferText {
    buffer: BufferId,
    stop: CancelToken,
    text: String,
    /// The final batch holds completion until the core applies or discards its text.
    then: Option<OnDrop>,
}

impl Merge for BufferText {
    fn merge(&mut self, later: Self) {
        self.text.push_str(&later.text);
        if later.then.is_some() {
            self.then = later.then;
        }
    }

    fn weight(&self) -> usize {
        self.text.len()
    }
}

fn apply_text(cx: &mut Cx<'_>, batch: &mut BufferText) -> Progress {
    // Terminating a child does not withdraw already queued text or the decoder's tail.
    if !batch.stop.is_cancelled() {
        append(cx, batch.buffer, &batch.text);
    }
    drop(batch.then.take());
    Progress::Done
}

fn append(cx: &mut Cx<'_>, buffer: BufferId, text: &str) {
    if text.is_empty() {
        return;
    }
    let ed = cx.editor();
    ed.flush(buffer);
    let Some(target) = ed.buffers.get(buffer) else {
        return;
    };
    let end = target.text().len();
    let mut caps = Caps::WRITABLE;
    if target.history().policy() == ned_text::HistoryPolicy::None {
        caps |= Caps::NO_UNDO;
    }
    let appended = cx
        .edit_with(buffer, Origin::Provider, caps)
        .and_then(|mut tx| tx.insert(end, text));
    if let Err(err) = appended {
        tracing::debug!(target: "ned_lua", "job output into a buffer: {err}");
    }
}

/// UTF-8 characters can span reads. If the core falls behind, back-pressure can
/// block the child's writes.
struct BufferStream {
    buffer: BufferId,
    stop: CancelToken,
    decoder: Utf8Decoder,
    sink: BatchSink<BufferText>,
}

impl BufferStream {
    fn new(core: &AsyncCx, buffer: BufferId, stop: CancelToken) -> (BufferStream, BatchApply<BufferText>) {
        let (sink, apply) = BatchApply::new(&core.services().core, "ned.job", BatchLimits::BYTES, apply_text);
        let stream = BufferStream {
            buffer,
            stop,
            decoder: Utf8Decoder::default(),
            sink,
        };
        (stream, apply)
    }

    fn push(&mut self, bytes: &[u8]) {
        let mut text = String::new();
        self.decoder.decode(bytes, &mut text);
        if !text.is_empty() {
            self.send(text, None);
        }
    }

    fn finish(&mut self, then: Option<OnDrop>) {
        let mut text = String::new();
        self.decoder.finish(&mut text);
        self.send(text, then);
        self.sink.close();
    }

    fn send(&self, text: String, then: Option<OnDrop>) {
        // A closed stream drops the batch, and with it `then` runs at once.
        let _ = self.sink.push_blocking(BufferText {
            buffer: self.buffer,
            stop: self.stop.clone(),
            text,
            then,
        });
    }
}

struct Run {
    core: AsyncCx,
    cancel: CancelToken,
    max: usize,
    stdout: Option<BufferId>,
    command: Command,
    owner: Owner,
}

#[derive(Default)]
struct RunState {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    over: bool,
    /// The job ended and any final buffer batch has been processed or dropped.
    exit: Option<ExitInfo>,
    waker: Option<Waker>,
}

impl RunState {
    fn wake(&mut self) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

enum Ended {
    Exited(ExitInfo),
    TooLarge,
}

/// Wake the waiter immediately on overflow so it can terminate the job.
fn collect(state: &Mutex<RunState>, max: usize, bytes: &[u8], stderr: bool) {
    let mut state = lock(state);
    if state.over {
        return;
    }
    let kept = if stderr {
        &mut state.stderr
    } else {
        &mut state.stdout
    };
    if kept.len() + bytes.len() > max {
        state.over = true;
        state.wake();
        return;
    }
    kept.extend_from_slice(bytes);
}

struct RunSink {
    max: usize,
    state: Arc<Mutex<RunState>>,
    stdout: Option<BufferStream>,
}

impl OutputSink for RunSink {
    fn batch(&mut self, batch: OutputBatch) {
        let stderr = matches!(batch.stream, OutputStream::Stderr);
        match self.stdout.as_mut() {
            Some(stream) if !stderr => stream.push(&batch.bytes),
            _ => collect(&self.state, self.max, &batch.bytes, stderr),
        }
    }

    fn exited(&mut self, info: &ExitInfo) {
        let (state, info) = (Arc::clone(&self.state), *info);
        let end = OnDrop::new(move || {
            let mut state = lock(&state);
            state.exit = Some(info);
            state.wake();
        });
        match self.stdout.as_mut() {
            // Wait for the core to apply or discard the final batch before reporting exit.
            Some(stream) => stream.finish(Some(end)),
            None => drop(end),
        }
    }
}

fn run(lua: Lua, (argv, opts): (Table, Option<Table>)) -> impl Future<Output = mlua::Result<Table>> {
    let setup = (|| -> mlua::Result<Run> {
        let shared = Shared::of(&lua)?;
        let task = calling_task(&lua)?;
        let max = field::<usize>(opts.as_ref(), "max_output")?.unwrap_or(MAX_OUTPUT);
        let stdout = field::<AnyUserData>(opts.as_ref(), "stdout")?
            .map(|buf| buf.borrow::<super::buffer::Buffer>().map(|b| b.id()))
            .transpose()?;
        let command = Command::read(&lua, "ned.job.run", &argv, opts.as_ref())?;
        Ok(Run {
            core: task.core,
            cancel: task.cancel,
            max,
            stdout,
            command,
            owner: owner(&shared),
        })
    })();
    async move {
        let run = setup?;
        let (exit, stdout, stderr) = run_job(&run).await?;
        let result = exit_table(&lua, &exit)?;
        result.set("stdout", lua.create_string(&stdout)?)?;
        result.set("stderr", lua.create_string(&stderr)?)?;
        Ok(result)
    }
}

async fn run_job(run: &Run) -> mlua::Result<(ExitInfo, Vec<u8>, Vec<u8>)> {
    let _offer = super::command_interrupt(&run.core, &run.cancel);
    let state = Arc::new(Mutex::new(RunState::default()));
    let (stdout, _stop_output) = match run.stdout {
        Some(buffer) => {
            let stop = run.cancel.child();
            let (stream, apply) = BufferStream::new(&run.core, buffer, stop.clone());
            run.core
                .update(|cx| cx.attach_stream(apply))
                .map_err(|err| mlua::Error::runtime(err.to_string()))?;
            // Success waits for the final batch. Every other return abandons the stream.
            (Some(stream), Some(OnDrop::new(move || stop.cancel())))
        }
        None => (None, None),
    };
    let io = JobIo::Pipes {
        stdin: false,
        stdout: Capture::Stream,
        stderr: Capture::Stream,
    };
    let spec = run
        .core
        .read(|r| {
            run.command.clone().spec(
                r.editor(),
                io,
                run.owner,
                KillPolicy::immediate(),
                run.cancel.child(),
            )
        })
        .map_err(|err| mlua::Error::runtime(err.to_string()))?;
    let sink = RunSink {
        max: run.max,
        state: Arc::clone(&state),
        stdout,
    };
    let handle = run.core.services().jobs.spawn(spec, Box::new(sink));
    // Terminates the job unless the call saw it end: a cancelled or abandoned call leaves nothing running.
    let running = handle.terminate_on_drop();
    match select(pin!(handle.started()), pin!(run.cancel.cancelled())).await {
        Either::Left((Ok(_), _)) => {}
        Either::Left((Err(err), _)) => {
            running.disarm();
            return Err(job_error("ned.job.run", &err));
        }
        Either::Right(_) => return Err(error::cancelled()),
    }
    let ended = poll_fn(|cx| {
        let mut state = lock(&state);
        if state.over {
            return Poll::Ready(Ended::TooLarge);
        }
        match state.exit {
            Some(exit) => Poll::Ready(Ended::Exited(exit)),
            None => {
                state.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    });
    let ended = match select(pin!(run.cancel.cancelled()), pin!(ended)).await {
        Either::Left(_) => return Err(error::cancelled()),
        Either::Right((ended, _)) => ended,
    };
    match ended {
        Ended::TooLarge => Err(too_large(run.max)),
        Ended::Exited(exit) => {
            running.disarm();
            let mut state = lock(&state);
            let stdout = std::mem::take(&mut state.stdout);
            Ok((exit, stdout, std::mem::take(&mut state.stderr)))
        }
    }
}

struct Job {
    handle: JobHandle,
}

impl UserData for Job {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("id", |_, this| Ok(this.handle.id().to_wire()));
        fields.add_field_method_get("done", |_, this| Ok(this.handle.is_done()));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("write", |lua, this, text: mlua::LuaString| {
            this.handle
                .write(Bytes::from(text.as_bytes().to_vec()))
                .map_err(|err| error::raise(lua, ned_base::Kinded::kind(&err), err))
        });
        methods.add_method("close_stdin", |_, this, ()| {
            this.handle.close_stdin();
            Ok(())
        });
        methods.add_method("interrupt", |_, this, ()| {
            this.handle.interrupt();
            Ok(())
        });
        methods.add_method("terminate", |_, this, ()| {
            this.handle.terminate();
            Ok(())
        });
        methods.add_async_method("wait", |lua, this, ()| {
            let handle = this.handle.clone();
            let caller = calling_task(&lua).map(|task| {
                let offer = super::command_interrupt(&task.core, &task.cancel);
                (task.cancel, offer)
            });
            async move {
                let (caller, _offer) = caller?;
                match select(pin!(caller.cancelled()), pin!(handle.exited())).await {
                    Either::Left(_) => Err(error::cancelled()),
                    Either::Right((exit, _)) => exit_table(&lua, &exit),
                }
            }
        });
    }
}

struct Callbacks {
    _child: Option<unit::Child>,
    stop: CancelToken,
    on_stdout: Option<Function>,
    on_stderr: Option<Function>,
    on_exit: Option<Function>,
    drained: Vec<Arc<Wakeup>>,
    name: String,
}

enum Route {
    Discard,
    Callback,
    Buffer(BufferStream, Arc<Wakeup>),
}

impl Route {
    fn capture(&self) -> Capture {
        match self {
            Route::Discard => Capture::Discard,
            Route::Callback | Route::Buffer(..) => Capture::Stream,
        }
    }
}

struct SpawnSink {
    stdout: Route,
    stderr: Route,
    callbacks: BatchSink<ByteBatch>,
}

impl OutputSink for SpawnSink {
    fn batch(&mut self, batch: OutputBatch) {
        let route = match batch.stream {
            OutputStream::Stderr => &mut self.stderr,
            OutputStream::Stdout | OutputStream::Pty => &mut self.stdout,
        };
        match route {
            Route::Discard => {}
            Route::Buffer(stream, _) => stream.push(&batch.bytes),
            Route::Callback => {
                // A closed queue means the callback task is gone.
                let _ = self.callbacks.push_blocking(ByteBatch::chunk(batch));
            }
        }
    }

    fn exited(&mut self, info: &ExitInfo) {
        for route in [&mut self.stdout, &mut self.stderr] {
            if let Route::Buffer(stream, drained) = route {
                let drained = Arc::clone(drained);
                stream.finish(Some(OnDrop::new(move || drained.wake())));
            }
        }
        let _ = self.callbacks.push_blocking(ByteBatch::end(*info));
        self.callbacks.close();
    }
}

fn runs(chunks: &[OutputBatch]) -> Vec<(bool, Vec<u8>)> {
    let mut runs: Vec<(bool, Vec<u8>)> = Vec::new();
    for chunk in chunks {
        let stderr = matches!(chunk.stream, OutputStream::Stderr);
        match runs.last_mut() {
            Some((last, bytes)) if *last == stderr => bytes.extend_from_slice(&chunk.bytes),
            _ => runs.push((stderr, chunk.bytes.to_vec())),
        }
    }
    runs
}

/// Keep output callbacks in order, even if one suspends and stalls the producer.
/// `on_exit` must also wait for the separate buffer queues to drain.
async fn call_back(
    shared: Rc<Shared>,
    core: AsyncCx,
    handle: JobHandle,
    source: BatchSource<ByteBatch>,
    ready: Arc<Wakeup>,
    callbacks: Callbacks,
) {
    let stop = &callbacks.stop;
    while !stop.is_cancelled() {
        let Some(batch) = source.take() else {
            if source.is_finished() || cancellable(stop, ready.wait()).await.is_err() {
                return;
            }
            continue;
        };
        for (stderr, bytes) in runs(batch.chunks()) {
            if stop.is_cancelled() {
                return;
            }
            let func = if stderr {
                &callbacks.on_stderr
            } else {
                &callbacks.on_stdout
            };
            if let Some(func) = func {
                let arg = shared
                    .lua()
                    .and_then(|lua| lua.create_string(&bytes))
                    .map(|text| MultiValue::from_vec(vec![mlua::Value::String(text)]));
                // An error is reported; the next output still reaches the callbacks.
                let _ = run_reported(&shared, &core, func, arg, stop.child(), &callbacks.name).await;
            }
        }
        if batch.exit().is_some() {
            if let Some(func) = &callbacks.on_exit {
                // The I/O sink queues the last batch before the service removes the job from its list.
                let finished = async {
                    for done in &callbacks.drained {
                        done.wait().await;
                    }
                    handle.exited().await
                };
                let Ok(exit) = cancellable(stop, finished).await else {
                    return;
                };
                if stop.is_cancelled() {
                    return;
                }
                let arg = shared
                    .lua()
                    .and_then(|lua| exit_table(&lua, &exit))
                    .map(|exit| MultiValue::from_vec(vec![mlua::Value::Table(exit)]));
                let _ = run_reported(&shared, &core, func, arg, stop.child(), &callbacks.name).await;
            }
            return;
        }
    }
}

fn kill_policy(lua: &Lua, kill: Option<String>) -> mlua::Result<KillPolicy> {
    match kill.as_deref() {
        None | Some("immediate") => Ok(KillPolicy::immediate()),
        Some("compile") => Ok(KillPolicy::compile()),
        Some("terminal") => Ok(KillPolicy::terminal()),
        Some(other) => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("ned.job.spawn: unknown kill policy {other:?} (immediate, compile, terminal)"),
        )),
    }
}

fn route(lua: &Lua, spec: &Table, name: &str, callback: bool, stop: &CancelToken) -> mlua::Result<Route> {
    let Some(buf) = field::<AnyUserData>(Some(spec), name)? else {
        return Ok(if callback { Route::Callback } else { Route::Discard });
    };
    if callback {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("ned.job.spawn: {name} and on_{name} both take the {name} stream"),
        ));
    }
    let buffer = buf.borrow::<super::buffer::Buffer>()?.id();
    let (stream, apply) = BufferStream::new(&super::core(lua)?, buffer, stop.clone());
    super::update(lua, |cx, _| cx.attach_stream(apply))?;
    Ok(Route::Buffer(stream, Arc::new(Wakeup::default())))
}

fn spawn(lua: &Lua, spec: Table) -> mlua::Result<AnyUserData> {
    let shared = Shared::of(lua)?;
    super::refuse_unknown(lua, &spec, &SPAWN_KEYS, "ned.job.spawn")?;
    let argv: Table = spec.get("cmd")?;
    let command = Command::read(lua, "ned.job.spawn", &argv, Some(&spec))?;
    let kill = kill_policy(lua, field(Some(&spec), "kill")?)?;
    let core = shared.core()?;
    let cancel = if field::<bool>(Some(&spec), "cancel_on_quit")?.unwrap_or(false) {
        CancelToken::quit_scoped(&core.services().interrupt.quit)
    } else {
        CancelToken::detached()
    };
    let on_stdout = field(Some(&spec), "on_stdout")?;
    let on_stderr = field(Some(&spec), "on_stderr")?;
    let on_exit = field(Some(&spec), "on_exit")?;
    let stop = CancelToken::detached();
    let stdout = route(lua, &spec, "stdout", on_stdout.is_some(), &stop)?;
    let stderr = route(lua, &spec, "stderr", on_stderr.is_some(), &stop)?;
    let io = if field::<bool>(Some(&spec), "pty")?.unwrap_or(false) {
        JobIo::Pty {
            size: PTY_SIZE,
            profile: PtyProfile::default(),
        }
    } else {
        JobIo::Pipes {
            stdin: true,
            stdout: stdout.capture(),
            stderr: stderr.capture(),
        }
    };
    // Rollback stops callbacks as well as jobs. An ordinary kill still delivers on_exit.
    let mut callbacks = Callbacks {
        _child: unit::track_child(lua, &shared, &stop)?,
        stop,
        drained: Vec::new(),
        on_stdout,
        on_stderr,
        on_exit,
        name: format!("ned.job.spawn {}", command.program.to_string_lossy()),
    };
    for route in [&stdout, &stderr] {
        if let Route::Buffer(_, done) = route {
            callbacks.drained.push(Arc::clone(done));
        }
    }
    let owner = owner(&shared);
    let spec = super::update(lua, |cx, _| command.spec(cx.editor(), io, owner, kill, cancel))?;
    let ready = Arc::new(Wakeup::default());
    let wake = Arc::clone(&ready);
    let (sink, source) = ned_base::batch_channel(BatchLimits::BYTES, Arc::new(move || wake.wake()));
    let handle = core.services().jobs.spawn(
        spec,
        Box::new(SpawnSink {
            stdout,
            stderr,
            callbacks: sink,
        }),
    );
    let name = callbacks.name.clone();
    let calls = call_back(
        Rc::clone(&shared),
        core.clone(),
        handle.clone(),
        source,
        ready,
        callbacks,
    );
    let adoption = shared.units.adoption();
    core.spawn(
        TaskScope::Detached,
        &name,
        unit::adopted(Rc::clone(&shared), adoption, calls),
    );
    lua.create_userdata(Job { handle })
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Table> {
    let jobs = super::core(lua)?.services().jobs.list();
    let list = lua.create_table_with_capacity(jobs.len(), 0)?;
    for job in jobs {
        let entry = lua.create_table_with_capacity(0, 4)?;
        entry.set("id", job.id.to_wire())?;
        entry.set("label", job.label)?;
        entry.set("pid", job.pid)?;
        entry.set("pty", job.pty)?;
        list.push(entry)?;
    }
    Ok(list)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "env", |vm| {
        let lua = vm.lua();
        lua.set_app_data(Rc::new(EnvOwners::default()));
        let env = vm.namespace("env")?;
        env.set("get", lua.create_function(get)?)?;
        env.set("set", lua.create_function(set)?)?;
        env.set("unset", lua.create_function(unset)?)?;
        env.set("path_prepend", lua.create_function(path_prepend)?)?;
        env.set("path_append", lua.create_function(path_append)?)?;
        let job = vm.namespace("job")?;
        job.set("run", lua.create_async_function(run)?)?;
        job.set("spawn", lua.create_function(spawn)?)?;
        job.set("list", lua.create_function(list)?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    #[test]
    fn cancelling_discards_queued_output_and_the_incomplete_character_at_exit() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let buffer = h.update(|cx| cx.editor().buffers.by_name("scratch").unwrap());
        let stop = CancelToken::detached();
        let (mut stream, mut apply) = BufferStream::new(h.core(), buffer, stop.clone());
        stream.push(b"pending\xe2");
        stop.cancel();
        h.type_text("restored");
        stream.finish(None);
        h.update(|cx| apply.step(cx));
        assert!(apply.is_finished());
        assert_eq!(h.buffer("scratch"), "restored");
    }

    #[test]
    fn children_get_the_users_value_over_the_scrubbed_base() {
        let env = EnvPolicy::new([(os("A"), os("base")), (os("TMUX"), os("/tmp/outer,1,0"))]);
        assert_eq!(children_value(&env, OsStr::new("A")), Some(os("base")));
        assert_eq!(
            children_value(&env, OsStr::new("TMUX")),
            None,
            "children never see a scrubbed variable"
        );
        env.set_user_var("A", Some(os("mine")));
        assert_eq!(children_value(&env, OsStr::new("A")), Some(os("mine")));
        env.set_user_var("A", None);
        assert_eq!(
            children_value(&env, OsStr::new("A")),
            None,
            "an unset hides the base"
        );
        restore_user_var(&env, os("A"), None);
        assert_eq!(
            children_value(&env, OsStr::new("A")),
            Some(os("base")),
            "no setting: the base again"
        );
        env.set_user_var("TMUX", Some(os("mine")));
        restore_user_var(&env, os("TMUX"), None);
        assert_eq!(
            children_value(&env, OsStr::new("TMUX")),
            None,
            "a rollback never brings back what the scrub removed"
        );
    }
}
