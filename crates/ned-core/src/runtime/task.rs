// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each poll of a foreground invocation is a segment. Its transactions commit when the poll
//! returns, even if the future is pending. Segments can share one undo node until backgrounding.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use futures_util::future::LocalBoxFuture;
use ned_base::budget::{self, SpanId};
use ned_base::trace::{self, PanicReport};
use ned_base::{CancelToken, CommandId, InvocationId, PromptId, TaskId, ViewId};
use ned_text::MergeKey;
use slotmap::SlotMap;

use super::spawn;
use super::supervisor::Stopwatch;
use crate::command::def::CmdError;
use crate::command::history::Repeatable;
use crate::command::invocation::Invocation;
use crate::cx::AsyncCx;
use crate::edit::commit;
use crate::edit::open_tx::{Origin, TxOwner};
use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TaskScope {
    Foreground(InvocationId),
    QuitScoped,
    Detached,
}

#[derive(Clone, Debug)]
pub struct TaskHandle {
    id: TaskId,
    cancel: CancelToken,
}

impl TaskHandle {
    pub fn new(id: TaskId, cancel: CancelToken) -> Self {
        Self { id, cancel }
    }

    pub fn id(&self) -> TaskId {
        self.id
    }

    /// Cancels the token and wakes its waiters. A preemptible task ends at its next poll.
    /// A cooperative task handles cancellation itself.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn token(&self) -> &CancelToken {
        &self.cancel
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RunningInv {
    /// The command of the outermost invocation.
    pub(crate) command: CommandId,
    /// Undo restores this view's selections.
    pub(crate) view: ViewId,
    /// Its quit token, detached on backgrounding. Live interrupt offers keep it hearing quits.
    pub(crate) cancel: CancelToken,
    /// The background generation. Backgrounding starts a new undo node.
    pub(crate) generation: u32,
    pub(crate) region: Option<crate::select::ops::RegionAtResume>,
    /// Input outside the command's own prompts supersedes its pending repeat keys.
    pub(crate) overtaken: bool,
    outer: Invocation,
    /// Concurrent calls share an undo group, but each poll follows its own callers.
    nested: Vec<Call>,
    active: Option<usize>,
    next: usize,
    pub(crate) busy: Option<Arc<str>>,
    pub(crate) by_name: Option<(CommandId, Option<PromptId>, Option<Box<Repeatable>>)>,
    /// Where a macro definition ended before this invocation started reading a command name.
    pub(crate) recording_end: Option<usize>,
    pub(crate) repeated: Option<(Box<Repeatable>, Option<PromptId>)>,
    /// The first invocation of the undo group this command joined through `CommandHistory::amalgamate`.
    pub(crate) run: Option<InvocationId>,
}

#[derive(Clone, Debug)]
struct Call {
    key: usize,
    parent: Option<usize>,
    inv: Invocation,
}

impl RunningInv {
    pub(crate) fn merge_key(&self, inv: InvocationId) -> MergeKey {
        match self.run {
            Some(first) if self.generation == 0 => MergeKey::Invocation(first, 0),
            _ => MergeKey::Invocation(inv, self.generation),
        }
    }

    fn chain(&self, mut key: Option<usize>) -> impl Iterator<Item = &Invocation> {
        std::iter::from_fn(move || {
            let current = key?;
            let entry = self.nested.iter().rev().find(|e| e.key == current)?;
            key = entry.parent;
            Some(&entry.inv)
        })
        .chain(std::iter::once(&self.outer))
    }

    /// The current command followed by its callers, ending at the outer command.
    pub(crate) fn stack(&self) -> impl Iterator<Item = &Invocation> {
        self.chain(self.active)
    }

    pub(crate) fn current(&self) -> Option<&Invocation> {
        self.stack().next()
    }

