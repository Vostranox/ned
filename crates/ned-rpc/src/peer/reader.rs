// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The reader must never wait for outgoing queue space. A remote busy writing may not
//! read again until we drain its input.

use std::future::poll_fn;
use std::panic::{self, AssertUnwindSafe};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use futures_util::stream::Stream;
use ned_base::{CancelToken, ErrorKind};
use tokio_util::bytes::Bytes;
use tracing::Instrument;

use super::{Answer, Incoming, Peer, Reply, Shared, TaskEnd};
use crate::error::{CloseReason, RpcError};
use crate::framing::FrameError;
use crate::message::{self, Dialect, Id, Malformed, Message, Notification, Request};

/// Services budget under 100 µs of CPU per poll.
const SLICE: Duration = Duration::from_micros(50);

pub(super) async fn run<R>(peer: Peer, frames: R, handler: Arc<dyn Incoming>)
where
    R: Stream<Item = Result<Bytes, FrameError>> + Send + 'static,
{
    let _end = TaskEnd(Arc::clone(&peer.0));
    if let Some(reason) = read(&peer, frames, &handler).await {
        peer.0.close_with(reason);
    }
}

async fn read<R>(peer: &Peer, frames: R, handler: &Arc<dyn Incoming>) -> Option<CloseReason>
where
    R: Stream<Item = Result<Bytes, FrameError>> + Send + 'static,
{
    let shared = &peer.0;
    let stop = shared.stop.clone();
    let frames = pin!(frames);
    let mut frames = Sliced::new(frames);
    loop {
        let next = tokio::select! {
            biased;
            () = stop.cancelled() => return None,
            next = frames.next() => next,
        };
        let frame = match next {
            Some(Ok(frame)) => frame,
            Some(Err(error)) => return Some(shared.refuse_stream(error)),
            None => {
                shared.finish_answering(&stop).await;
                return Some(CloseReason::Eof);
            }
        };
        let limit = shared.limits.max_message;
        if frame.len() > limit {
            return Some(shared.refuse_stream(FrameError::TooLarge { limit }));
        }
        if !dispatch(peer, handler, &stop, frame).await {
            return None;
        }
    }
}

/// Cancel parameters can contain large extra fields. Read them on the same worker as the envelope.
enum Parsed {
    Message(Message),
    Cancel(Option<Id>),
}

fn parse(frame: Bytes, dialect: Dialect) -> Result<Parsed, Malformed> {
    match message::parse(frame)? {
        Message::Notification(note) if note.method == dialect.cancel_method => {
            let id = note
                .params
                .as_ref()
                .and_then(|params| dialect.cancelled_id(params));
            Ok(Parsed::Cancel(id))
        }
        message => Ok(Parsed::Message(message)),
    }
}

async fn dispatch(peer: &Peer, handler: &Arc<dyn Incoming>, stop: &CancelToken, frame: Bytes) -> bool {
    let shared = &peer.0;
    if let Some(id) = message::reply_id(&frame) {
        shared.resolve_frame(id, frame);
        return true;
    }
    let dialect = shared.dialect;
    // Await the parse so a cancellation cannot overtake its request.
    let parsed = shared
        .offload
        .run(frame.len(), stop, move || parse(frame, dialect))
        .await;
    let Ok(parsed) = parsed else {
        return false;
    };
    match parsed {
        Ok(Parsed::Message(Message::Response { id, result })) => shared.resolve_parsed(id, result),
        Ok(Parsed::Message(Message::Request(request))) => accept(peer, request, handler),
        Ok(Parsed::Cancel(id)) => shared.cancel_running(id),
        Ok(Parsed::Message(Message::Notification(note))) => {
            return tokio::select! {
                biased;
                () = stop.cancelled() => false,
                () = deliver(peer, handler, note) => true,
            };
        }
        Err(malformed) => shared.reject(malformed),
    }
    true
}

/// Yield during bursts of ready frames so they cannot monopolize a single poll.
struct Sliced<'a, R> {
    frames: Pin<&'a mut R>,
    since: Instant,
}

impl<'a, R: Stream> Sliced<'a, R> {
    fn new(frames: Pin<&'a mut R>) -> Self {
        Self {
            frames,
            since: Instant::now(),
        }
    }

