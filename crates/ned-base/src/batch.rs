// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Producers merge into one pending batch. At most `in_flight + 1` batches can be buffered,
//! including those a slow consumer has taken but not finished.
//! A full pending batch stops the producer reading, so back-pressure reaches the child process.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::pin::pin;
use std::sync::Arc;

use parking_lot::{Condvar, Mutex};
use tokio::sync::Notify;

use crate::{ErrorKind, Kinded};

pub trait Merge {
    fn merge(&mut self, later: Self);

    /// The batch's size in the unit of its limit: bytes or items.
    fn weight(&self) -> usize;
}

impl<T> Merge for Vec<T> {
    fn merge(&mut self, later: Self) {
        self.extend(later);
    }
    fn weight(&self) -> usize {
        self.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatchLimits {
    pub in_flight: u8,
    /// The weight limit for merging. A single oversized batch is taken whole.
    pub max_weight: usize,
}

impl BatchLimits {
    pub const BYTES: Self = Self {
        in_flight: 2,
        max_weight: 256 * 1024,
    };

    pub const ITEMS: Self = Self {
        in_flight: 2,
        max_weight: 4096,
    };
}

impl Default for BatchLimits {
    fn default() -> Self {
        Self::BYTES
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("the stream is closed")]
pub struct Closed;

impl Kinded for Closed {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Cancelled
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TryPushError<T> {
    #[error("the stream is full")]
    Full(T),
    #[error("the stream is closed")]
    Closed(T),
}

impl<T> Kinded for TryPushError<T> {
    fn kind(&self) -> ErrorKind {
        match self {
            TryPushError::Full(_) => ErrorKind::Busy,
            TryPushError::Closed(_) => ErrorKind::Cancelled,
        }
    }
}

impl<T> TryPushError<T> {
    pub fn into_inner(self) -> T {
        match self {
            TryPushError::Full(batch) | TryPushError::Closed(batch) => batch,
        }
    }
}

/// Keep `wake` cheap. Producers call it when a batch appears or the stream ends.
/// Panics if `limits.in_flight` is zero.
pub fn batch_channel<T: Merge + Send>(
    limits: BatchLimits,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> (BatchSink<T>, BatchSource<T>) {
    assert!(limits.in_flight > 0, "a batch stream needs at least one credit");
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            pending: None,
            in_flight: 0,
            senders: 1,
            closed: false,
            consumer: true,
        }),
        limits,
        wake,
        space: Notify::new(),
        space_blocking: Condvar::new(),
    });
    (
        BatchSink {
            shared: Arc::clone(&shared),
        },
        BatchSource { shared },
    )
}

/// Receives whatever is ready without waiting for a full batch.
pub fn batch_reader<T: Merge + Send + Default>(limits: BatchLimits) -> (BatchSink<T>, BatchReader<T>) {
    let ready = Arc::new(Notify::new());
    let wake = ready.clone();
    let (sink, source) = batch_channel(limits, Arc::new(move || wake.notify_one()));
    (sink, BatchReader { source, ready })
}

pub struct BatchReader<T: Merge + Send> {
    source: BatchSource<T>,
    ready: Arc<Notify>,
}

impl<T: Merge + Send + Default> BatchReader<T> {
    pub async fn recv(&mut self) -> Option<T> {
        loop {
            if let Some(mut batch) = self.source.take() {
                return Some(std::mem::take(&mut *batch));
            }
            if self.source.is_finished() {
                return None;
            }
            self.ready.notified().await;
        }
    }
}

struct Shared<T> {
    state: Mutex<State<T>>,
    limits: BatchLimits,
    wake: Arc<dyn Fn() + Send + Sync>,
    space: Notify,
    space_blocking: Condvar,
}

struct State<T> {
    pending: Option<T>,
    in_flight: u8,
    senders: usize,
    closed: bool,
    consumer: bool,
}

impl<T> State<T> {
    fn is_closed(&self) -> bool {
        self.closed || !self.consumer
    }
}

impl<T: Merge> Shared<T> {
    /// `Ok(true)` means the consumer needs a wake.
    fn place(&self, state: &mut State<T>, batch: T) -> Result<bool, TryPushError<T>> {
        if state.is_closed() {
            return Err(TryPushError::Closed(batch));
        }
        match &mut state.pending {
            None => {
                state.pending = Some(batch);
                Ok(true)
            }
            Some(pending)
                if pending
                    .weight()
                    .checked_add(batch.weight())
                    .is_some_and(|weight| weight <= self.limits.max_weight) =>
            {
                pending.merge(batch);
                Ok(false)
            }
            Some(_) => Err(TryPushError::Full(batch)),
        }
    }

