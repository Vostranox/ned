// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Shared job state. Input and resizes queue from creation, but terminal replies before startup are lost.

use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use ned_base::{CancelToken, JobId};
use ned_platform::proc::{ChildIo, Pid};
use ned_platform::pty::{OutputHandler, PtyIo, PtySize, WriteError};
use parking_lot::{Condvar, Mutex};
use tokio::sync::{mpsc, watch};
use tokio_util::bytes::Bytes;

use super::{ExitInfo, JobError, Killing, Service};

#[derive(Clone, Debug)]
pub(crate) enum Phase {
    Starting,
    Running(Pid),
    Ended { pid: Option<Pid>, exit: ExitInfo },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kill {
    Interrupt,
    Terminate,
}

/// A queued termination must keep shutdown waiting even if the I/O thread removes the job first.
pub(crate) struct Request {
    pub(super) kind: Kill,
    _pending: Option<Killing>,
}

pub(crate) struct Shared {
    id: JobId,
    pty: bool,
    pub(super) remote_program: OnceLock<OsString>,
    phase: watch::Sender<Phase>,
    pub(super) pending_start: CancelToken,
    pub(super) start_error: OnceLock<JobError>,
    policy_started: AtomicBool,
    io: PtyIo,
    /// The first `end` closes the queue. The supervisor can still drain earlier requests.
    kills: Mutex<Option<mpsc::UnboundedSender<Request>>>,
    /// Weak because the table holds the handles.
    service: Weak<Service>,
}

impl Shared {
    pub(crate) fn new(
        id: JobId,
        pty: bool,
        takes_input: bool,
        pending_start: CancelToken,
        service: Weak<Service>,
    ) -> (Arc<Shared>, mpsc::UnboundedReceiver<Request>) {
        let (kills, requests) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            id,
            pty,
            remote_program: OnceLock::new(),
            phase: watch::Sender::new(Phase::Starting),
            pending_start,
            start_error: OnceLock::new(),
            policy_started: AtomicBool::new(false),
            io: PtyIo::new(takes_input),
            kills: Mutex::new(Some(kills)),
            service,
        });
        (shared, requests)
    }

    pub(crate) fn refused(error: JobError) -> Arc<Shared> {
        let (shared, _requests) =
            Shared::new(JobId::default(), false, false, CancelToken::never(), Weak::new());
        shared.end(None, ExitInfo::NOT_STARTED, Some(error));
        shared
    }

    pub(crate) fn id(&self) -> JobId {
        self.id
    }

    pub(crate) fn is_pty(&self) -> bool {
        self.pty
    }

    pub(crate) fn io(&self) -> &PtyIo {
        &self.io
    }

    pub(crate) fn pid(&self) -> Option<Pid> {
        match &*self.phase.borrow() {
            Phase::Starting => None,
            Phase::Running(pid) => Some(*pid),
            Phase::Ended { pid, .. } => *pid,
        }
    }

    pub(crate) fn phase(&self) -> Phase {
        self.phase.borrow().clone()
    }

    pub(crate) async fn started(&self) -> Result<Pid, JobError> {
        let mut phase = self.phase.subscribe();
        let phase = phase
            .wait_for(|phase| !matches!(phase, Phase::Starting))
            .await
            .map(|phase| phase.clone());
        match phase {
            Ok(Phase::Running(pid) | Phase::Ended { pid: Some(pid), .. }) => Ok(pid),
            Ok(Phase::Ended { .. }) => Err(self.start_error.get().cloned().unwrap_or(JobError::Cancelled)),
            // The sender lives in `self`: unreachable while we are borrowed.
            Ok(Phase::Starting) | Err(_) => Err(JobError::Cancelled),
        }
    }

    pub(crate) async fn exited(&self) -> ExitInfo {
        let mut phase = self.phase.subscribe();
        match phase.wait_for(|phase| matches!(phase, Phase::Ended { .. })).await {
            Ok(phase) => match &*phase {
                Phase::Ended { exit, .. } => *exit,
                Phase::Starting | Phase::Running(_) => ExitInfo::NOT_STARTED,
            },
            Err(_) => ExitInfo::NOT_STARTED,
        }
    }

    pub(crate) fn running(&self, pid: Pid) {
        let was = self.phase.send_replace(Phase::Running(pid));
        if let Some(service) = self.service.upgrade() {
            service.changed_contained(self.id);
        }
        self.left_start(&was);
    }

    /// Remove the job from the table before publishing its exit so waiters find it gone.
    pub(crate) fn end(&self, pid: Option<Pid>, exit: ExitInfo, error: Option<JobError>) {
        if self.kills.lock().take().is_none() {
            return;
        }
        if pid.is_none() {
            self.io.abandon();
        }
        if let Some(service) = self.service.upgrade() {
            service.forget(self.id);
        }
        if let Some(error) = error {
            let _ = self.start_error.set(error);
        }
        let was = self.phase.send_replace(Phase::Ended { pid, exit });
        self.left_start(&was);
    }

    fn left_start(&self, was: &Phase) {
        if matches!(was, Phase::Starting)
            && let Some(service) = self.service.upgrade()
        {
            service.left_start();
        }
    }

    pub(crate) fn kill(&self, kind: Kill) {
        if let Some(kills) = self.kills.lock().as_ref() {
            let pending = match kind {
                Kill::Terminate => {
                    self.pending_start.cancel();
                    self.service.upgrade().map(|service| service.begin_kill())
                }
                Kill::Interrupt => None,
            };
            let _ = kills.send(Request {
                kind,
                _pending: pending,
            });
        }
    }

    pub(crate) fn policy_started(&self) {
        self.policy_started.store(true, Ordering::SeqCst);
    }

    pub(crate) fn was_stopped(&self) -> bool {
        self.policy_started.load(Ordering::SeqCst)
    }

    /// Cancellation counts until escalation starts or the job ends.
    pub(crate) fn cancellation_pending(&self) -> bool {
        !self.policy_started.load(Ordering::SeqCst) && self.kills.lock().is_some()
    }

    pub(crate) fn write(&self, bytes: Bytes) -> Result<(), JobError> {
        self.io.write(bytes).map_err(|err| self.write_error(err))
    }

    pub(super) fn write_error(&self, err: WriteError) -> JobError {
        match err {
            WriteError::Full(_) => JobError::Busy,
            WriteError::Closed(_) => self.ended_error(),
        }
    }

    pub(crate) fn reply(&self, bytes: Bytes) {
        self.io.reply(bytes);
    }

    pub(crate) fn close_input(&self) {
        self.io.close_input();
    }

    pub(crate) fn resize(&self, size: PtySize) {
        self.io.resize(size);
    }

    pub(crate) fn start_io(
        &self,
        name: String,
        pid: Pid,
        io: ChildIo,
        handler: Box<dyn OutputHandler>,
    ) -> std::io::Result<()> {
        self.io.start(name, pid, io, handler)
    }

    fn ended_error(&self) -> JobError {
        self.start_error.get().cloned().unwrap_or(JobError::Exited)
    }
}

/// The supervisor records the exit here so the I/O thread can deliver it after the last output.
#[derive(Default)]
pub(crate) struct ExitSlot {
    exit: Mutex<Option<ExitInfo>>,
    set: Condvar,
    /// Only used if the I/O thread could not start.
    pub(super) returned_sink: Mutex<Option<Box<dyn crate::OutputSink>>>,
}

impl ExitSlot {
    pub(crate) fn fill(&self, exit: ExitInfo) {
        let mut slot = self.exit.lock();
        if slot.is_none() {
            *slot = Some(exit);
            self.set.notify_all();
        }
    }

    /// Only the I/O thread may block here. The supervisor fills the slot even on drop.
    pub(crate) fn wait(&self) -> ExitInfo {
        let mut slot = self.exit.lock();
        loop {
            if let Some(exit) = *slot {
                return exit;
            }
            self.set.wait(&mut slot);
        }
    }
}