    /// A launcher observes its asker between polls.
    pub(crate) fn waiting(&self) -> impl Iterator<Item = &Invocation> {
        self.chain(self.nested.last().map(|e| e.key))
    }
}

#[derive(Debug, Default)]
pub(crate) struct Running {
    map: HashMap<InvocationId, RunningInv>,
}

impl Running {
    /// Typing an answer belongs to the prompting command. Pointer and focus changes always intervene.
    pub(crate) fn note_input(&mut self, prompts: Option<&super::InputGate>) {
        for (&id, run) in &mut self.map {
            run.overtaken |= !matches!(
                prompts.and_then(|gate| gate.state(id)),
                Some(super::GateState::Prompting(_))
            );
        }
    }

    pub(crate) fn get(&self, inv: InvocationId) -> Option<&RunningInv> {
        self.map.get(&inv)
    }

    pub(crate) fn get_mut(&mut self, inv: InvocationId) -> Option<&mut RunningInv> {
        self.map.get_mut(&inv)
    }

    pub(crate) fn invocations(&self) -> impl Iterator<Item = &Invocation> {
        self.map
            .values()
            .flat_map(|run| std::iter::once(&run.outer).chain(run.nested.iter().map(|call| &call.inv)))
    }

    /// A nested call lives until its plan drops, even if its future never finishes.
    pub(crate) fn begin(
        &mut self,
        core: &AsyncCx,
        inv: &Invocation,
        run: Option<InvocationId>,
        recording_end: Option<usize>,
    ) -> Option<Nested> {
        if let Some(outer) = self.map.get_mut(&inv.id) {
            let key = outer.next;
            outer.next += 1;
            outer.nested.push(Call {
                key,
                parent: outer.active,
                inv: inv.clone(),
            });
            return Some(Nested {
                core: core.clone(),
                id: inv.id,
                key,
            });
        }
        self.map.insert(
            inv.id,
            RunningInv {
                command: inv.command,
                view: inv.view,
                cancel: inv.cancel.clone(),
                generation: 0,
                region: None,
                overtaken: false,
                outer: inv.clone(),
                nested: Vec::new(),
                active: None,
                next: 0,
                busy: None,
                by_name: None,
                recording_end,
                repeated: None,
                run,
            },
        );
        None
    }

    pub(crate) fn remove(&mut self, inv: InvocationId) -> Option<RunningInv> {
        self.map.remove(&inv)
    }
}

pub(crate) struct Nested {
    core: AsyncCx,
    id: InvocationId,
    key: usize,
}

impl Drop for Nested {
    fn drop(&mut self) {
        if let Some(run) = self.core.runtime().running.borrow_mut().get_mut(self.id) {
            run.nested.retain(|entry| entry.key != self.key);
        }
    }
}

impl Nested {
    pub(crate) fn enter(&self) -> Active<'_> {
        Active::enter(&self.core, self.id, Some(self.key))
    }

    pub(crate) async fn during<T>(&self, fut: impl Future<Output = T>) -> T {
        let mut fut = std::pin::pin!(fut);
        std::future::poll_fn(|cx| {
            let _active = self.enter();
            fut.as_mut().poll(cx)
        })
        .await
    }
}

/// Restore the caller even when a poll unwinds.
pub(crate) struct Active<'a> {
    core: &'a AsyncCx,
    id: InvocationId,
    previous: Option<usize>,
}

impl<'a> Active<'a> {
    fn enter(core: &'a AsyncCx, id: InvocationId, key: Option<usize>) -> Self {
        let previous = core
            .runtime()
            .running
            .borrow_mut()
            .get_mut(id)
            .and_then(|run| std::mem::replace(&mut run.active, key));
        Self { core, id, previous }
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        if let Some(run) = self.core.runtime().running.borrow_mut().get_mut(self.id) {
            run.active = self.previous;
        }
    }
}

#[derive(Debug)]
struct TaskInfo {
    name: Arc<str>,
    scope: TaskScope,
    cancel: CancelToken,
}

#[derive(Debug, Default)]
pub(crate) struct Tasks {
    live: RefCell<SlotMap<TaskId, TaskInfo>>,
    polls: Cell<u64>,
}

impl Tasks {
    fn insert(&self, name: &str, scope: TaskScope, cancel: CancelToken) -> TaskId {
        self.live.borrow_mut().insert(TaskInfo {
            name: Arc::from(name),
            scope,
            cancel,
        })
    }

