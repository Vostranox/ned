// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! A job's supervisor must report an exit even on panic or runtime shutdown.
//! Once I/O starts, its thread drains the output and delivers the exit to the sink.

use std::ffi::OsStr;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{CancelToken, ErrorKind, Role, thread, trace};
use ned_platform::proc::{Child, Pid, Session, SpawnCommand, SpawnIo};
use ned_platform::pty::{OutputHandler, Stream};
use ned_platform::remote::relay::{Abort, Piece, Pieces, Streamed};
use ned_platform::remote::wsl;
use tokio::sync::{mpsc, watch};
use tokio_util::bytes::Bytes;

use super::state::{ExitSlot, Kill, Request, Shared};
use super::{ExitInfo, ExitStatus, INTERRUPTED, JobError, KILLED, Service};
use crate::kill::{GroupSignal, Target};
use crate::output::{OutputBatch, OutputSink, OutputStream};
use crate::remote::{Relayed, RemoteGroup};
use crate::spec::{ChildContext, JobIo, JobSpec};
use crate::{pipes, pty};

pub(crate) struct Job {
    service: Arc<Service>,
    shared: Arc<Shared>,
    spec: JobSpec,
    sink: Option<Box<dyn OutputSink>>,
    kills: mpsc::UnboundedReceiver<Request>,
    exit: Arc<ExitSlot>,
    began: Instant,
    io_started: bool,
    handed_over: bool,
}

impl Job {
    pub(crate) fn new(
        service: Arc<Service>,
        shared: Arc<Shared>,
        spec: JobSpec,
        sink: Box<dyn OutputSink>,
        kills: mpsc::UnboundedReceiver<Request>,
    ) -> Job {
        Job {
            service,
            shared,
            spec,
            sink: Some(sink),
            kills,
            exit: Arc::new(ExitSlot::default()),
            began: Instant::now(),
            io_started: false,
            handed_over: false,
        }
    }

    pub(crate) async fn run(mut self, mut prepare: Option<super::PrepareCommand>) {
        if self.spec.cancel.is_cancelled() {
            return self.never_started(JobError::Cancelled);
        }
        let mut host_group = None;
        if crate::remote::is_remote_job(&self.spec) {
            prepare = None;
            let cancel = self.spec.cancel.clone();
            let localized = tokio::select! {
                localized = crate::remote::localize(&mut self.spec) => localized,
                () = cancel.cancelled() => Err(JobError::Cancelled),
                Some(_) = self.kills.recv() => Err(JobError::Cancelled),
            };
            let mut remote = match localized {
                Ok(remote) => remote,
                Err(error) => return self.never_started(error),
            };
            let _ = self
                .shared
                .remote_program
                .set(std::mem::take(&mut remote.program));
            host_group = remote.compile_group(self.spec.context);
            let relay = remote.take_relay();
            let Some(mut sink) = self.sink.take() else {
                return self.never_started(JobError::Cancelled);
            };
            sink = remote.wrap(sink, Arc::downgrade(&self.service));
            if let Some(relay) = relay {
                match self.relayed(Arc::new(relay), sink).await {
                    Some((job, refused)) => (self, sink) = (job, refused),
                    None => return,
                }
            }
            self.sink = Some(sink);
        }
        let (mut command, io) = command(&self.service, &self.spec);
        if let Some(prepare) = prepare {
            let prepared = self.service.rt.spawn_blocking(move || {
                prepare(&mut command);
                command
            });
            let result = tokio::select! {
                result = prepared => result,
                () = self.spec.cancel.cancelled() => return self.never_started(JobError::Cancelled),
                Some(_) = self.kills.recv() => return self.never_started(JobError::Cancelled),
            };
            command = match result {
                Ok(command) => command,
                Err(err) => {
                    let error = spawn_error(&self.spec.program, &io::Error::other(err));
                    return self.never_started(error);
                }
            };
        }
        // A hanging `wsl.exe` keeps only the job that needs its answer, and only until it is stopped.
        if wsl::spawn_needs_default(&command) {
            tokio::select! {
                biased;
                () = self.spec.cancel.cancelled() => return self.never_started(JobError::Cancelled),
                Some(_) = self.kills.recv() => return self.never_started(JobError::Cancelled),
                _ = wsl::session_default() => {}
            }
        }
        // Once claimed, Git needs the normal interrupt to remove its lock.
        let spawned = self
            .service
            .spawner
            .spawn_cancellable(command, io, &self.shared.pending_start)
            .await
            .map_err(|err| spawn_error(&self.spec.program, &err));
        let mut child = match spawned {
            Ok(Some(child)) => child,
            Ok(None) => return self.never_started(JobError::Cancelled),
            Err(error) => return self.never_started(error),
        };
        let pid = child.pid();
        if let Err(err) = self.start_io(&mut child, host_group.clone()) {
            // Reap before reporting failure so a waiter can't start a conflicting job.
            // If signalling failed, avoid an unbounded wait and let drop retry.
            match child.group().signal(GroupSignal::Kill) {
                Ok(()) => {
                    if let Err(err) = child.wait().await {
                        tracing::warn!(target: "ned_proc", %err, "a child whose I/O did not start was not reaped");
                    }
                }
                Err(err) => {
                    tracing::warn!(target: "ned_proc", %err, "a child whose I/O did not start was not killed");
                }
            }
            drop(child);
            let error = spawn_error(&self.spec.program, &err);
            return self.never_started(error);
        }
        self.io_started = true;
        self.shared.running(pid);
        let target = Target::new(
            child.group(),
            self.leads_session(),
            self.shared.is_pty().then(|| self.shared.io().clone()),
            host_group,
        );
        let (leader, exited) = watch::channel(false);
        let (mut status, core_dumped, mut escalation) = self.supervise(&mut child, &target, &exited).await;
        leader.send_replace(true);
        if let Some(host) = &target.host {
            // The preamble and a stop request can both arrive after the transport exits.
            // Let the actor drain, but withhold the footer until every queued stop is covered.
            self.shared.io().process_exited();
            if escalation.is_none() {
                escalation = tokio::select! {
                    task = self.supervise_drain(&target, &exited) => task,
                    () = host.drained() => {
                        self.kills.close();
                        self.supervise_drain(&target, &exited).await
                    }
                };
            }
        }
        let killed = escalation.is_some();
        // A hook or compiler can keep writing after its parent exits on INT.
        // Finish the bounded kill policy before a new write or build can start.
        if let Some(task) = escalation
            && matches!(self.spec.context, ChildContext::Git | ChildContext::Compile)
        {
            let gone = task.await.unwrap_or(false);
            if !gone && target.host.is_some() && status == ExitStatus::Code(0) {
                // A successful transport exit cannot confirm that the host stopped the build.
                status = ExitStatus::Code(crate::remote::SSH_ENDED);
            }
        }
        let exit = ExitInfo {
            status,
            duration: self.began.elapsed(),
            core_dumped,
        };
        self.exit.fill(exit);
        self.handed_over = true;
        if target.host.is_none() {
            self.shared.io().process_exited();
            if !killed {
                drop(self.supervise_drain(&target, &exited).await);
            }
        }
    }

