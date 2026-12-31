// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Services use [`CoreSender::call`] for pure Rust mutations and [`CoreSender::spawn_call`]
//! for work that needs Lua, a prompt or a wait.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::future::{self, Either, LocalBoxFuture};
use ned_base::{CancelToken, ErrorKind, Kinded, TermId};
use parking_lot::Mutex;
use tokio::sync::{Notify, mpsc, oneshot};

use super::task::{self, TaskScope};
use crate::cx::{AsyncCx, Cx};
use crate::edit::open_tx::Origin;
use crate::registry::{RegisterError, Registrar};

/// Use a resumable `BatchApply` for work that exceeds the core's `APPLY_BUDGET`.
pub struct Apply {
    pub origin: &'static str,
    pub f: Box<dyn FnOnce(&mut Cx<'_>) + Send>,
}

impl fmt::Debug for Apply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Apply")
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WakeKey {
    Redisplay,
    /// Stream `n` has a pending batch or a returned credit.
    Stream(u64),
    Terminal(TermId),
    Feature(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum CallError {
    #[error("the core is gone")]
    CoreGone,
    /// A call ended without replying while the core was still running.
    #[error("the editor call failed")]
    NoReply,
}

impl Kinded for CallError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Internal
    }
}

pub type SpawnFn = Box<dyn FnOnce(&AsyncCx) + Send>;

pub enum ServiceMsg {
    Apply(Apply),
    /// Wakes the core for a key. Further wakes for that key coalesce until the core receives it.
    Wake(WakeKey),
    Spawn(SpawnFn),
    /// Is answered once the turn that received it has published the editor's views.
    Published(oneshot::Sender<()>),
}

impl fmt::Debug for ServiceMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServiceMsg::Apply(apply) => write!(f, "Apply({})", apply.origin),
            ServiceMsg::Wake(key) => write!(f, "Wake({key:?})"),
            ServiceMsg::Spawn(_) => f.write_str("Spawn"),
            ServiceMsg::Published(_) => f.write_str("Published"),
        }
    }
}

pub fn service_lane() -> (CoreSender, ServiceLane) {
    let (tx, rx) = mpsc::unbounded_channel();
    let pending = Arc::new(Mutex::new(HashSet::new()));
    (
        CoreSender {
            tx,
            pending: Arc::clone(&pending),
            frames: Arc::default(),
        },
        ServiceLane { rx, pending },
    )
}

#[derive(Clone)]
pub struct CoreSender {
    tx: mpsc::UnboundedSender<ServiceMsg>,
    pending: Arc<Mutex<HashSet<WakeKey>>>,
    frames: Arc<FrameRequests>,
}

#[derive(Default)]
struct FrameRequests {
    sent: AtomicU64,
    served: AtomicU64,
    notify: Notify,
}

/// Count the request as served even if the core drops it without running it.
struct Served(Arc<FrameRequests>);

impl Drop for Served {
    fn drop(&mut self) {
        self.0.served.fetch_add(1, Ordering::SeqCst);
        self.0.notify.notify_waiters();
    }
}

impl fmt::Debug for CoreSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreSender")
            .field("closed", &self.tx.is_closed())
            .finish_non_exhaustive()
    }
}

async fn receive<R>(
    answer: oneshot::Receiver<R>,
    core: mpsc::WeakUnboundedSender<ServiceMsg>,
) -> Result<R, CallError> {
    answer.await.map_err(|_| {
        if core.upgrade().is_some_and(|tx| !tx.is_closed()) {
            CallError::NoReply
        } else {
            CallError::CoreGone
        }
    })
}

impl CoreSender {
    pub fn apply(&self, origin: &'static str, f: impl FnOnce(&mut Cx<'_>) + Send + 'static) {
        let _ = self.tx.send(ServiceMsg::Apply(Apply {
            origin,
            f: Box::new(f),
        }));
    }

    pub fn wake(&self, key: WakeKey) {
        if self.pending.lock().insert(key) && self.tx.send(ServiceMsg::Wake(key)).is_err() {
            self.pending.lock().remove(&key);
        }
    }

    /// [`Self::call`] replies before the turn publishes its changes. Wait here before reading
    /// the API view. This also resolves if the core exits.
    pub fn published(&self) -> impl Future<Output = ()> + Send + 'static {
        let (published, answer) = oneshot::channel();
        let _ = self.tx.send(ServiceMsg::Published(published));
        async move {
            let _ = answer.await;
        }
    }

    pub fn call<R: Send + 'static>(
        &self,
        origin: &'static str,
        f: impl FnOnce(&mut Cx<'_>) -> R + Send + 'static,
    ) -> impl Future<Output = Result<R, CallError>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        self.apply(origin, move |cx| {
            // Dropping the reply does not cancel the mutation.
            let _ = reply.send(f(cx));
        });
        receive(answer, self.tx.downgrade())
    }

    /// Session restore waits for queued frame requests so clients keep the frames they receive.
    pub fn frame_request<R: Send + 'static>(
        &self,
        origin: &'static str,
        f: impl FnOnce(&mut Cx<'_>) -> R + Send + 'static,
    ) -> impl Future<Output = Result<R, CallError>> + Send + 'static {
        self.frames.sent.fetch_add(1, Ordering::SeqCst);
        let served = Served(Arc::clone(&self.frames));
        self.call(origin, move |cx| {
            let _served = served;
            f(cx)
        })
    }

    /// Wait only for requests sent before this call.
    pub fn frame_requests_served(&self) -> impl Future<Output = ()> + 'static {
        let frames = Arc::clone(&self.frames);
        let sent = frames.sent.load(Ordering::SeqCst);
        async move {
            loop {
                let notified = frames.notify.notified();
                let mut notified = pin!(notified);
                // Registered before the check, so a request served in between still wakes this wait.
                notified.as_mut().enable();
                if frames.served.load(Ordering::SeqCst) >= sent {
                    return;
                }
                notified.await;
            }
        }
    }

    /// Dropping the returned future cancels the task at its next poll, even its first.
    pub fn spawn_call<R: Send + 'static>(
        &self,
        origin: Origin,
        f: impl FnOnce(AsyncCx) -> LocalBoxFuture<'static, R> + Send + 'static,
    ) -> impl Future<Output = Result<R, CallError>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let cancel = CancelToken::detached();
        let task_cancel = cancel.clone();
        let spawn: SpawnFn = Box::new(move |core: &AsyncCx| {
            if task_cancel.is_cancelled() {
                return;
            }
            let task_core = core.clone();
            let call = async move {
                // Defer `f` so cancellation wins and the task catches panics in `f`.
                let work = pin!(async move { f(task_core).await });
                let cancelled = pin!(task_cancel.cancelled());
                if let Either::Right((result, _)) = future::select(cancelled, work).await {
                    let _ = reply.send(result);
                }
            };
            let name = origin_name(origin);
            task::spawn_tracked(
                core,
                TaskScope::Detached,
                name,
                Box::pin(call),
                true,
                Some(origin),
                None,
            );
        });
        // A closed lane drops `spawn` and with it `reply`, so the answer below is `CoreGone`.
        let _ = self.tx.send(ServiceMsg::Spawn(spawn));
        // Made before the future, so dropping the future cancels even if it was never polled.
        let cancel_on_drop = CancelOnDrop(cancel);
        let result = receive(answer, self.tx.downgrade());
        async move {
            let _cancel_on_drop = cancel_on_drop;
            result.await
        }
    }
}

