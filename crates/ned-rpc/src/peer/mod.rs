// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

mod outbox;
mod reader;
mod writer;

use std::any::Any;
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::future::{self, BoxFuture};
use futures_util::stream::Stream;
use ned_base::CancelToken;
use ned_base::trace::{self, PanicReport};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::runtime::Handle;
use tokio::sync::{Notify, oneshot, watch};
use tokio_util::bytes::Bytes;

use self::outbox::{Outbox, Rejected};
use crate::error::{CloseReason, PeerError, RpcError};
use crate::framing::{Frame, FrameError, FrameWrite};
use crate::limits::{Limits, Offload};
use crate::message::{self, Dialect, Id, Notification, RawJson, Request};

pub type Reply = Result<RawJson, RpcError>;

pub trait Incoming: Send + Sync + 'static {
    /// The reader calls this in arrival order, but polls each future in a separate task.
    /// Reserve any FIFO position here before returning the future. Offload large values to the CPU pool.
    /// Remote cancellation or connection close fires `cancel` and can drop the future.
    /// A ready reply wins over remote cancellation. Otherwise [`Dialect::answers_cancelled`] applies.
    fn request(&self, peer: &Peer, request: Request, cancel: CancelToken) -> BoxFuture<'static, Reply>;

    /// The reader awaits each notification in order. Waiting for a reply or queue space on this
    /// peer can deadlock both sides. Spawn a task or use [`Peer::try_notify`].
    fn notification(&self, peer: &Peer, notification: Notification) -> BoxFuture<'static, ()>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Unhandled;

impl Incoming for Unhandled {
    fn request(&self, _peer: &Peer, request: Request, _cancel: CancelToken) -> BoxFuture<'static, Reply> {
        Box::pin(future::ready(Err(RpcError::method_not_found(&request.method))))
    }

    fn notification(&self, _peer: &Peer, _notification: Notification) -> BoxFuture<'static, ()> {
        Box::pin(future::ready(()))
    }
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct PeerConfig {
    pub name: Arc<str>,
    pub dialect: Dialect,
    pub limits: Limits,
    pub offload: Offload,
    /// Allow replies after a half-close. Keep the grace short because a dead client looks the same
    /// and its requests run until the grace expires.
    pub eof_grace: Duration,
}

impl PeerConfig {
    pub fn new(name: impl Into<Arc<str>>, dialect: Dialect, limits: Limits) -> Self {
        Self {
            name: name.into(),
            dialect,
            limits,
            offload: Offload::inline(),
            eof_grace: Duration::ZERO,
        }
    }

    #[must_use]
    pub fn with_offload(mut self, offload: Offload) -> Self {
        self.offload = offload;
        self
    }

    #[must_use]
    pub fn with_eof_grace(mut self, grace: Duration) -> Self {
        self.eof_grace = grace;
        self
    }
}

enum Answer {
    Parsed(Reply),
    Frame(Bytes),
}

/// Callers can end the server deadline before local decoding.
pub struct Response {
    answer: Answer,
    offload: Offload,
}

impl Response {
    pub async fn raw(self, tok: &CancelToken) -> Result<RawJson, PeerError> {
        match self.answer {
            Answer::Parsed(reply) => reply.map_err(PeerError::Remote),
            Answer::Frame(frame) => {
                let len = frame.len();
                self.offload
                    .run(len, tok, move || message::raw_reply(frame))
                    .await?
            }
        }
    }

    pub async fn decode<R: DeserializeOwned + Send + 'static>(
        self,
        tok: &CancelToken,
    ) -> Result<R, PeerError> {
        match self.answer {
            Answer::Parsed(reply) => self.offload.decode(reply.map_err(PeerError::Remote)?, tok).await,
            Answer::Frame(frame) => self.offload.decode_reply(frame, tok).await,
        }
    }
}

/// Dropping every handle leaves the tasks serving the remote. Use [`Peer::close`] to stop them.
#[derive(Clone)]
pub struct Peer(Arc<Shared>);

struct Shared {
    name: Arc<str>,
    dialect: Dialect,
    limits: Limits,
    offload: Offload,
    eof_grace: Duration,
    runtime: Handle,
    next_id: AtomicI64,
    waiting: Mutex<FxHashMap<i64, oneshot::Sender<Answer>>>,
    /// Wakes requests still waiting for queue space when no more replies can arrive.
    input_ended: Notify,
    /// Incoming requests count as running until their replies are queued.
    running: Mutex<FxHashMap<Id, CancelToken>>,
    answered: Notify,
    outbox: Outbox,
    overflow: Mutex<Overflow>,
    refused: AtomicUsize,
    stop: CancelToken,
    /// All waiting callers must see the same first reason for closing.
    reason: OnceLock<CloseReason>,
    /// The writer can fail while draining replies after the reader has already recorded EOF.
    write_error: OnceLock<CloseReason>,
    tasks: AtomicUsize,
    closed: watch::Sender<bool>,
}