    async fn supervise_drain(
        &mut self,
        target: &Target,
        exited: &watch::Receiver<bool>,
    ) -> Option<tokio::task::JoinHandle<bool>> {
        // Hold the queued request until the service counts the escalation.
        let _pending = loop {
            tokio::select! {
                // A remote compile closes its queue just before publishing the exit.
                // For other jobs a closed queue means the job already ended.
                biased;
                request = self.kills.recv() => match request {
                    Some(request) if request.kind == Kill::Interrupt => {
                        if let Some(signal) = self.spec.kill.first_signal() {
                            target.signal(signal);
                        }
                    }
                    Some(request) => break Some(request),
                    None if target.host.is_some() && self.spec.cancel.is_cancelled() => break None,
                    None => return None,
                },
                () = self.spec.cancel.cancelled() => break None,
            }
        };
        Some(self.start_policy(target, exited))
    }

    fn leads_session(&self) -> bool {
        self.shared.is_pty() || self.spec.session == Session::New
    }

    fn start_io(&mut self, child: &mut Child, host_group: Option<Arc<RemoteGroup>>) -> io::Result<()> {
        let io = child
            .take_io()
            .ok_or_else(|| io::Error::other("the child's descriptors are gone"))?;
        let handler = SinkHandler {
            host_group,
            sink: self.sink.take(),
            shared: Arc::clone(&self.shared),
            exit: Arc::clone(&self.exit),
            cancel: self.spec.cancel.clone(),
            pid: child.pid(),
        };
        let name = self.service.thread_name(self.shared.is_pty());
        self.shared
            .start_io(name, child.pid(), io, Box::new(handler))
            .inspect_err(|_| {
                self.sink = self.exit.returned_sink.lock().take();
            })
    }