fn origin_name(origin: Origin) -> &'static str {
    match origin {
        Origin::User => "call:user",
        Origin::Lua(_) => "call:lua",
        Origin::Api(_) => "call:api",
        Origin::Agent(_) => "call:agent",
        Origin::Disk => "call:disk",
        Origin::Git => "call:git",
        Origin::Terminal => "call:terminal",
        Origin::Provider => "call:provider",
    }
}

struct CancelOnDrop(CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub struct ServiceLane {
    rx: mpsc::UnboundedReceiver<ServiceMsg>,
    pending: Arc<Mutex<HashSet<WakeKey>>>,
}

impl fmt::Debug for ServiceLane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceLane")
            .field("queued", &self.rx.len())
            .finish_non_exhaustive()
    }
}

impl ServiceLane {
    pub async fn recv(&mut self) -> Option<ServiceMsg> {
        let msg = self.rx.recv().await;
        self.received(msg)
    }

    pub fn try_recv(&mut self) -> Option<ServiceMsg> {
        let msg = self.rx.try_recv().ok();
        self.received(msg)
    }

    pub fn is_empty(&self) -> bool {
        self.rx.is_empty()
    }

    fn received(&self, msg: Option<ServiceMsg>) -> Option<ServiceMsg> {
        if let Some(ServiceMsg::Wake(key)) = &msg {
            self.pending.lock().remove(key);
        }
        msg
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_for_frame_requests_covers_those_sent_before_it_only() {
        let (sender, mut lane) = service_lane();
        let drained = sender.frame_requests_served();
        assert!(
            futures_util::FutureExt::now_or_never(drained).is_some(),
            "none sent: no wait"
        );
        drop(sender.frame_request("first", |_| ()));
        let mut queued = Box::pin(sender.frame_requests_served());
        drop(sender.frame_request("later", |_| ()));
        let waker = futures_util::task::noop_waker();
        let mut poll = std::task::Context::from_waker(&waker);
        assert!(
            queued.as_mut().poll(&mut poll).is_pending(),
            "the first is queued"
        );
        let Some(ServiceMsg::Apply(first)) = lane.try_recv() else {
            panic!("the first request");
        };
        drop(first);
        assert!(
            queued.as_mut().poll(&mut poll).is_ready(),
            "the later one is not waited for"
        );
        assert!(lane.try_recv().is_some(), "and is still queued");
    }

    #[test]
    fn wakes_coalesce_until_received() {
        let (sender, mut lane) = service_lane();
        sender.wake(WakeKey::Redisplay);
        sender.wake(WakeKey::Redisplay);
        sender.wake(WakeKey::Stream(1));
        assert!(matches!(
            lane.try_recv(),
            Some(ServiceMsg::Wake(WakeKey::Redisplay))
        ));
        assert!(matches!(
            lane.try_recv(),
            Some(ServiceMsg::Wake(WakeKey::Stream(1)))
        ));
        assert!(lane.try_recv().is_none());
        sender.wake(WakeKey::Redisplay);
        assert!(matches!(
            lane.try_recv(),
            Some(ServiceMsg::Wake(WakeKey::Redisplay))
        ));
        assert!(lane.is_empty());
    }

    #[test]
    fn calls_answer_core_gone_when_the_lane_is_closed() {
        use futures_util::FutureExt;

        let (sender, lane) = service_lane();
        drop(lane);
        assert_eq!(
            sender.call("test", |_| 1).now_or_never(),
            Some(Err(CallError::CoreGone))
        );
        let spawned = sender.spawn_call(Origin::User, |_| Box::pin(async { 2 }));
        assert_eq!(spawned.now_or_never(), Some(Err(CallError::CoreGone)));
    }
}