    pub(crate) fn cancel(&self, id: TaskId) -> Option<CancelToken> {
        Some(self.live.try_borrow().ok()?.get(id)?.cancel.clone())
    }

    fn remove(&self, id: TaskId) {
        self.live.borrow_mut().remove(id);
    }

    pub(crate) fn len(&self) -> usize {
        self.live.borrow().len()
    }

    pub(crate) fn describe(&self) -> Vec<(Arc<str>, TaskScope)> {
        self.live
            .borrow()
            .values()
            .map(|t| (Arc::clone(&t.name), t.scope))
            .collect()
    }

    pub(crate) fn polls(&self) -> u64 {
        self.polls.get()
    }

    fn note_poll(&self) {
        self.polls.set(self.polls.get() + 1);
    }
}

/// The caller must contain panics from both the poll and the commit.
pub(crate) fn poll_segment<T>(
    core: &AsyncCx,
    segment: Option<InvocationId>,
    task: Option<TaskId>,
    origin: Option<Origin>,
    fut: Pin<&mut (dyn Future<Output = T> + '_)>,
    cx: &mut Context<'_>,
) -> Result<Poll<T>, PanicReport> {
    let rt = &core.0.rt;
    let _busy = core.0.sv.interrupt.busy();
    let started = Instant::now();
    let previous = (
        rt.segment.replace(segment),
        rt.task.replace(task),
        rt.origin.replace(origin),
    );
    let polled = trace::catch(|| {
        if let Some(inv) = segment
            && task.is_some()
            && rt.running.borrow().get(inv).is_some_and(|run| run.overtaken)
        {
            core.update_unborrowed(|cx| crate::view::jumps::resumed(cx.editor(), inv));
        }
        fut.poll(cx)
    });
    rt.segment.set(previous.0);
    rt.task.set(previous.1);
    rt.origin.set(previous.2);
    rt.tasks.note_poll();
    let Some(inv) = segment else {
        return polled;
    };
    budget::record(SpanId::Command, started.elapsed());
    let poll = polled?;
    trace::catch(|| {
        core.update_unborrowed(|cx| {
            commit::commit_owned(cx, TxOwner::Segment(inv));
            if poll.is_pending() {
                crate::view::jumps::suspended(cx.editor(), inv);
            }
        });
    })?;
    Ok(poll)
}

/// Scope the merge key to each poll so intervening tasks cannot join this undo node.
pub(crate) async fn merging<T>(core: &AsyncCx, key: MergeKey, mut fut: LocalBoxFuture<'_, T>) -> T {
    std::future::poll_fn(|cx| {
        let merge = &core.0.rt.merge;
        let _restore = Restore(merge, merge.replace(Some(key)));
        fut.as_mut().poll(cx)
    })
    .await
}

struct Restore<'a>(&'a Cell<Option<MergeKey>>, Option<MergeKey>);

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

pub(crate) fn contain_panic(core: &AsyncCx, segment: Option<InvocationId>, what: &str, panic: PanicReport) {
    core.update_unborrowed(|cx| {
        commit::rollback_owned(cx, |owner| match (owner, segment) {
            (TxOwner::Call, _) => true,
            (TxOwner::Segment(inv), Some(seg)) => inv == seg,
            _ => false,
        });
        cx.editor().taint();
        let err = CmdError::Internal(panic);
        cx.editor().report_error(what, &err);
    });
}