    async fn supervise(
        &mut self,
        child: &mut Child,
        target: &Target,
        exited: &watch::Receiver<bool>,
    ) -> (ExitStatus, bool, Option<tokio::task::JoinHandle<bool>>) {
        let mut escalation = None;
        let mut interrupted = false;
        loop {
            tokio::select! {
                status = child.wait() => {
                    let (status, dumped) = match status {
                        // Windows can deliver Ctrl-Break during library loading.
                        Ok(exit) if interrupted && exit.interrupted_while_starting() => {
                            (ExitStatus::Signal(INTERRUPTED), false)
                        }
                        Ok(exit) => (ExitStatus::from(exit), exit.core_dumped()),
                        Err(err) => {
                            tracing::warn!(target: "ned_proc", %err, "a job's exit cannot be awaited");
                            (ExitStatus::Signal(KILLED), false)
                        }
                    };
                    return (status, dumped, escalation);
                }
                Some(request) = self.kills.recv() => match request.kind {
                    Kill::Interrupt => {
                        if let Some(signal) = self.spec.kill.first_signal() {
                            interrupted |= signal == GroupSignal::Interrupt;
                            target.signal(signal);
                        }
                    }
                    Kill::Terminate if escalation.is_none() => {
                        interrupted |= self.spec.kill.first_signal() == Some(GroupSignal::Interrupt);
                        escalation = Some(self.start_policy(target, exited));
                    }
                    Kill::Terminate => {}
                },
                () = self.spec.cancel.cancelled(), if escalation.is_none() => {
                    interrupted |= self.spec.kill.first_signal() == Some(GroupSignal::Interrupt);
                    escalation = Some(self.start_policy(target, exited));
                }
            }
        }
    }

    /// Count the escalation before clearing the request so `Jobs::is_idle` can't miss it.
    fn start_policy(&self, target: &Target, exited: &watch::Receiver<bool>) -> tokio::task::JoinHandle<bool> {
        let task = self
            .service
            .escalate(target.clone(), self.spec.kill.clone(), exited.clone());
        self.shared.policy_started();
        task
    }

    /// Return the job and sink for local fallback only if no relay accepted the request.
    async fn relayed(
        mut self,
        relay: Arc<Relayed>,
        sink: Box<dyn OutputSink>,
    ) -> Option<(Job, Box<dyn OutputSink>)> {
        let pieces = RelayPieces {
            sink: Some(sink),
            shared: Arc::clone(&self.shared),
            pid: None,
            broken: false,
        };
        let abort = Abort::default();
        let (ended, gone) = watch::channel(false);
        let mut terminating = false;
        let mut signalled = false;
        let streamed = {
            let run = relay.stream(abort.clone(), pieces);
            tokio::pin!(run);
            loop {
                tokio::select! {
                    streamed = &mut run => break streamed,
                    Some(request) = self.kills.recv() => match request.kind {
                        Kill::Interrupt => {
                            if let Some(signal) = self.spec.kill.first_signal() {
                                signalled = true;
                                let relay = Arc::clone(&relay);
                                self.service.rt.spawn(async move { relay.signal(signal, SIGNAL_WAIT).await });
                            }
                        }
                        Kill::Terminate if !terminating => {
                            terminating = true;
                            signalled = true;
                            self.relay_policy(Arc::clone(&relay), abort.clone(), gone.clone());
                        }
                        Kill::Terminate => {}
                    },
                    () = self.spec.cancel.cancelled(), if !terminating => {
                        terminating = true;
                        signalled = true;
                        self.relay_policy(Arc::clone(&relay), abort.clone(), gone.clone());
                    }
                }
            }
        };
        ended.send_replace(true);
        let (pieces, ran) = match streamed {
            Streamed::Refused(RelayPieces { sink: Some(sink), .. }) if !terminating => {
                return Some((self, sink));
            }
            Streamed::Refused(pieces) => (pieces, None),
            Streamed::Ran(pieces, ran) => (pieces, Some(ran)),
            Streamed::Gone => {
                self.handed_over = true;
                self.shared
                    .end(None, ExitInfo::NOT_STARTED, Some(JobError::Cancelled));
                return None;
            }
        };
        // Delivery can block on the consumer. Prefer a dedicated thread because another job's
        // relay reader can occupy the last blocking thread for its entire run.
        let rt = self.service.rt.clone();
        let (done, finished) = tokio::sync::oneshot::channel::<()>();
        let finish = move || {
            self.finish_relay(pieces, ran, terminating, signalled);
            let _ = done.send(());
        };
        let (hand, work) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let spawned = thread::spawn_named("ned-relay-end".into(), Role::Io, move || {
            if let Ok(finish) = work.recv() {
                finish();
            }
        });
        match spawned {
            Ok(_) => {
                let _ = hand.send(Box::new(finish));
            }
            Err(_) => drop(rt.spawn_blocking(finish)),
        }
        let _ = finished.await;
        None
    }

