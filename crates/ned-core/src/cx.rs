// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Access to the core-thread editor. Conflicting borrows return [`Reentrant`].
//! Inside `update` nothing calls Lua, allocates Lua values or awaits. Script hooks deferred with
//! [`Cx::fire`] and [`Cx::defer`] run right after the borrow is released, before `update` returns.
//! [`Cx::spawn`] starts tasks that are first polled after the borrow ends.

use std::any::Any;
use std::cell::RefCell;
use std::future::Future;
use std::panic::{self, AssertUnwindSafe, Location};
use std::rc::Rc;
use std::time::Instant;

use futures_util::future::LocalBoxFuture;
use ned_base::trace;
use ned_base::{BufferId, CancelToken, ErrorKind, Kinded, OptionId, ViewId};
use ned_display::ClipboardClient;
use ned_text::MergeKey;

use crate::command::def::CmdError;
use crate::command::invocation::Invocation;
use crate::edit::commit;
use crate::edit::open_tx::{Caps, Checkpoint, EditError, Origin, TxOwner, TxRef, TxSpec};
use crate::editor::Editor;
use crate::event::kinds::EventKind;
use crate::option::OptionError;
use crate::option::scope::OptScope;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::RuntimeCx;
use crate::runtime::batch_apply::StreamStep;
use crate::runtime::defer::{self, ScriptCall, Then};
use crate::runtime::gate::{InputGate, InterruptOffer};
use crate::runtime::services::Services;
use crate::runtime::task::{self, TaskHandle, TaskScope};
use crate::value::{Callback, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the editor is already in use (re-entered at {at})")]
pub struct Reentrant {
    pub at: &'static Location<'static>,
}

impl Kinded for Reentrant {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Reentrant
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UndoStep {
    merge: MergeKey,
    view: ViewId,
}

pub struct Cx<'a> {
    ed: &'a mut Editor,
    sv: &'a Services,
    rt: &'a RuntimeCx,
    core: &'a AsyncCx,
}

impl<'a> Cx<'a> {
    /// Flushes pending change sets before handing the editor to a pure callback.
    pub fn reader(&mut self) -> ReadCx<'_> {
        if self.ed.has_pending_flush() {
            self.ed.flush_all();
        }
        ReadCx {
            ed: self.ed,
            sv: self.sv,
        }
    }

    pub fn editor(&mut self) -> &mut Editor {
        self.ed
    }

    pub fn services(&self) -> &Services {
        self.sv
    }

    pub fn gate(&self) -> &InputGate {
        &self.rt.gate
    }

    pub fn is_running(&self, inv: ned_base::InvocationId) -> bool {
        self.rt
            .running
            .try_borrow()
            .is_ok_and(|running| running.get(inv).is_some())
    }

    pub(crate) fn runtime(&self) -> &RuntimeCx {
        self.rt
    }

    pub fn core(&self) -> AsyncCx {
        self.core.clone()
    }

    pub fn clipboard(&self) -> ClipboardClient {
        self.rt
            .clipboard
            .borrow()
            .clone()
            .unwrap_or_else(|| self.sv.clipboard.clone())
    }

    /// Rust hooks run now, scripts after the borrow ends. Run `then` after either to preserve order.
    /// A Rust panic rolls back the hook's edits but leaves the caller's edits intact.
    pub fn fire(&mut self, cb: &Callback, args: Vec<Value>, then: Option<Then>) {
        match cb {
            Callback::Rust(f) => {
                let before = commit::checkpoints(self.ed);
                let result = match trace::catch(|| f(self, &args)) {
                    Ok(result) => result.map_err(|err| err.into_script(self.gate().interrupt_key())),
                    Err(panic) => {
                        commit::rollback_to(self.ed, &before);
                        self.ed.taint();
                        Err(CmdError::Internal(panic).into_script(self.gate().interrupt_key()))
                    }
                };
                match then {
                    Some(then) => then(self, result),
                    None => {
                        if let Err(err) = result {
                            self.ed.report_error("hook", &CmdError::from(err));
                        }
                    }
                }
            }
            Callback::Script(script) => self.defer(ScriptCall {
                cb: Rc::clone(script),
                args,
                then,
            }),
        }
    }

    /// Events are delivered after the command.
    pub fn emit(&mut self, kind: EventKind, buffer: Option<BufferId>, args: Vec<Value>) {
        self.ed.queue_event(kind, buffer, args);
    }

    pub fn defer(&mut self, call: ScriptCall) {
        self.rt.scripts.push(call);
    }

    /// The task inherits its parent's origin.
    pub fn spawn(
        &mut self,
        scope: TaskScope,
        name: &str,
        f: impl FnOnce(AsyncCx) -> LocalBoxFuture<'static, ()> + 'static,
    ) -> TaskHandle {
        let core = self.core.clone();
        let origin = self.rt.origin.get();
        task::spawn_tracked(
            self.core,
            scope,
            name,
            Box::pin(async move { f(core).await }),
            true,
            origin,
            None,
        )
    }

    /// The running segment owns a new transaction. Outside a segment it commits when `update` ends.
    /// A busy list or shutdown blocks opening it. Other read-only checks happen on edit.
    pub fn edit(&mut self, b: BufferId) -> Result<TxRef<'_>, EditError> {
        let origin = self.rt.origin.get().unwrap_or(Origin::User);
        self.edit_with(b, origin, Caps::empty())
    }

    /// Origin and capabilities apply only when opening a transaction.
    /// Use [`external::apply`](crate::buffer::external::apply) for terminal changes.
    pub fn edit_with(&mut self, b: BufferId, origin: Origin, caps: Caps) -> Result<TxRef<'_>, EditError> {
        debug_assert!(
            origin != Origin::Terminal || self.ed.external_applies > 0,
            "a change of an external text outside buffer::external::apply"
        );
        let spec = self.tx_spec(origin, caps);
        self.ed.open_tx(b, spec)?;
        Ok(TxRef::new(self.ed, b))
    }

    /// Only the edit session may write its busy list.
    pub(crate) fn edit_session(&mut self, list: BufferId, caps: Caps) -> Result<TxRef<'_>, EditError> {
        let spec = self.tx_spec(Origin::Provider, caps);
        self.ed.open_session_tx(list, spec)?;
        Ok(TxRef::new(self.ed, list))
    }

    pub fn undo_step(&self) -> Option<UndoStep> {
        let inv = self.rt.segment.get()?;
        let running = self.rt.running.borrow();
        let info = running.get(inv)?;
        Some(UndoStep {
            merge: info.merge_key(inv),
            view: info.view,
        })
    }

    /// Join the step only while it holds the last change and differs from the saved text.
    /// Record cursors from the command's window even if focus has moved.
    pub fn edit_in_step(
        &mut self,
        b: BufferId,
        origin: Origin,
        caps: Caps,
        step: Option<UndoStep>,
    ) -> Result<TxRef<'_>, EditError> {
        let spec = TxSpec {
            merge: step.map(|step| step.merge),
            view: step.map(|step| step.view),
            ..self.tx_spec(origin, caps)
        };
        self.ed.open_tx(b, spec)?;
        Ok(TxRef::new(self.ed, b))
    }

    /// Also restores spans, derived structures and the issuing view's selections.
    pub fn rollback(&mut self, b: BufferId) {
        commit::rollback(self.ed, b);
    }

    pub fn attach_stream<S: StreamStep + 'static>(&mut self, stream: S) {
        self.rt.streams.attach(Box::new(stream));
    }

    fn tx_spec(&self, origin: Origin, caps: Caps) -> TxSpec {
        let running = self.rt.running.borrow();
        match self.rt.segment.get() {
            Some(inv) => {
                let info = running.get(inv);
                TxSpec {
                    owner: TxOwner::Segment(inv),
                    origin,
                    caps,
                    merge: info.map(|r| r.merge_key(inv)),
                    view: info.map(|r| r.view),
                    command: info.map(|r| r.command),
                }
            }
            None => TxSpec {
                owner: TxOwner::Call,
                origin,
                caps,
                merge: self.rt.merge.get(),
                view: None,
                command: None,
            },
        }
    }
}