/// Preemption drops the future on its next poll. Commands that need to finish bookkeeping
/// must handle cancellation themselves.
pub(crate) fn spawn_tracked(
    core: &AsyncCx,
    scope: TaskScope,
    name: &str,
    fut: LocalBoxFuture<'static, ()>,
    preempt: bool,
    origin: Option<Origin>,
    cancel: Option<CancelToken>,
) -> TaskHandle {
    let rt = &core.0.rt;
    let token = cancel.unwrap_or_else(|| match scope {
        TaskScope::Foreground(inv) => rt.running.borrow().get(inv).map_or_else(
            || CancelToken::quit_scoped(&core.0.sv.interrupt.quit),
            |running| running.cancel.child(),
        ),
        TaskScope::QuitScoped => CancelToken::quit_scoped(&core.0.sv.interrupt.quit),
        TaskScope::Detached => CancelToken::detached(),
    });
    let id = rt.tasks.insert(name, scope, token.clone());
    let cancelled: Option<LocalBoxFuture<'static, ()>> = preempt.then(|| {
        let token = token.clone();
        Box::pin(async move { token.cancelled().await }) as LocalBoxFuture<'static, ()>
    });
    let segment = match scope {
        TaskScope::Foreground(inv) => Some(inv),
        TaskScope::QuitScoped | TaskScope::Detached => None,
    };
    let entry = segment.and_then(|id| rt.running.borrow().get(id)?.active);
    spawn::local(Tracked {
        core: core.clone(),
        id,
        name: Arc::from(name),
        segment,
        entry,
        origin,
        fut: Some(fut),
        cancelled,
    });
    TaskHandle::new(id, token)
}

pub(crate) struct Tracked {
    core: AsyncCx,
    id: TaskId,
    name: Arc<str>,
    segment: Option<InvocationId>,
    entry: Option<usize>,
    origin: Option<Origin>,
    fut: Option<LocalBoxFuture<'static, ()>>,
    cancelled: Option<LocalBoxFuture<'static, ()>>,
}

impl Future for Tracked {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        if let Some(cancelled) = this.cancelled.as_mut()
            && cancelled.as_mut().poll(cx).is_ready()
        {
            // Dropping the future outside a borrow runs its destructors (and any guard rollbacks) now.
            this.fut = None;
            this.finish();
            return Poll::Ready(());
        }
        let Some(fut) = this.fut.as_mut() else {
            return Poll::Ready(());
        };
        let watch = Stopwatch::start();
        let _active = this
            .segment
            .zip(this.entry)
            .map(|(id, key)| Active::enter(&this.core, id, Some(key)));
        let polled = poll_segment(
            &this.core,
            this.segment,
            Some(this.id),
            this.origin,
            fut.as_mut(),
            cx,
        );
        this.core.0.rt.oracle.record_poll(&this.name, watch.busy());
        match polled {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(())) => {
                this.fut = None;
                this.finish();
                Poll::Ready(())
            }
            Err(panic) => {
                this.fut = None;
                let what = format!("task {}", this.name);
                contain_panic(&this.core, this.segment, &what, panic);
                this.finish();
                Poll::Ready(())
            }
        }
    }
}

impl Tracked {
    fn finish(&self) {
        self.core.0.rt.tasks.remove(self.id);
        self.core.0.rt.changed();
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        // LocalSet shutdown can drop a task before it reaches `finish`.
        self.core.0.rt.tasks.remove(self.id);
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    use ned_base::CancelToken;

    use super::TaskScope;
    use crate::server::tests::TestCore;

    #[test]
    fn a_cancelled_handle_reaches_a_cooperative_task_that_then_finishes_its_cleanup() {
        let t = TestCore::new();
        let cleaned = Rc::new(Cell::new(false));
        let (release, hold) = tokio::sync::oneshot::channel::<()>();
        let live = |t: &TestCore| {
            t.core
                .live_tasks()
                .iter()
                .any(|(name, _)| &**name == "cooperative")
        };
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let cancel = CancelToken::detached();
            let (heard, done) = (cancel.clone(), Rc::clone(&cleaned));
            let handle = t
                .core
                .spawn_cooperative(TaskScope::Detached, "cooperative", cancel, async move {
                    heard.cancelled().await;
                    let _ = hold.await;
                    done.set(true);
                });
            tokio::task::yield_now().await;
            handle.cancel();
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            assert!(live(&t), "the task runs its cleanup instead of being dropped");
            assert!(!cleaned.get());
            release.send(()).expect("the cleanup waits");
            tokio::time::timeout(Duration::from_secs(5), async {
                while live(&t) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the task ends");
        });
        assert!(cleaned.get());
    }
}