    fn finish_relay(
        mut self,
        mut pieces: RelayPieces,
        ran: Option<io::Result<i32>>,
        terminating: bool,
        signalled: bool,
    ) {
        let Some(ran) = ran else {
            self.sink = pieces.sink;
            return self.never_started(JobError::Cancelled);
        };
        // The relay waits for the stdout reader before sending the exit record.
        // Separate stderr can be capped by the relay.
        if ran.is_ok() && pieces.pid.is_some() {
            pieces.deliver(|sink| sink.ended(OutputStream::Stdout));
        }
        let lost = |err: &io::Error| Some(format!("{err}\n"));
        let (status, diagnostic) = match &ran {
            Ok(code) if signalled && (129..160).contains(code) => (ExitStatus::Signal(code - 128), None),
            Ok(code) => (ExitStatus::Code(*code), None),
            Err(_) if terminating => (ExitStatus::Signal(KILLED), None),
            // Treat a broken relay like a lost SSH connection so the sink requests host cleanup.
            Err(err) => (ExitStatus::Code(crate::remote::SSH_ENDED), lost(err)),
        };
        // The request went out, but the host never named the run's group: it may have run it.
        let unconfirmed = pieces.pid.is_none().then(|| {
            let (kind, message) = match &ran {
                Err(_) if terminating => (
                    ErrorKind::Cancelled,
                    "cancelled before its host answered".to_owned(),
                ),
                Err(err) => (ErrorKind::of_io(err), reason(err)),
                Ok(_) => (ErrorKind::Protocol, "its host named no process group".to_owned()),
            };
            JobError::Unconfirmed {
                program: self.spec.program.to_string_lossy().into_owned(),
                kind,
                message,
            }
        });
        self.end_relayed(pieces, status, diagnostic, unconfirmed);
    }

    /// Notify the sink before writing diagnostics so host cleanup can't stall on a full channel.
    fn end_relayed(
        mut self,
        mut pieces: RelayPieces,
        status: ExitStatus,
        diagnostic: Option<String>,
        error: Option<JobError>,
    ) {
        let exit = ExitInfo {
            status,
            duration: self.began.elapsed(),
            core_dumped: false,
        };
        if let Some(diagnostic) = diagnostic {
            pieces.ending(&exit);
            pieces.piece(Piece::Err(Bytes::from(diagnostic)));
        }
        self.exit.fill(exit);
        if let Some(sink) = pieces.sink {
            tell_exited(sink, &exit, Role::Service);
        }
        self.shared.io().abandon();
        self.shared.end(pieces.pid, exit, error);
        self.handed_over = true;
    }

    fn relay_policy(&self, relay: Arc<Relayed>, abort: Abort, mut gone: watch::Receiver<bool>) {
        let killing = self.service.begin_kill();
        self.shared.policy_started();
        let steps = self.spec.kill.steps.clone();
        self.service.rt.spawn(async move {
            let _killing = killing;
            for (signal, wait) in steps {
                // Allow time for the group ID even on short steps. Aborting the relay too early
                // leaves the job running in its own session.
                if *gone.borrow() {
                    return;
                }
                let sent = tokio::select! {
                    sent = relay.signal(signal, wait.max(SIGNAL_WAIT)) => sent,
                    _ = gone.wait_for(|gone| *gone) => return,
                };
                if !sent {
                    break;
                }
                if tokio::time::timeout(wait, gone.wait_for(|gone| *gone))
                    .await
                    .is_ok()
                {
                    return;
                }
            }
            if !*gone.borrow() {
                abort.fire();
            }
        });
    }

    fn never_started(&mut self, error: JobError) {
        let error = self.shared.start_error.get_or_init(|| error);
        if let Some(mut sink) = self.sink.take() {
            if let Err(panic) = trace::catch(|| sink.start_failed(error)) {
                thread::report_contained(Role::Service, &panic);
            }
            tell_exited(sink, &ExitInfo::NOT_STARTED, Role::Service);
        }
        self.exit.fill(ExitInfo::NOT_STARTED);
        self.shared.end(None, ExitInfo::NOT_STARTED, None);
        self.handed_over = true;
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if self.handed_over {
            return;
        }
        if !self.io_started {
            self.never_started(JobError::Cancelled);
            return;
        }
        // The task ended early; a running child is killed by its own drop.
        let killed = ExitInfo {
            status: ExitStatus::Signal(KILLED),
            duration: self.began.elapsed(),
            core_dumped: false,
        };
        self.exit.fill(killed);
        self.shared.io().process_exited();
    }
}