    fn notify_space(&self) {
        self.space.notify_waiters();
        self.space_blocking.notify_all();
    }
}

/// The last drop or any clone's explicit `close` ends the stream.
pub struct BatchSink<T: Merge + Send> {
    shared: Arc<Shared<T>>,
}

impl<T: Merge + Send> fmt::Debug for BatchSink<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchSink")
            .field("limits", &self.shared.limits)
            .finish_non_exhaustive()
    }
}

impl<T: Merge + Send> Clone for BatchSink<T> {
    fn clone(&self) -> Self {
        self.shared.state.lock().senders += 1;
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T: Merge + Send> BatchSink<T> {
    pub fn try_push(&self, batch: T) -> Result<(), TryPushError<T>> {
        let created = self.shared.place(&mut self.shared.state.lock(), batch)?;
        if created {
            (self.shared.wake)();
        }
        Ok(())
    }

    pub async fn push(&self, mut batch: T) -> Result<(), Closed> {
        loop {
            let mut space = pin!(self.shared.space.notified());
            space.as_mut().enable();
            match self.try_push(batch) {
                Ok(()) => return Ok(()),
                Err(TryPushError::Closed(_)) => return Err(Closed),
                Err(TryPushError::Full(back)) => batch = back,
            }
            space.await;
        }
    }

    /// Never block the core or UI thread waiting for space.
    pub fn push_blocking(&self, mut batch: T) -> Result<(), Closed> {
        let mut state = self.shared.state.lock();
        loop {
            match self.shared.place(&mut state, batch) {
                Ok(created) => {
                    drop(state);
                    if created {
                        (self.shared.wake)();
                    }
                    return Ok(());
                }
                Err(TryPushError::Closed(_)) => return Err(Closed),
                Err(TryPushError::Full(back)) => batch = back,
            }
            self.shared.space_blocking.wait(&mut state);
        }
    }

    /// The consumer can still take the pending batch.
    pub fn close(&self) {
        self.shared.state.lock().closed = true;
        self.shared.notify_space();
        (self.shared.wake)();
    }

    pub fn is_closed(&self) -> bool {
        self.shared.state.lock().is_closed()
    }
}

impl<T: Merge + Send> Drop for BatchSink<T> {
    fn drop(&mut self) {
        let last = {
            let mut state = self.shared.state.lock();
            state.senders -= 1;
            state.senders == 0 && !state.closed
        };
        if last {
            self.close();
        }
    }
}

pub struct BatchSource<T: Merge + Send> {
    shared: Arc<Shared<T>>,
}

impl<T: Merge + Send> fmt::Debug for BatchSource<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchSource")
            .field("limits", &self.shared.limits)
            .finish_non_exhaustive()
    }
}

impl<T: Merge + Send> BatchSource<T> {
    /// The guard holds a credit until dropped. Keep it across turns of a resumable applier.
    pub fn take(&self) -> Option<InFlight<T>> {
        let batch = {
            let mut state = self.shared.state.lock();
            if state.in_flight >= self.shared.limits.in_flight {
                return None;
            }
            let batch = state.pending.take()?;
            state.in_flight += 1;
            batch
        };
        self.shared.notify_space();
        Some(InFlight {
            shared: Arc::clone(&self.shared),
            batch,
        })
    }

    /// Whether a batch is waiting to be taken, even if no credit is free.
    pub fn has_pending(&self) -> bool {
        self.shared.state.lock().pending.is_some()
    }

    pub fn is_idle(&self) -> bool {
        let state = self.shared.state.lock();
        state.pending.is_none() && state.in_flight == 0
    }

    pub fn is_finished(&self) -> bool {
        let state = self.shared.state.lock();
        state.closed && state.pending.is_none() && state.in_flight == 0
    }
}

impl<T: Merge + Send> Drop for BatchSource<T> {
    fn drop(&mut self) {
        self.shared.state.lock().consumer = false;
        self.shared.notify_space();
    }
}

pub struct InFlight<T: Merge + Send> {
    shared: Arc<Shared<T>>,
    batch: T,
}

impl<T: Merge + Send> Deref for InFlight<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.batch
    }
}

impl<T: Merge + Send> DerefMut for InFlight<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.batch
    }
}

impl<T: Merge + Send + fmt::Debug> fmt::Debug for InFlight<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("InFlight").field(&self.batch).finish()
    }
}

impl<T: Merge + Send> Drop for InFlight<T> {
    fn drop(&mut self) {
        let more = {
            let mut state = self.shared.state.lock();
            state.in_flight -= 1;
            state.pending.is_some()
        };
        // The consumer may have woken for this batch before it had a free credit.
        if more {
            (self.shared.wake)();
        }
    }
}
