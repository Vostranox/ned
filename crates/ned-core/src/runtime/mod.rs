// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The core loop handles the wake that started the turn before draining input and budgeted service work.

pub mod batch_apply;
pub mod core_loop;
pub mod defer;
pub mod feed;
pub mod gate;
pub mod inbox;
pub mod services;
pub mod spawn;
pub mod supervisor;
pub mod task;
pub mod timer;
pub mod waits;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{CancelToken, InvocationId, TaskId};
use ned_display::ClipboardClient;
use ned_text::MergeKey;
use tokio::sync::Notify;
use tokio::sync::futures::Notified;

use self::batch_apply::Streams;
pub use self::batch_apply::{Applier, BatchApply, Progress, StreamStep};
pub use self::core_loop::{CoreLoop, CoreStats, EXIT_COMMAND, PublishedViews, QUIT_COMMAND};
pub use self::defer::{MAX_DEPTH, ScriptCall, Then};
pub use self::gate::{GateState, HighlightHold, InputGate, PendingMenuInput};
pub use self::inbox::{
    Apply, CallError, CoreSender, ServiceLane, ServiceMsg, SpawnFn, WakeKey, service_lane,
};
pub use self::services::{FontFamilies, FontLister, NoFonts, Services, UiWaker, font_families};
pub use self::supervisor::{STALLS_KEPT, Stall, StallOracle, Stopwatch};
use self::task::{Running, Tasks};
pub use self::task::{TaskHandle, TaskScope};
pub use self::timer::Timers;
use crate::edit::open_tx::Origin;
use crate::registry::{RegisterError, Registrar};

/// A wake during a turn would only cost an empty turn. The loop already sees those changes.
#[derive(Debug, Default)]
pub(crate) struct LoopWake {
    notify: Notify,
    in_turn: Cell<bool>,
}

impl LoopWake {
    pub(crate) fn wake(&self) {
        if !self.in_turn.get() {
            self.notify.notify_one();
        }
    }

    pub(crate) fn woken(&self) -> Notified<'_> {
        self.notify.notified()
    }
}

/// The runtime state beside the editor in the core cell. Everything here is reached
/// through `&self` while the editor may be borrowed, so it lives in cells.
pub(crate) struct RuntimeCx {
    pub(crate) gate: InputGate,
    pub(crate) scripts: defer::ScriptQueue,
    pub(crate) wake: Rc<LoopWake>,
    pub(crate) tasks: Tasks,
    /// Invocations that are running, by id (nested invocations share their outer id).
    pub(crate) running: RefCell<Running>,
    /// The invocation whose segment is being polled; its edits join the segment's transactions.
    pub(crate) segment: Cell<Option<InvocationId>>,
    pub(crate) task: Cell<Option<TaskId>>,
    /// The origin of the task being polled (a ned-api or agent call). `Cx::edit` attributes edits to it.
    pub(crate) origin: Cell<Option<Origin>>,
    /// Merge key for edits outside a segment, scoped to the current poll.
    pub(crate) merge: Cell<Option<MergeKey>>,
    pub(crate) streams: Streams,
    pub(crate) clipboard: RefCell<Option<ClipboardClient>>,
    pub(crate) stats: CoreStats,
    pub(crate) oracle: StallOracle,
    pub(crate) idle: tokio::sync::Notify,
    pub(crate) front: Rc<feed::FrontQueue>,
}

impl RuntimeCx {
    pub(crate) fn new(sv: &Services) -> Self {
        // Resolve the launch PATH once on an I/O worker, before terminal and shell commands use it.
        if ned_platform::RUNNING_ON_WINDOWS {
            let cpu = sv.cpu.clone();
            sv.rt.spawn(async move {
                let _ = cpu
                    .run(ned_base::Prio::Io, ned_base::CancelToken::detached(), |_| {
                        ned_platform::env::shell::preferred_terminal_shell()
                    })
                    .await;
            });
        }
        let gate = InputGate::with_clock(
            Arc::clone(&sv.clock),
            InputGate::GATE_MS,
            InputGate::QUIET_MS,
            sv.publisher.interrupt_keys(),
        );
        let wake = Rc::clone(gate.waker());
        Self {
            gate,
            scripts: defer::ScriptQueue::default(),
            wake,
            tasks: Tasks::default(),
            running: RefCell::new(Running::default()),
            segment: Cell::new(None),
            task: Cell::new(None),
            origin: Cell::new(None),
            merge: Cell::new(None),
            streams: Streams::default(),
            clipboard: RefCell::new(None),
            stats: CoreStats::default(),
            oracle: StallOracle::default(),
            idle: tokio::sync::Notify::new(),
            front: Rc::default(),
        }
    }

    pub(crate) fn turn(&self) -> TurnGuard<'_> {
        self.wake.in_turn.set(true);
        TurnGuard(&self.wake.in_turn)
    }

    pub(crate) fn changed(&self) {
        self.wake.wake();
    }

    /// The token the work being polled observes: its tracked task's, or, in an invocation's first poll,
    /// the invocation's. Work keeps it after its invocation ended or was backgrounded.
    pub(crate) fn work_cancel(&self) -> Option<CancelToken> {
        if let Some(task) = self.task.get() {
            return self.tasks.cancel(task);
        }
        let inv = self.segment.get()?;
        Some(self.running.try_borrow().ok()?.get(inv)?.cancel.clone())
    }
}

pub(crate) struct TurnGuard<'a>(&'a Cell<bool>);

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