impl Peer {
    /// The runtime needs a timer.
    pub fn start<R, W>(
        runtime: &Handle,
        config: PeerConfig,
        reader: R,
        writer: W,
        handler: impl Incoming,
    ) -> Peer
    where
        R: Stream<Item = Result<Bytes, FrameError>> + Send + 'static,
        W: FrameWrite + 'static,
    {
        let (outbox, queue) = Outbox::new(&config.limits);
        let peer = Peer(Arc::new(Shared {
            name: config.name,
            dialect: config.dialect,
            limits: config.limits,
            offload: config.offload,
            eof_grace: config.eof_grace,
            runtime: runtime.clone(),
            next_id: AtomicI64::new(1),
            waiting: Mutex::default(),
            input_ended: Notify::new(),
            running: Mutex::default(),
            answered: Notify::new(),
            outbox,
            overflow: Mutex::default(),
            refused: AtomicUsize::new(0),
            stop: CancelToken::detached(),
            reason: OnceLock::new(),
            write_error: OnceLock::new(),
            tasks: AtomicUsize::new(2),
            closed: watch::Sender::new(false),
        }));
        runtime.spawn(writer::run(Arc::clone(&peer.0), writer, queue));
        runtime.spawn(reader::run(peer.clone(), reader, Arc::new(handler)));
        peer
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }

    pub fn offload(&self) -> &Offload {
        &self.0.offload
    }

    /// Parameters are encoded before the first poll. Values that encode as `null` are omitted.
    /// If the caller cancels `tok` or drops the future before the answer, the peer forgets the request
    /// and drops any late answer. It posts the dialect's cancel notification if the request was queued.
    pub fn request<'a, 't, P, R>(
        &'a self,
        method: &str,
        params: &P,
        tok: &'t CancelToken,
    ) -> impl Future<Output = Result<R, PeerError>> + Send + use<'a, 't, P, R>
    where
        P: Serialize + ?Sized,
        R: DeserializeOwned + Send + 'static,
    {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = message::call(Some(id), method, params);
        async move {
            self.enqueue(id, frame?, tok)
                .await?
                .receive(tok)
                .await?
                .decode(tok)
                .await
        }
    }

    /// Queue an encoded request. The caller can resume writing ordered messages
    /// as soon as this returns, without waiting for the response.
    pub async fn enqueue_request(
        &self,
        method: &str,
        params: Option<RawJson>,
        tok: &CancelToken,
    ) -> Result<Pending, PeerError> {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        self.enqueue(id, message::call_raw(Some(id), method, params)?, tok)
            .await
    }

    /// Cancellation follows [`Peer::request`]. Even a raw result can fail to decode a malformed frame.
    pub fn request_raw<'a, 't>(
        &'a self,
        method: &str,
        params: Option<RawJson>,
        tok: &'t CancelToken,
    ) -> impl Future<Output = Result<RawJson, PeerError>> + Send + use<'a, 't> {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = message::call_raw(Some(id), method, params);
        async move {
            self.enqueue(id, frame?, tok)
                .await?
                .receive(tok)
                .await?
                .raw(tok)
                .await
        }
    }