/// Pending edits have already been mapped into selections and other positions.
pub struct ReadCx<'a> {
    ed: &'a Editor,
    sv: &'a Services,
}

impl<'a> ReadCx<'a> {
    pub fn editor(&self) -> &Editor {
        self.ed
    }

    pub fn services(&self) -> &Services {
        self.sv
    }
}

pub(crate) struct CoreCell {
    pub(crate) editor: RefCell<Editor>,
    pub(crate) sv: Services,
    pub(crate) rt: RuntimeCx,
}

/// Core-thread handle for use across awaits.
#[derive(Clone)]
pub struct AsyncCx(pub(crate) Rc<CoreCell>);

impl std::fmt::Debug for AsyncCx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncCx")
            .field("in_update", &self.in_update())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Activity {
    pub turns: u64,
    pub polls: u64,
    pub inputs: u64,
    pub tasks: usize,
    /// No invocation is known to the input gate.
    pub gate_idle: bool,
    pub gate_open: bool,
    pub scripts_queued: bool,
    pub streams_idle: bool,
    /// Includes idle streams and those waiting only on another thread.
    pub streams_wait_elsewhere: bool,
    /// The loop left budgeted work for a self-wake.
    pub work_left: bool,
    pub events_queued: bool,
    /// The last redisplay waited for the gate's quiet deadline.
    pub quiet: bool,
}