const SIGNAL_WAIT: Duration = Duration::from_secs(5);

struct RelayPieces {
    sink: Option<Box<dyn OutputSink>>,
    shared: Arc<Shared>,
    /// The local process of the relay that runs the job, once it runs.
    pid: Option<Pid>,
    /// After a panic, still deliver the exit so the wrapper can clean up.
    broken: bool,
}

impl RelayPieces {
    fn deliver(&mut self, send: impl FnOnce(&mut dyn OutputSink)) {
        let Some(sink) = self.sink.as_mut().filter(|_| !self.broken) else {
            return;
        };
        if let Err(panic) = trace::catch(|| send(sink.as_mut())) {
            thread::report_contained(Role::Service, &panic);
            self.broken = true;
        }
    }

    fn ending(&mut self, exit: &ExitInfo) {
        let Some(sink) = &mut self.sink else {
            return;
        };
        if let Err(panic) = trace::catch(|| sink.ending(exit)) {
            thread::report_contained(Role::Service, &panic);
            self.broken = true;
        }
    }
}

impl Pieces for RelayPieces {
    fn piece(&mut self, piece: Piece) {
        let (stream, bytes) = match piece {
            Piece::Started(pid) => {
                self.pid = Some(pid);
                self.shared.running(pid);
                return;
            }
            Piece::Out(bytes) => (OutputStream::Stdout, bytes),
            Piece::Err(bytes) => (OutputStream::Stderr, bytes),
        };
        self.deliver(|sink| sink.batch(OutputBatch { stream, bytes }));
    }
}

fn tell_exited(mut sink: Box<dyn OutputSink>, exit: &ExitInfo, role: Role) {
    if let Err(panic) = trace::catch(|| sink.exited(exit)) {
        thread::report_contained(role, &panic);
    }
}

fn command(service: &Service, spec: &JobSpec) -> (SpawnCommand, SpawnIo) {
    match spec.io {
        JobIo::Pipes {
            stdin,
            stdout,
            stderr,
        } => pipes::command(&service.env, spec, stdin, stdout, stderr),
        JobIo::Pty { size, profile } => pty::command(&service.env, spec, size, profile),
    }
}

pub(super) fn spawn_error(program: &OsStr, err: &io::Error) -> JobError {
    JobError::Spawn {
        program: program.to_string_lossy().into_owned(),
        kind: ErrorKind::of_io(err),
        message: reason(err),
    }
}

fn reason(err: &io::Error) -> String {
    let text = err.to_string();
    match err.raw_os_error() {
        Some(code) => text
            .strip_suffix(&format!(" (os error {code})"))
            .map(str::to_owned)
            .unwrap_or(text),
        None => text,
    }
}

struct SinkHandler {
    host_group: Option<Arc<RemoteGroup>>,
    sink: Option<Box<dyn OutputSink>>,
    shared: Arc<Shared>,
    exit: Arc<ExitSlot>,
    cancel: CancelToken,
    pid: Pid,
}

impl From<Stream> for OutputStream {
    fn from(stream: Stream) -> Self {
        match stream {
            Stream::Stdout => Self::Stdout,
            Stream::Stderr => Self::Stderr,
            Stream::Pty => Self::Pty,
        }
    }
}

impl OutputHandler for SinkHandler {
    fn output(&mut self, stream: Stream, bytes: Bytes) {
        if let Some(sink) = &mut self.sink {
            sink.batch(OutputBatch {
                stream: stream.into(),
                bytes,
            });
        }
    }

    fn ended(&mut self, stream: Stream) {
        if let Some(sink) = &mut self.sink {
            sink.ended(stream.into());
        }
    }

    fn finished(&mut self) {
        if let Some(host) = self.host_group.take() {
            host.finish_output();
        }
        let exit = self.exit.wait();
        if let Some(sink) = self.sink.take() {
            tell_exited(sink, &exit, Role::Pty);
        }
        // The supervisor may next wake after the queue closes.
        if self.cancel.is_cancelled() {
            self.shared.kill(Kill::Terminate);
        }
        self.shared.end(Some(self.pid), exit, None);
    }
}

impl Drop for SinkHandler {
    fn drop(&mut self) {
        // A failed start drops the handler before returning the error to the supervisor.
        // Give it back the sink so it can report the cause before the footer.
        if let Some(sink) = self.sink.take() {
            *self.exit.returned_sink.lock() = Some(sink);
        }
    }
}