    /// Waits for room in the outgoing queue.
    pub fn notify<'a, P>(
        &'a self,
        method: &str,
        params: &P,
    ) -> impl Future<Output = Result<(), PeerError>> + Send + use<'a, P>
    where
        P: Serialize + ?Sized,
    {
        let frame = message::call(None, method, params);
        async move { self.0.send(frame?).await }
    }

    pub fn notify_raw<'a>(
        &'a self,
        method: &str,
        params: Option<RawJson>,
    ) -> impl Future<Output = Result<(), PeerError>> + Send + use<'a> {
        let frame = message::call_raw(None, method, params);
        async move { self.0.send(frame?).await }
    }

    pub fn try_notify<P>(&self, method: &str, params: &P) -> Result<(), PeerError>
    where
        P: Serialize + ?Sized,
    {
        let frame = message::call(None, method, params)?;
        match self.0.outbox.try_send(frame) {
            Ok(()) => Ok(()),
            Err(Rejected::Full(_)) => Err(PeerError::QueueFull),
            Err(Rejected::Closed) => Err(PeerError::Closed(self.0.reason())),
        }
    }

    /// Cancels handlers but allows up to 5 s to drain queued messages such as LSP `exit`.
    pub fn close(&self) {
        self.0.close_with(CloseReason::Local);
    }

    /// The remote may still read during [`PeerConfig::eof_grace`], so the peer stays open.
    pub fn is_closed(&self) -> bool {
        self.0.stop.is_cancelled()
    }

    pub async fn closed(&self) -> CloseReason {
        let mut closed = self.0.closed.subscribe();
        // The sender lives as long as `self`, so the wait ends only when the flag is set.
        let _ = closed.wait_for(|closed| *closed).await;
        self.0.reason()
    }

    /// The writer's failure, including a timeout draining queued frames. Check after
    /// [`Self::closed`] to include failures after the remote ended its input.
    pub fn write_error(&self) -> Option<&CloseReason> {
        self.0.write_error.get()
    }

    pub fn waiting(&self) -> usize {
        self.0.waiting.lock().len()
    }

    /// The remote's requests in flight: running, or answered and waiting for room in the queue.
    pub fn running(&self) -> usize {
        self.0.running.lock().len()
    }

    /// Reserve the answer before making the request visible to the writer.
    async fn enqueue(&self, id: i64, frame: Frame, tok: &CancelToken) -> Result<Pending, PeerError> {
        tok.check()?;
        let input_ended = self.0.input_ended.notified();
        let (sender, answer) = oneshot::channel();
        {
            let mut waiting = self.0.waiting.lock();
            // Check under the lock so `fail_waiting` cannot drain the map before this insertion.
            if let Some(reason) = self.0.reason.get() {
                return Err(PeerError::Closed(reason.clone()));
            }
            waiting.insert(id, sender);
        }
        let mut pending = Pending {
            peer: self.clone(),
            id,
            answer,
            sent: false,
            answered: false,
        };
        let slot = match room_unless_cancelled(tok, input_ended, self.0.outbox.reserve(frame.len())).await? {
            Some(Ok(slot)) => slot,
            Some(Err(_)) | None => return Err(PeerError::Closed(self.0.reason())),
        };
        // EOF can race the reservation. The outbox stays open for answers during the grace.
        if let Some(reason) = self.0.reason.get() {
            return Err(PeerError::Closed(reason.clone()));
        }
        slot.send(frame);
        pending.sent = true;
        Ok(pending)
    }
}

/// Recheck cancellation after the reservation. Both can happen in the same poll.
async fn room_unless_cancelled<T>(
    tok: &CancelToken,
    ended: impl Future<Output = ()>,
    room: impl Future<Output = T>,
) -> Result<Option<T>, PeerError> {
    let room = tokio::select! {
        biased;
        () = tok.cancelled() => return Err(PeerError::Cancelled),
        () = ended => return Ok(None),
        room = room => room,
    };
    tok.check()?;
    Ok(Some(room))
}

impl fmt::Debug for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Peer")
            .field("name", &self.0.name)
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

#[must_use = "dropping the pending request cancels it"]
pub struct Pending {
    peer: Peer,
    answer: oneshot::Receiver<Answer>,
    id: i64,
    sent: bool,
    answered: bool,
}

impl Pending {
    pub async fn receive(mut self, tok: &CancelToken) -> Result<Response, PeerError> {
        let answer = tokio::select! {
            biased;
            () = tok.cancelled() => return Err(PeerError::Cancelled),
            answer = &mut self.answer => answer,
        };
        self.answered = true;
        Ok(Response {
            answer: answer.map_err(|_| PeerError::Closed(self.peer.0.reason()))?,
            offload: self.peer.0.offload.clone(),
        })
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        let unanswered = self.peer.0.waiting.lock().remove(&self.id).is_some();
        if self.sent && unanswered {
            self.peer.0.cancel_remote(self.id);
        }
    }
}

impl Shared {
    fn reason(&self) -> CloseReason {
        self.reason.get().cloned().unwrap_or(CloseReason::Local)
    }

    fn close_with(&self, reason: CloseReason) {
        self.fail_waiting(reason);
        self.outbox.close();
        self.stop.cancel();
        // `register` checks `stop` under this lock, so no request starts uncancelled after this.
        for cancel in self.running.lock().values() {
            cancel.cancel();
        }
    }

    fn fail_waiting(&self, reason: CloseReason) {
        if self.reason.set(reason).is_ok() {
            self.input_ended.notify_waiters();
            tracing::debug!(target: "ned_rpc", peer = %self.name, "the connection ends: {}", self.reason());
        }
        // Dropping the senders wakes callers, which read the reason recorded above.
        let waiting = std::mem::take(&mut *self.waiting.lock());
        drop(waiting);
    }

    async fn send(&self, frame: Frame) -> Result<(), PeerError> {
        self.outbox
            .send(frame)
            .await
            .map_err(|_| PeerError::Closed(self.reason()))
    }