/// Drops the calls deferred by an `update` whose closure panicked: they belonged to rolled-back work.
struct DiscardOnUnwind<'a>(&'a RuntimeCx);

impl Drop for DiscardOnUnwind<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.scripts.discard();
        }
    }
}

/// Dropping the guard holds the lane again, even if the wait was cancelled.
pub struct OpenLane {
    core: AsyncCx,
    inv: ned_base::InvocationId,
}

impl Drop for OpenLane {
    fn drop(&mut self) {
        self.core.0.rt.gate.prompt_closed(self.inv);
    }
}

impl AsyncCx {
    pub fn new(mut editor: Editor, sv: Services) -> AsyncCx {
        let rt = RuntimeCx::new(&sv);
        editor.shared_metrics = Some(sv.metrics.clone());
        AsyncCx(Rc::new(CoreCell {
            editor: RefCell::new(editor),
            sv,
            rt,
        }))
    }

    /// An update outside the loop's turn wakes it to publish changes. After a wait, recheck
    /// the target's identity, including the buffer in a window or the version of the text.
    /// Remap positions only if the original ranges can still be identified.
    #[track_caller]
    pub fn update<R>(&self, f: impl FnOnce(&mut Cx<'_>) -> R) -> Result<R, Reentrant> {
        let result = self.update_inner(Location::caller(), f)?;
        defer::drain(self);
        Ok(result)
    }

    /// Runs `f` with shared access, after flushing every buffer with pending change sets.
    #[track_caller]
    pub fn read<R>(&self, f: impl FnOnce(&ReadCx<'_>) -> R) -> Result<R, Reentrant> {
        let at = Location::caller();
        let cell = &*self.0;
        let pending = cell
            .editor
            .try_borrow()
            .map_err(|_| Reentrant { at })?
            .has_pending_flush();
        if pending {
            cell.editor
                .try_borrow_mut()
                .map_err(|_| Reentrant { at })?
                .flush_all();
        }
        let ed = cell.editor.try_borrow().map_err(|_| Reentrant { at })?;
        Ok(f(&ReadCx {
            ed: &ed,
            sv: &cell.sv,
        }))
    }

    /// Cancellation ends the task at its next poll. Child tasks inherit their parent's origin.
    pub fn spawn(&self, scope: TaskScope, name: &str, f: impl Future<Output = ()> + 'static) -> TaskHandle {
        let origin = self.0.rt.origin.get();
        task::spawn_tracked(self, scope, name, Box::pin(f), true, origin, None)
    }

    /// Cancellation leaves the future running so Lua can unwind through `<close>` handlers.
    /// Foreground edits share the invocation's undo node only until it ends. Keep the
    /// interrupt key connected to the task's cancellation tree.
    pub fn spawn_cooperative(
        &self,
        scope: TaskScope,
        name: &str,
        cancel: CancelToken,
        f: impl Future<Output = ()> + 'static,
    ) -> TaskHandle {
        let origin = self.0.rt.origin.get();
        task::spawn_tracked(self, scope, name, Box::pin(f), false, origin, Some(cancel))
    }

    /// Dropping the wait leaves the task running. An explicit quit still reaches its token.
    pub async fn run_to_end<T: 'static>(
        &self,
        name: &str,
        work: impl Future<Output = Result<T, CmdError>> + 'static,
    ) -> Result<T, CmdError> {
        let scope = self
            .runtime()
            .segment
            .get()
            .map_or(TaskScope::Detached, TaskScope::Foreground);
        let (done, result) = tokio::sync::oneshot::channel();
        self.spawn_cooperative(scope, name, CancelToken::detached(), async move {
            let _ = done.send(work.await);
        });
        result.await.unwrap_or(Err(CmdError::Cancelled))
    }

    /// Waits for a turn with no work left or gated input. Requires a running loop.
    pub async fn idle(&self) {
        let notified = self.0.rt.idle.notified();
        let mut notified = std::pin::pin!(notified);
        // Registered now, so a turn that ends before the first poll still counts.
        notified.as_mut().enable();
        notified.await;
    }

    /// Waits for Lua appliers too. A failed applier restores the old value.
    pub async fn set_option(&self, o: OptionId, at: OptScope, v: Value) -> Result<(), OptionError> {
        crate::option::store::set(self, o, at, v).await
    }

    /// Nested commands see the innermost invocation.
    pub fn invocation(&self) -> Option<Invocation> {
        let rt = &self.0.rt;
        let id = rt.segment.get()?;
        rt.running.borrow().get(id)?.current().cloned()
    }

    /// Workers follow the command's cancellation, or the task's when there is no command.
    pub fn work_cancel(&self) -> Option<CancelToken> {
        self.invocation()
            .map(|inv| inv.cancel)
            .or_else(|| self.0.rt.work_cancel())
    }

    /// Open the lane while another task needs to read keys.
    #[must_use = "dropping it holds the lane again"]
    pub fn open_lane(&self) -> Option<OpenLane> {
        let inv = self.invocation()?.id;
        self.0.rt.gate.prompt_opened(inv);
        Some(OpenLane {
            core: self.clone(),
            inv,
        })
    }

    pub fn sleep_until(&self, t: Instant) -> impl Future<Output = ()> + 'static {
        self.0.sv.clock.sleep_until(t)
    }