    async fn next(&mut self) -> Option<R::Item> {
        if self.since.elapsed() >= SLICE {
            tokio::task::yield_now().await;
            self.since = Instant::now();
        }
        let mut waited = false;
        let next = poll_fn(|cx| {
            let polled = self.frames.as_mut().poll_next(cx);
            waited |= polled.is_pending();
            polled
        })
        .await;
        if waited {
            self.since = Instant::now();
        }
        next
    }
}

fn accept(peer: &Peer, request: Request, handler: &Arc<dyn Incoming>) {
    let shared = &peer.0;
    let running = match shared.register(&request.id) {
        Ok(running) => running,
        Err(error) => return shared.post_error(Some(&request.id), &error),
    };
    let span = tracing::debug_span!(
        target: "ned_rpc", "request", peer = %shared.name, method = %request.method, id = %request.id
    );
    let cancel = running.cancel.clone();
    let started =
        span.in_scope(|| panic::catch_unwind(AssertUnwindSafe(|| handler.request(peer, request, cancel))));
    shared.runtime.spawn(answer(running, started).instrument(span));
}

/// A finished request still counts against `max_in_flight` while its answer waits for room.
struct Running {
    shared: Arc<Shared>,
    id: Id,
    cancel: CancelToken,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.shared.forget_running(&self.id, &self.cancel);
    }
}

async fn answer(running: Running, started: thread::Result<BoxFuture<'static, Reply>>) {
    let shared = &running.shared;
    let reply = match started {
        // The handler first: a reply that is ready wins over a cancel read meanwhile, so a request
        // whose work was done (a ned-api edit) is not reported cancelled.
        Ok(handling) => tokio::select! {
            biased;
            reply = AssertUnwindSafe(handling).catch_unwind() => {
                Some(reply.unwrap_or_else(|panic| Err(shared.request_panicked(&*panic))))
            }
            () = running.cancel.cancelled() => {
                shared.dialect.answers_cancelled.then(|| Err(RpcError::cancelled()))
            }
        },
        Err(panic) => Some(Err(shared.request_panicked(&*panic))),
    };
    let Some(reply) = reply.filter(|_| !shared.stop.is_cancelled()) else {
        return;
    };
    let limit = shared.limits.max_message;
    let answer = message::answer(&running.id, &reply).and_then(|frame| {
        if frame.len() <= limit {
            return Ok(frame);
        }
        // An oversized reply could make the remote close the shared connection.
        let refusal = format!("the result takes {} bytes; a message holds {limit}", frame.len());
        message::error_answer(Some(&running.id), &RpcError::new(ErrorKind::TooLarge, refusal))
    });
    match answer {
        Ok(frame) => {
            // The only send failure is a closing connection.
            let _ = shared.send(frame).await;
        }
        Err(error) => {
            let id = &running.id;
            tracing::error!(target: "ned_rpc", peer = %shared.name, "cannot answer request {id}: {error}");
        }
    }
}

async fn deliver(peer: &Peer, handler: &Arc<dyn Incoming>, note: Notification) {
    let span = tracing::debug_span!(
        target: "ned_rpc", "notification", peer = %peer.0.name, method = %note.method
    );
    let started =
        span.in_scope(|| panic::catch_unwind(AssertUnwindSafe(|| handler.notification(peer, note))));
    let finished = match started {
        Ok(handling) => AssertUnwindSafe(handling).catch_unwind().instrument(span).await,
        Err(panic) => Err(panic),
    };
    if let Err(panic) = finished {
        peer.0.report_panic("notification", &*panic);
    }
}

impl Peer {
    /// Let pending handlers queue their replies, then flush the writer. The caller owns the deadline.
    pub async fn close_after_replies(&self) {
        self.0.all_answered(&self.0.stop).await;
        self.close();
        self.closed().await;
    }
}

impl Shared {
    /// After EOF the remote can still read our replies, but can no longer send its own.
    async fn finish_answering(&self, stop: &CancelToken) {
        self.fail_waiting(CloseReason::Eof);
        if !self.eof_grace.is_zero() {
            let _ = tokio::time::timeout(self.eof_grace, self.all_answered(stop)).await;
        }
    }

    async fn all_answered(&self, stop: &CancelToken) {
        loop {
            // Registered before the check, so an answer queued in between still wakes it.
            let mut answered = pin!(self.answered.notified());
            answered.as_mut().enable();
            if self.running.lock().is_empty() {
                return;
            }
            tokio::select! {
                () = answered => {}
                () = stop.cancelled() => return,
            }
        }
    }