    /// Neither the reader nor a dropped request can wait for the remote. Only error replies need
    /// an overflow limit because our own queued requests bound cancel notifications.
    fn post(self: &Arc<Self>, frame: Frame, posted: Posted) {
        let mut overflow = self.overflow.lock();
        if self.stop.is_cancelled() {
            return;
        }
        // Preserve posting order even if the outbox now has room.
        let frame = if overflow.draining {
            frame
        } else {
            match self.outbox.try_send(frame) {
                Ok(()) | Err(Rejected::Closed) => return,
                Err(Rejected::Full(frame)) => frame,
            }
        };
        let answer = posted == Posted::Answer;
        // Error answers can echo large string ids, so their bytes are bounded too; one larger than the
        // budget may still wait alone.
        let too_many = overflow.answers >= self.limits.queue_messages;
        let too_large = overflow.answer_bytes > 0
            && overflow.answer_bytes.saturating_add(frame.len()) > self.limits.queue_bytes;
        if answer && (too_many || too_large) {
            drop(overflow);
            tracing::warn!(target: "ned_rpc", peer = %self.name, "closing the connection: the remote reads nothing");
            self.close_with(CloseReason::Stalled);
            return;
        }
        if answer {
            overflow.answers += 1;
            overflow.answer_bytes += frame.len();
        }
        overflow.frames.push_back((frame, posted));
        if !overflow.draining {
            overflow.draining = true;
            self.runtime.spawn(drain_overflow(Arc::clone(self)));
        }
    }

    fn cancel_remote(self: &Arc<Self>, id: i64) {
        match self.dialect.cancel(id) {
            Ok(frame) => self.post(frame, Posted::Cancel),
            Err(error) => {
                tracing::error!(target: "ned_rpc", peer = %self.name, "cannot write a cancel: {error}");
            }
        }
    }

    fn post_error(self: &Arc<Self>, id: Option<&Id>, error: &RpcError) {
        match message::error_answer(id, error) {
            Ok(frame) => self.post(frame, Posted::Answer),
            Err(error) => {
                tracing::error!(target: "ned_rpc", peer = %self.name, "cannot write an error: {error}");
            }
        }
    }

    fn report_panic(&self, what: &str, panic: &(dyn Any + Send)) -> PanicReport {
        let report = trace::report(panic);
        tracing::error!(target: "ned_rpc", peer = %self.name, "the {what} handler panicked: {report}");
        report
    }

    fn request_panicked(&self, panic: &(dyn Any + Send)) -> RpcError {
        let report = self.report_panic("request", panic);
        RpcError::internal(format!("internal error: {}", report.message))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Posted {
    Answer,
    Cancel,
}

#[derive(Default)]
struct Overflow {
    frames: VecDeque<(Frame, Posted)>,
    /// Error answers waiting behind the frame currently reserving a slot.
    answers: usize,
    answer_bytes: usize,
    draining: bool,
}

/// Leave the front frame in the overflow until it has a slot. On close the writer takes whatever
/// remains, including a frame still waiting for room.
async fn drain_overflow(shared: Arc<Shared>) {
    loop {
        let len = {
            let mut overflow = shared.overflow.lock();
            let Some((frame, posted)) = overflow.frames.front() else {
                overflow.draining = false;
                return;
            };
            let len = frame.len();
            if *posted == Posted::Answer {
                overflow.answers -= 1;
                overflow.answer_bytes -= len;
            }
            len
        };
        let Ok(slot) = shared.outbox.reserve(len).await else {
            return;
        };
        if let Some((frame, _)) = shared.overflow.lock().frames.pop_front() {
            slot.send(frame);
        }
    }
}

/// The first task to end starts closing the connection. The second marks it closed.
struct TaskEnd(Arc<Shared>);

impl Drop for TaskEnd {
    fn drop(&mut self) {
        self.0.close_with(CloseReason::Local);
        if self.0.tasks.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.closed.send_replace(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;

    use super::*;

    #[test]
    fn a_cancel_that_comes_while_the_room_is_granted_keeps_the_request_unsent() {
        let tok = CancelToken::detached();
        let room = async {
            tok.cancel();
            "room"
        };
        let granted = room_unless_cancelled(&tok, future::pending(), room).now_or_never();
        assert!(matches!(granted, Some(Err(PeerError::Cancelled))), "{granted:?}");
        let live = CancelToken::detached();
        let granted = room_unless_cancelled(&live, future::pending(), async { "room" }).now_or_never();
        assert!(matches!(granted, Some(Ok(Some("room")))), "{granted:?}");
    }
}