    pub fn services(&self) -> &Services {
        &self.0.sv
    }

    /// The first configured interrupt key, also available while an update holds the editor.
    pub fn interrupt_key(&self) -> ned_display::Key {
        self.0.rt.gate.interrupt_key()
    }

    /// Keep the interrupt key active even after the input gate opens.
    #[must_use = "the interrupt key stays active until the guard drops"]
    pub fn keep_interruptible(&self, cancel: &CancelToken) -> Option<impl Drop + use<>> {
        let offer = InterruptOffer::for_work(self.runtime(), Some(cancel));
        offer.reaches_work().then_some(offer)
    }

    /// Cancellation wins even when the work finishes at the same time.
    pub async fn interruptible<T>(
        &self,
        inv: &Invocation,
        work: impl Future<Output = T>,
    ) -> Result<T, CmdError> {
        let _offer = self.keep_interruptible(&inv.cancel);
        let result = crate::command::cancellable(&inv.cancel, work).await?;
        inv.cancel.check()?;
        Ok(result)
    }

    /// Pure script callbacks run under `read`, so only an exclusive borrow counts.
    pub fn in_update(&self) -> bool {
        self.0.editor.try_borrow().is_err()
    }

    pub(crate) fn runtime(&self) -> &RuntimeCx {
        &self.0.rt
    }

