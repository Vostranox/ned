// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! [`Jobs::spawn`] doesn't wait for startup. Errors reach [`JobHandle::started`]
//! and the sink sees `start_failed` before `exited`, even if only I/O startup failed.

mod open;
mod state;
mod supervise;

use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use ned_base::{CancelToken, ErrorKind, JobId, Kinded};
use ned_platform::proc::{Pid, ProcessExit, Spawner};
use ned_platform::pty::{InputCheck, PtySize, WriteReceipt};
use parking_lot::Mutex;
use slotmap::SlotMap;
use tokio_util::bytes::Bytes;

use self::state::{Kill, Shared};
use crate::env::EnvPolicy;
use crate::info::JobInfo;
use crate::kill::{KillPolicy, Target};
use crate::output::OutputSink;
use crate::pipes::Collector;
use crate::spec::{JobIo, JobSpec, Owner};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExitStatus {
    Code(i32),
    Signal(i32),
    NotStarted,
}

pub(crate) const INTERRUPTED: i32 = 2;

pub(crate) const KILLED: i32 = 9;

impl From<ProcessExit> for ExitStatus {
    /// Map Windows exit codes for interrupts and kills to POSIX signal numbers.
    fn from(exit: ProcessExit) -> ExitStatus {
        status(exit, exit.was_interrupted(), exit.killed())
    }
}