    fn resolve_frame(&self, id: i64, frame: Bytes) {
        let waiting = self.waiting.lock().remove(&id);
        match waiting {
            Some(waiting) => drop(waiting.send(Answer::Frame(frame))),
            None => tracing::debug!(
                target: "ned_rpc", peer = %self.name, "dropped an answer to request {id}, which nobody waits for"
            ),
        }
    }

    fn resolve_parsed(&self, id: Option<Id>, result: Reply) {
        let waiting = match &id {
            Some(Id::Int(id)) => self.waiting.lock().remove(id),
            _ => None,
        };
        if let Some(waiting) = waiting {
            drop(waiting.send(Answer::Parsed(result)));
            return;
        }
        let given_up = matches!(id, Some(Id::Int(id)) if self.issued(id));
        let id = id.map_or_else(|| "null".to_owned(), |id| id.to_string());
        match result {
            // LSP servers must reply even to cancelled requests.
            Err(error) if !given_up => tracing::warn!(
                target: "ned_rpc", peer = %self.name, "the remote reports an error for request {id}: {error}"
            ),
            _ => tracing::debug!(
                target: "ned_rpc", peer = %self.name, "dropped an answer to request {id}, which nobody waits for"
            ),
        }
    }

    /// Whether this side allocated request `id`, even if the request was never sent.
    fn issued(&self, id: i64) -> bool {
        0 < id && id < self.next_id.load(Ordering::Relaxed)
    }

    fn register(self: &Arc<Self>, id: &Id) -> Result<Running, RpcError> {
        let mut running = self.running.lock();
        // Check under the same lock as `close_with` so its cancellation pass can't miss us.
        if self.stop.is_cancelled() {
            return Err(RpcError::new(ErrorKind::Cancelled, "the connection is closing"));
        }
        if running.contains_key(id) {
            return Err(RpcError::invalid_request(format!(
                "request {id} is still running"
            )));
        }
        let max = self.limits.max_in_flight;
        if running.len() >= max {
            return Err(RpcError::new(
                ErrorKind::Busy,
                format!("more than {max} requests at once"),
            ));
        }
        // A root of its own: tokens of one tree share their wake-up, so a child of `stop` would wake
        // every handler of the connection whenever one request is cancelled.
        let cancel = CancelToken::detached();
        running.insert(id.clone(), cancel.clone());
        Ok(Running {
            shared: Arc::clone(self),
            id: id.clone(),
            cancel,
        })
    }

    fn forget_running(&self, id: &Id, cancel: &CancelToken) {
        let mut running = self.running.lock();
        if running.get(id).is_some_and(|known| known.same(cancel)) {
            running.remove(id);
            if running.is_empty() {
                self.answered.notify_waiters();
            }
        }
    }

    fn cancel_running(&self, id: Option<Id>) {
        let Some(id) = id else {
            tracing::debug!(target: "ned_rpc", peer = %self.name, "a cancel notification names no request");
            return;
        };
        if let Some(cancel) = self.running.lock().get(&id) {
            cancel.cancel();
        }
    }

    /// Only the first refusal reaches `Messages` to keep a noisy peer from flooding the log.
    fn reject(self: &Arc<Self>, malformed: Malformed) {
        let error = &malformed.error;
        if self.refused.fetch_add(1, Ordering::Relaxed) == 0 {
            tracing::warn!(
                target: "ned_rpc", peer = %self.name, "refused a message: {error}; later refusals are logged at debug"
            );
        } else {
            tracing::debug!(target: "ned_rpc", peer = %self.name, "refused a message: {error}");
        }
        self.post_error(malformed.id.as_ref(), error);
    }

    fn refuse_stream(self: &Arc<Self>, error: FrameError) -> CloseReason {
        let answer = match &error {
            FrameError::TooLarge { .. } => Some(RpcError::new(ErrorKind::TooLarge, error.to_string())),
            FrameError::Malformed(why) => Some(RpcError::parse_error(why)),
            FrameError::Io(_) => None,
        };
        if let Some(answer) = answer {
            tracing::warn!(target: "ned_rpc", peer = %self.name, "closing the connection: {error}");
            self.post_error(None, &answer);
        }
        CloseReason::from(error)
    }
}