    pub fn stats(&self) -> &crate::runtime::CoreStats {
        &self.0.rt.stats
    }

    pub fn stalls(&self) -> &crate::runtime::StallOracle {
        &self.0.rt.oracle
    }

    pub fn live_tasks(&self) -> Vec<(std::sync::Arc<str>, TaskScope)> {
        self.0.rt.tasks.describe()
    }

    pub fn activity(&self) -> Activity {
        let rt = &self.0.rt;
        Activity {
            turns: rt.stats.turns(),
            polls: rt.tasks.polls(),
            inputs: rt.stats.inputs(),
            tasks: rt.tasks.len(),
            gate_idle: rt.gate.is_idle(),
            gate_open: rt.gate.open(),
            scripts_queued: !rt.scripts.is_empty(),
            streams_idle: rt.streams.is_idle(),
            streams_wait_elsewhere: rt.streams.wait_elsewhere(),
            work_left: rt.stats.work_left(),
            events_queued: self
                .read(|r| crate::event::bus::awaited(r.editor()))
                .unwrap_or(false),
            quiet: rt.stats.skipped_redisplay(),
        }
    }

    /// Runtime callers must hold no borrow. Violations are logged.
    #[track_caller]
    pub(crate) fn update_unborrowed(&self, f: impl FnOnce(&mut Cx<'_>)) {
        if let Err(err) = self.update(f) {
            tracing::error!(target: "ned_core", "{err}");
        }
    }

    /// `update` without draining the deferred calls afterwards (the depth limit's reports).
    #[track_caller]
    pub(crate) fn update_undrained(&self, f: impl FnOnce(&mut Cx<'_>)) {
        if let Err(err) = self.update_inner(Location::caller(), f) {
            tracing::error!(target: "ned_core", "{err}");
        }
    }

    fn update_inner<R>(
        &self,
        at: &'static Location<'static>,
        f: impl FnOnce(&mut Cx<'_>) -> R,
    ) -> Result<R, Reentrant> {
        let cell = &*self.0;
        let mut ed = cell.editor.try_borrow_mut().map_err(|_| Reentrant { at })?;
        let _discard = DiscardOnUnwind(&cell.rt);
        let before = commit::checkpoints(&mut ed);
        let mut cx = Cx {
            ed: &mut ed,
            sv: &cell.sv,
            rt: &cell.rt,
            core: self,
        };
        let result = match panic::catch_unwind(AssertUnwindSafe(|| f(&mut cx))) {
            Ok(result) => result,
            Err(payload) => contain_at_door(cx.ed, &before, at, payload),
        };
        commit::commit_owned(&mut cx, TxOwner::Call);
        cell.rt.changed();
        Ok(result)
    }
}

/// A Lua `pcall` can catch the panic and continue editing. Restore existing transactions
/// to their checkpoints and roll back new ones before the next `update`.
fn contain_at_door(
    ed: &mut Editor,
    before: &[(BufferId, Checkpoint)],
    at: &Location<'_>,
    payload: Box<dyn Any + Send>,
) -> ! {
    commit::rollback_to(ed, before);
    ed.taint();
    let mut report = trace::report(&*payload);
    // Carry the same report to the outer boundary even when the panic hook is absent.
    report
        .backtrace
        .get_or_insert_with(|| std::sync::Arc::new(std::backtrace::Backtrace::disabled()));
    ed.report_contained(&format!("update at {at}"), report.clone());
    panic::resume_unwind(Box::new(report))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