fn status(exit: ProcessExit, interrupted: bool, killed: bool) -> ExitStatus {
    match exit {
        ProcessExit::Signal { signal, .. } => ExitStatus::Signal(signal),
        ProcessExit::Code(_) if interrupted => ExitStatus::Signal(INTERRUPTED),
        ProcessExit::Code(_) if killed => ExitStatus::Signal(KILLED),
        ProcessExit::Code(code) => ExitStatus::Code(code),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExitInfo {
    pub status: ExitStatus,
    pub duration: Duration,
    pub core_dumped: bool,
}

impl ExitInfo {
    pub const NOT_STARTED: ExitInfo = ExitInfo {
        status: ExitStatus::NotStarted,
        duration: Duration::ZERO,
        core_dumped: false,
    };

    pub fn success(&self) -> bool {
        self.status == ExitStatus::Code(0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finished {
    pub exit: ExitInfo,
    pub stdout: Bytes,
    pub stderr: Bytes,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum JobError {
    #[error("running processes is not available")]
    Unsupported,
    #[error("cannot start {program}: {message}")]
    Spawn {
        program: String,
        kind: ErrorKind,
        message: String,
    },
    /// The host received the request but never confirmed the start. Retrying may repeat its effects.
    #[error("{program} may have run: {message}")]
    Unconfirmed {
        program: String,
        kind: ErrorKind,
        message: String,
    },
    #[error("the job has exited")]
    Exited,
    #[error("the job is not reading its input")]
    Busy,
    #[error("cancelled")]
    Cancelled,
}

impl Kinded for JobError {
    fn kind(&self) -> ErrorKind {
        match self {
            JobError::Unsupported => ErrorKind::Unsupported,
            JobError::Spawn { kind, .. } | JobError::Unconfirmed { kind, .. } => *kind,
            JobError::Exited => ErrorKind::NotFound,
            JobError::Busy => ErrorKind::Busy,
            JobError::Cancelled => ErrorKind::Cancelled,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Jobs(Backend);

#[derive(Clone, Debug)]
enum Backend {
    Null,
    Real(Arc<Service>),
}

/// A final adjustment to a local spawn command on the blocking pool, with its effective environment.
pub type PrepareCommand = Box<dyn FnOnce(&mut ned_platform::proc::SpawnCommand) + Send>;

impl Jobs {
    pub fn null() -> Self {
        Self(Backend::Null)
    }

    /// A program can be on PATH even when the editor has no process service.
    pub fn available(&self) -> bool {
        matches!(self.0, Backend::Real(_))
    }

    /// Starts the spawner on first use and tries to become a subreaper on Linux.
    pub fn start(rt: tokio::runtime::Handle, env: Arc<EnvPolicy>) -> io::Result<Jobs> {
        let spawner = Spawner::global()?;
        Ok(Jobs(Backend::Real(Arc::new(Service {
            rt,
            env,
            spawner,
            table: Mutex::new(SlotMap::with_key()),
            observers: Mutex::default(),
            ended: tokio::sync::Notify::new(),
            starting: AtomicUsize::new(0),
            killing: AtomicUsize::new(0),
            threads: AtomicU64::new(0),
        }))))
    }

    pub fn program(&self, name: &OsStr) -> OsString {
        match &self.0 {
            Backend::Null => name.to_owned(),
            Backend::Real(service) => service.env.program(name),
        }
    }

    /// The effective PATH for a local child, including the editor's program search directories.
    pub fn search_path(&self, context: crate::ChildContext) -> Option<OsString> {
        match &self.0 {
            Backend::Null => None,
            Backend::Real(service) => {
                ned_platform::env::var(&service.env.build(context, &[]), "PATH").map(OsStr::to_owned)
            }
        }
    }

    /// Bytes occupied by a local pipe job's argv and effective environment under
    /// POSIX ARG_MAX, including string terminators and both pointer arrays.
    pub fn posix_exec_bytes(&self, spec: &JobSpec) -> usize {
        let env = match &self.0 {
            Backend::Null => Vec::new(),
            Backend::Real(service) => service.env.build(spec.context, &spec.extra_env),
        };
        let args = std::iter::once(&spec.program).chain(&spec.args);
        let strings = args.map(|arg| arg.len() + 1).sum::<usize>()
            + env
                .iter()
                .map(|(name, value)| name.len() + value.len() + 2)
                .sum::<usize>();
        strings + (1 + spec.args.len() + env.len() + 2) * size_of::<usize>()
    }

    /// Whether Git needs a check for core.sshCommand before falling back to noninteractive SSH.
    pub fn needs_git_ssh_check(&self, extra: &[(OsString, Option<OsString>)]) -> bool {
        matches!(&self.0, Backend::Real(service) if !service.env.git_ssh_configured(extra))
    }

    /// The Git job containing an askpass caller. Group membership can require a process scan.
    pub async fn asking_git(&self, asker: Pid) -> Option<CancelToken> {
        let Backend::Real(service) = &self.0 else {
            return None;
        };
        let candidates: Vec<_> = service
            .table
            .lock()
            .values()
            .filter(|e| e.info.context == crate::ChildContext::Git)
            .filter_map(|e| Some((e.handle.0.pid()?, e.cancel.clone())))
            .collect();
        if candidates.is_empty() {
            return None;
        }
        service
            .rt
            .spawn_blocking(move || {
                candidates.into_iter().find_map(|(leader, cancel)| {
                    let group = ned_platform::proc::Group::led_by(leader).ok()?;
                    (leader == asker || group.members().contains(&asker)).then_some(cancel)
                })
            })
            .await
            .ok()
            .flatten()
    }

    pub fn spawn(&self, s: JobSpec, sink: Box<dyn OutputSink>) -> JobHandle {
        self.spawn_prepared(s, sink, None)
    }

    /// Remote jobs skip local command preparation.
    pub fn spawn_prepared(
        &self,
        s: JobSpec,
        mut sink: Box<dyn OutputSink>,
        prepare: Option<PrepareCommand>,
    ) -> JobHandle {
        match &self.0 {
            Backend::Null => {
                drop(s);
                sink.start_failed(&JobError::Unsupported);
                sink.exited(&ExitInfo::NOT_STARTED);
                JobHandle(Shared::refused(JobError::Unsupported))
            }
            Backend::Real(service) => service.spawn(s, sink, prepare),
        }
    }

    /// Starts immediately and closes stdin. Dropping the future early runs the kill policy.
    /// A nonzero exit is a result. Cancellation returns [`JobError::Cancelled`].
    pub fn run(&self, s: JobSpec) -> impl Future<Output = Result<Finished, JobError>> + Send + 'static {
        let collector = Collector::new(&s.io);
        let cancel = s.cancel.clone();
        let handle = self.spawn(s, collector.sink());
        handle.close_stdin();
        let guard = handle.terminate_on_drop();
        async move {
            handle.started().await?;
            let exit = handle.exited().await;
            guard.disarm();
            if cancel.is_cancelled() {
                return Err(JobError::Cancelled);
            }
            Ok(collector.finish(exit))
        }
    }

    pub fn list(&self) -> Vec<JobInfo> {
        match &self.0 {
            Backend::Null => Vec::new(),
            Backend::Real(service) => service.list(),
        }
    }

    pub fn info(&self, id: JobId) -> Option<JobInfo> {
        let Backend::Real(service) = &self.0 else {
            return None;
        };
        let table = service.table.lock();
        table.get(id).map(Entry::current_info)
    }

    /// Keep the observer alive to receive job updates.
    pub fn observe(&self, observer: &Arc<JobObserver>) {
        if let Backend::Real(service) = &self.0 {
            let mut observers = service.observers.lock();
            observers.retain(|o| o.strong_count() != 0);
            observers.push(Arc::downgrade(observer));
        }
    }

    pub fn kill_owned_by(&self, o: &Owner) {
        if let Backend::Real(service) = &self.0 {
            service.terminate(|info| info.owner == *o);
        }
    }

    pub async fn stop_in(&self, dir: &std::path::Path, owners: &[Owner]) {
        let Backend::Real(service) = &self.0 else { return };
        let jobs: Vec<_> = service
            .table
            .lock()
            .values()
            .filter(|entry| {
                owners.contains(&entry.info.owner) && ned_platform::path::below(&entry.cwd, dir).is_some()
            })
            .map(|entry| entry.handle.clone())
            .collect();
        for job in &jobs {
            job.terminate();
        }
        for job in jobs {
            job.exited().await;
        }
    }

    pub fn kill_all(&self) {
        if let Backend::Real(service) = &self.0 {
            service.terminate(|_| true);
        }
    }

    /// Waits for all live jobs, pending starts and kill policies to finish.
    pub async fn wait_empty(&self) {
        if let Backend::Real(service) = &self.0 {
            loop {
                let ended = service.ended.notified();
                if service.is_drained() {
                    return;
                }
                ended.await;
            }
        }
    }

    /// Live jobs can be idle. A kill counts from the request, before escalation starts.
    pub fn is_idle(&self) -> bool {
        match &self.0 {
            Backend::Null => true,
            Backend::Real(service) => service.is_idle(&service.table.lock()),
        }
    }

    /// Check the table and pending work together so shutdown can't miss a final remote `TERM`.
    pub fn is_drained(&self) -> bool {
        match &self.0 {
            Backend::Null => true,
            Backend::Real(service) => service.is_drained(),
        }
    }
}

/// Runs the kill policy on drop unless disarmed.
#[derive(Debug)]
#[must_use = "dropping the guard terminates the job at once"]
pub struct TerminateGuard(Option<JobHandle>);

impl TerminateGuard {
    pub fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for TerminateGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.terminate();
        }
    }
}

/// Receives a job ID when the job enters the live list, its PID becomes available, or it leaves the list.
pub type JobObserver = dyn Fn(JobId) + Send + Sync;

pub(crate) struct Service {
    rt: tokio::runtime::Handle,
    env: Arc<EnvPolicy>,
    spawner: &'static Spawner,
    table: Mutex<SlotMap<JobId, Entry>>,
    observers: Mutex<Vec<std::sync::Weak<JobObserver>>>,
    ended: tokio::sync::Notify,
    starting: AtomicUsize,
    killing: AtomicUsize,
    threads: AtomicU64,
}

impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Service")
            .field("jobs", &self.table.lock().len())
            .field("starting", &self.starting)
            .field("killing", &self.killing)
            .finish_non_exhaustive()
    }
}

struct Entry {
    info: JobInfo,
    cwd: std::path::PathBuf,
    handle: JobHandle,
    cancel: CancelToken,
}

impl Entry {
    fn current_info(&self) -> JobInfo {
        JobInfo {
            pid: self.handle.0.pid(),
            ..self.info.clone()
        }
    }
}

impl Service {
    #[expect(
        clippy::expect_used,
        reason = "`insert_with_key` runs its closure exactly once, which fills `created`"
    )]
    fn spawn(
        self: &Arc<Self>,
        spec: JobSpec,
        sink: Box<dyn OutputSink>,
        prepare: Option<PrepareCommand>,
    ) -> JobHandle {
        let pty = matches!(spec.io, JobIo::Pty { .. });
        let takes_input = pty || matches!(spec.io, JobIo::Pipes { stdin: true, .. });
        let mut created = None;
        let mut table = self.table.lock();
        table.insert_with_key(|id| {
            let (shared, kills) =
                Shared::new(id, pty, takes_input, spec.cancel.child(), Arc::downgrade(self));
            let handle = JobHandle(shared);
            created = Some((handle.clone(), kills));
            Entry {
                cwd: spec.cwd.clone(),
                info: JobInfo {
                    id,
                    label: spec.label.clone(),
                    pid: None,
                    owner: spec.owner,
                    started: SystemTime::now(),
                    query_on_exit: spec.query_on_exit,
                    pty,
                    context: spec.context,
                },
                handle,
                cancel: spec.cancel.clone(),
            }
        });
        let (handle, kills) = created.expect("the closure ran");
        let input = spec.input.clone();
        let job = supervise::Job::new(Arc::clone(self), Arc::clone(&handle.0), spec, sink, kills);
        self.starting.fetch_add(1, Ordering::SeqCst);
        drop(table);
        self.changed(handle.id());
        if let Some(input) = input {
            // Jobs without stdin may refuse this write.
            let _ = handle.write(input);
            handle.close_stdin();
        }
        self.rt.spawn(job.run(prepare));
        handle
    }

    fn list(&self) -> Vec<JobInfo> {
        self.table.lock().values().map(Entry::current_info).collect()
    }

    fn is_drained(&self) -> bool {
        let table = self.table.lock();
        table.is_empty() && self.is_idle(&table)
    }

    fn is_idle(&self, table: &SlotMap<JobId, Entry>) -> bool {
        // Starting a kill policy increments `killing` before clearing its pending cancellation.
        // Observe the two in the opposite order so a handoff cannot look idle.
        self.starting.load(Ordering::SeqCst) == 0
            && !table
                .values()
                .any(|entry| entry.cancel.is_cancelled() && entry.handle.0.cancellation_pending())
            && self.killing.load(Ordering::SeqCst) == 0
    }

    fn terminate(&self, which: impl Fn(&JobInfo) -> bool) {
        let chosen: Vec<JobHandle> = self
            .table
            .lock()
            .values()
            .filter(|entry| which(&entry.info))
            .map(|entry| entry.handle.clone())
            .collect();
        for handle in chosen {
            handle.terminate();
        }
    }

    pub(crate) fn forget(&self, id: JobId) {
        self.table.lock().remove(id);
        self.ended.notify_waiters();
        self.changed_contained(id);
    }

    /// An insertion observer may unwind through `spawn`, ending the job.
    fn changed(&self, id: JobId) {
        for observer in self.observers() {
            observer(id);
        }
    }

    /// A PID or removal observer mustn't unwind through the job's state transition.
    fn changed_contained(&self, id: JobId) {
        for observer in self.observers() {
            if let Err(panic) = ned_base::trace::catch(|| observer(id)) {
                ned_base::thread::report_contained(ned_base::Role::Service, &panic);
            }
        }
    }

    fn observers(&self) -> Vec<Arc<JobObserver>> {
        self.observers
            .lock()
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .collect()
    }

    pub(crate) fn left_start(&self) {
        self.starting.fetch_sub(1, Ordering::SeqCst);
        self.ended.notify_waiters();
    }

    pub(crate) fn begin_kill(self: &Arc<Self>) -> Killing {
        self.killing.fetch_add(1, Ordering::SeqCst);
        Killing(Arc::clone(self))
    }

    pub(crate) fn escalate(
        self: &Arc<Self>,
        target: Target,
        policy: KillPolicy,
        exited: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<bool> {
        let killing = self.begin_kill();
        self.rt.spawn(async move {
            let gone = crate::kill::escalate(target, policy, exited).await;
            if !gone {
                tracing::warn!(target: "ned_proc", "the kill policy could not confirm that the job ended");
            }
            drop(killing);
            gone
        })
    }

    pub(crate) fn thread_name(&self, pty: bool) -> String {
        let n = self.threads.fetch_add(1, Ordering::Relaxed);
        if pty {
            format!("ned-pty-{n}")
        } else {
            format!("ned-pipe-{n}")
        }
    }
}

pub(crate) struct Killing(Arc<Service>);

impl Drop for Killing {
    fn drop(&mut self) {
        self.0.killing.fetch_sub(1, Ordering::SeqCst);
        self.0.ended.notify_waiters();
    }
}

#[derive(Clone)]
pub struct JobHandle(Arc<Shared>);

impl std::fmt::Debug for JobHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobHandle")
            .field("id", &self.0.id())
            .field("phase", &self.0.phase())
            .finish()
    }
}

impl JobHandle {
    /// The null service returns a null ID.
    pub fn id(&self) -> JobId {
        self.0.id()
    }

    /// A relayed job reports the local relay's PID.
    /// [`JobError::Unconfirmed`] means the host may already have run the job.
    pub async fn started(&self) -> Result<Pid, JobError> {
        self.0.started().await
    }

    /// Why the job could not start, recorded before the sink's `start_failed` and `exited`.
    pub fn start_error(&self) -> Option<&JobError> {
        self.0.start_error.get()
    }

    /// The actual program a remote job starts, once the host and its shell have been resolved.
    pub fn remote_program(&self) -> Option<&OsStr> {
        self.0.remote_program.get().map(OsString::as_os_str)
    }

    /// Queues up to 1,024 chunks even before startup. A full queue returns [`JobError::Busy`].
    /// [`JobError::Exited`] can also mean the job has no input or stopped reading.
    pub fn write(&self, b: Bytes) -> Result<(), JobError> {
        self.0.write(b)
    }

    /// Queue an answer without local terminal echo. Await the receipt to check delivery.
    pub fn write_secret(&self, b: Bytes) -> Result<WriteReceipt, JobError> {
        self.0.io().write_secret(b).map_err(|err| self.0.write_error(err))
    }

    /// Maximum bytes before the newline, if the local terminal buffers whole lines.
    pub fn line_limit(&self) -> Option<usize> {
        self.0.io().line_limit()
    }

    /// When the terminal may still be starting, report a canonical line limit before writing any bytes.
    pub fn write_if_raw(&self, bytes: Bytes, secret: bool) -> Result<WriteReceipt, JobError> {
        self.0
            .io()
            .write_if_raw(bytes, secret)
            .map_err(|err| self.0.write_error(err))
    }

    /// The receipt reports whether the whole write went out.
    pub fn write_confirmed(&self, b: Bytes) -> Result<WriteReceipt, JobError> {
        self.0
            .io()
            .write_confirmed(b)
            .map_err(|err| self.0.write_error(err))
    }

    /// The writer rejects stale input before writing any of it.
    pub fn write_if(&self, b: Bytes, current: InputCheck) -> Result<WriteReceipt, JobError> {
        self.0
            .io()
            .write_if(b, current)
            .map_err(|err| self.0.write_error(err))
    }

    /// Terminal replies take priority over typing and are dropped before startup.
    pub fn reply(&self, b: Bytes) {
        self.0.reply(b);
    }

    /// Drains queued input first. PTYs receive their end-of-file character.
    pub fn close_stdin(&self) {
        self.0.close_input();
    }

    /// Pending resizes coalesce to the latest size.
    pub fn resize(&self, s: PtySize) {
        self.0.resize(s);
    }

    /// Whether the job's local terminal reads whole lines with echo off.
    pub fn hidden_input(&self) -> bool {
        self.0.io().hidden_input()
    }

    /// Sends the first step of the kill policy to the job's process group.
    pub fn interrupt(&self) {
        self.0.kill(Kill::Interrupt);
    }

    /// Requests the whole kill policy and returns immediately.
    pub fn terminate(&self) {
        self.0.kill(Kill::Terminate);
    }

    pub fn terminate_on_drop(&self) -> TerminateGuard {
        TerminateGuard(Some(self.clone()))
    }

    /// Resolves when the job has ended, after its sink heard `exited`.
    pub async fn exited(&self) -> ExitInfo {
        self.0.exited().await
    }

    /// Whether the supervisor ran the kill policy, including during shutdown.
    pub fn was_stopped(&self) -> bool {
        self.0.was_stopped()
    }

    pub fn is_done(&self) -> bool {
        matches!(self.0.phase(), state::Phase::Ended { .. })
    }

    pub fn is_pty(&self) -> bool {
        self.0.is_pty()
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use ned_base::CancelToken;

    use super::*;
    use crate::kill::KillPolicy;
    use crate::output::OutputBatch;
    use crate::spec::{Capture, ChildContext, Session};

    fn spec() -> JobSpec {
        JobSpec {
            program: OsString::from("true"),
            args: Vec::new(),
            cwd: PathBuf::from("/"),
            context: ChildContext::Job,
            extra_env: Vec::new(),
            io: JobIo::Pipes {
                stdin: false,
                stdout: Capture::Collect { limit: 1 << 20 },
                stderr: Capture::Discard,
            },
            input: None,
            label: "true".into(),
            session: Session::Group,
            owner: Owner::Editor,
            kill: KillPolicy::immediate(),
            cancel: CancelToken::detached(),
            query_on_exit: false,
        }
    }

    fn block_on<F: Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime")
            .block_on(f)
    }

    fn unpolled_jobs() -> (tokio::runtime::Runtime, Jobs) {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let jobs = Jobs::start(rt.handle().clone(), Arc::default()).unwrap();
        (rt, jobs)
    }

    #[test]
    fn an_observer_panicking_on_the_pid_or_the_removal_still_lets_the_job_end() {
        let exit = ExitInfo {
            status: ExitStatus::Code(0),
            duration: Duration::ZERO,
            core_dumped: false,
        };
        for on_removal in [false, true] {
            let (rt, jobs) = unpolled_jobs();
            let observer: Arc<JobObserver> = {
                let jobs = jobs.clone();
                Arc::new(move |id| {
                    let info = jobs.info(id);
                    let fails = match &info {
                        None => on_removal,
                        Some(info) => !on_removal && info.pid.is_some(),
                    };
                    assert!(!fails, "observer failed");
                })
            };
            jobs.observe(&observer);
            let handle = jobs.spawn(spec(), Collector::limited(1).sink());
            handle.0.running(42);
            assert!(jobs.is_idle(), "the job left Starting");
            handle.0.end(Some(42), exit, None);
            assert!(jobs.list().is_empty());
            assert_eq!(block_on(handle.exited()), exit, "on removal: {on_removal}");
            drop(rt);
        }
    }

    #[test]
    fn a_queued_termination_counts_even_after_the_io_thread_finishes() {
        let (rt, jobs) = unpolled_jobs();
        let handle = jobs.spawn(spec(), Collector::limited(1).sink());
        handle.0.running(42);
        handle.terminate();
        handle.0.end(Some(42), ExitInfo::NOT_STARTED, None);
        assert!(jobs.list().is_empty());
        assert!(!jobs.is_drained(), "the supervisor still owes the kill");
        drop(rt);
        assert!(jobs.is_drained(), "dropping the queue released the request");
    }

    #[test]
    fn a_child_whose_io_cannot_start_is_gone_before_the_job_ends() {
        use ned_platform::pty::{OutputHandler, Stream};

        struct Ignore;
        impl OutputHandler for Ignore {
            fn output(&mut self, _: Stream, _: Bytes) {}
            fn finished(&mut self) {}
        }

        struct Footer(PathBuf, Arc<Mutex<Option<bool>>>);
        impl OutputSink for Footer {
            fn batch(&mut self, _: OutputBatch) {}
            fn exited(&mut self, _: &ExitInfo) {
                let pid = (0..200).find_map(|_| {
                    let pid = std::fs::read_to_string(&self.0)
                        .ok()
                        .filter(|pid| pid.ends_with('\n'));
                    if pid.is_none() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    pid
                });
                let alive = pid.is_some_and(|pid| {
                    std::process::Command::new(ned_platform::test_tools::posix_sh())
                        .args(["-c", &format!("kill -0 {}", pid.trim())])
                        .status()
                        .is_ok_and(|status| status.success())
                });
                *self.1.lock() = Some(alive);
            }
        }

        if !ned_platform::test_tools::unix_only("It asks the shell whether the child still runs.") {
            return;
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let env = Arc::new(EnvPolicy::from_process());
        let jobs = Jobs::start(rt.handle().clone(), Arc::clone(&env)).unwrap();
        let dir = ned_platform::test_tools::Scratch::new("io-start-kill").unwrap();
        let pid_file = dir.join("pid");
        // A pipe job: its child runs at once, before its I/O is attached.
        let pipe_job = |script: String| JobSpec {
            program: ned_platform::test_tools::posix_sh(),
            args: vec!["-c".into(), script.into()],
            cwd: dir.to_path_buf(),
            ..spec()
        };
        let (cmd, io) = crate::pipes::command(
            &env,
            &pipe_job("exit 0".into()),
            false,
            Capture::Discard,
            Capture::Discard,
        );
        let mut occupant = rt.block_on(Spawner::global().unwrap().spawn(cmd, io)).unwrap();
        let alive = Arc::new(Mutex::new(None));
        let job = pipe_job(format!("echo $$ > '{}'; exec sleep 30", pid_file.display()));
        let handle = jobs.spawn(job, Box::new(Footer(pid_file.clone(), Arc::clone(&alive))));
        handle
            .0
            .start_io(
                "test-io".into(),
                occupant.pid(),
                occupant.take_io().unwrap(),
                Box::new(Ignore),
            )
            .unwrap();
        rt.block_on(occupant.wait()).unwrap();
        handle.0.io().process_exited();
        assert_eq!(rt.block_on(handle.exited()), ExitInfo::NOT_STARTED);
        assert_eq!(*alive.lock(), Some(false), "the child ran past the job's end");
    }

    #[test]
    fn a_kill_counted_before_the_job_left_keeps_the_service_from_draining() {
        if !ned_platform::test_tools::unix_only("Its job is a shell script.") {
            return;
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let jobs = Jobs::start(rt.handle().clone(), Arc::new(EnvPolicy::from_process())).unwrap();
        let Backend::Real(service) = &jobs.0 else {
            unreachable!("a real service");
        };
        let dir = ned_platform::test_tools::Scratch::new("drained").unwrap();
        let release = dir.join("release");
        let job = JobSpec {
            program: ned_platform::test_tools::posix_sh(),
            args: vec![
                "-c".into(),
                format!("while test ! -f '{}'; do sleep 0.01; done", release.display()).into(),
            ],
            cwd: dir.to_path_buf(),
            ..spec()
        };
        struct Quiet;
        impl OutputSink for Quiet {
            fn batch(&mut self, _: OutputBatch) {}
            fn exited(&mut self, _: &ExitInfo) {}
        }
        let handle = jobs.spawn(job, Box::new(Quiet));
        rt.block_on(handle.started()).unwrap();
        let idle_while_listed = jobs.is_idle();
        let killing = service.begin_kill();
        std::fs::write(&release, "").unwrap();
        rt.block_on(handle.exited());
        assert!(idle_while_listed && jobs.list().is_empty(), "the two reads apart");
        assert!(!jobs.is_drained(), "the kill under way");
        drop(killing);
        assert!(jobs.is_drained());
    }
}
