// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Dequeueing frees a channel slot, but byte permits stay held until the frame is written.
//! An oversized frame takes all byte permits so it can still go through alone.

use std::sync::Arc;

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, TryAcquireError, mpsc};

use crate::framing::Frame;
use crate::limits::Limits;

pub(super) struct Outbox {
    messages: mpsc::Sender<Queued>,
    bytes: Arc<Semaphore>,
    max_permits: usize,
    /// Wakes senders that already hold byte permits and are waiting for a channel slot.
    closed: Notify,
}

pub(super) struct Queue(mpsc::Receiver<Queued>);

pub(super) struct Queued {
    pub(super) frame: Frame,
    _room: OwnedSemaphorePermit,
}

pub(super) struct Slot<'a> {
    message: mpsc::Permit<'a, Queued>,
    room: OwnedSemaphorePermit,
}

impl Slot<'_> {
    pub(super) fn send(self, frame: Frame) {
        self.message.send(Queued {
            frame,
            _room: self.room,
        });
    }
}

pub(super) struct Closed;

pub(super) enum Rejected {
    Full(Frame),
    Closed,
}

impl Outbox {
    pub(super) fn new(limits: &Limits) -> (Outbox, Queue) {
        let max_permits = limits
            .queue_bytes
            .clamp(1, Semaphore::MAX_PERMITS.min(u32::MAX as usize));
        // A bounded channel panics at 0 or above the semaphore's maximum: a limit counts as the nearest.
        let capacity = limits.queue_messages.clamp(1, Semaphore::MAX_PERMITS);
        let (messages, queue) = mpsc::channel(capacity);
        let outbox = Outbox {
            messages,
            bytes: Arc::new(Semaphore::new(max_permits)),
            max_permits,
            closed: Notify::new(),
        };
        (outbox, Queue(queue))
    }

    pub(super) async fn send(&self, frame: Frame) -> Result<(), Closed> {
        self.reserve(frame.len()).await?.send(frame);
        Ok(())
    }

    pub(super) async fn reserve(&self, len: usize) -> Result<Slot<'_>, Closed> {
        let closed = self.closed.notified();
        let room = Arc::clone(&self.bytes)
            .acquire_many_owned(self.permits(len))
            .await
            .map_err(|_| Closed)?;
        let message = tokio::select! {
            biased;
            slot = self.messages.reserve() => slot.map_err(|_| Closed)?,
            () = closed => return Err(Closed),
        };
        // A slot can become available just as close wakes the sender.
        if self.bytes.is_closed() {
            return Err(Closed);
        }
        Ok(Slot { message, room })
    }

    pub(super) fn try_send(&self, frame: Frame) -> Result<(), Rejected> {
        let room = match Arc::clone(&self.bytes).try_acquire_many_owned(self.permits(frame.len())) {
            Ok(room) => room,
            Err(TryAcquireError::NoPermits) => return Err(Rejected::Full(frame)),
            Err(TryAcquireError::Closed) => return Err(Rejected::Closed),
        };
        let message = match self.messages.try_reserve() {
            Ok(slot) => slot,
            Err(mpsc::error::TrySendError::Full(())) => return Err(Rejected::Full(frame)),
            Err(mpsc::error::TrySendError::Closed(())) => return Err(Rejected::Closed),
        };
        if self.bytes.is_closed() {
            return Err(Rejected::Closed);
        }
        Slot { message, room }.send(frame);
        Ok(())
    }

    pub(super) fn close(&self) {
        self.bytes.close();
        self.closed.notify_waiters();
    }

    fn permits(&self, len: usize) -> u32 {
        len.min(self.max_permits) as u32
    }
}

impl Queue {
    pub(super) async fn recv(&mut self) -> Option<Queued> {
        self.0.recv().await
    }

    pub(super) fn try_recv(&mut self) -> Option<Queued> {
        self.0.try_recv().ok()
    }

    pub(super) fn close(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;

    use super::*;

    fn frame(len: usize) -> Frame {
        Frame::new(Bytes::from(vec![b' '; len]))
    }

    fn limits(messages: usize, bytes: usize) -> Limits {
        Limits {
            queue_messages: messages,
            queue_bytes: bytes,
            ..Limits::API
        }
    }

    #[tokio::test]
    async fn a_sender_waiting_for_a_message_slot_cannot_enter_after_close() {
        let (outbox, mut queue) = Outbox::new(&limits(1, 100));
        assert!(outbox.try_send(frame(3)).is_ok());
        let mut waiting = std::pin::pin!(outbox.send(frame(4)));
        let mut another = std::pin::pin!(outbox.send(frame(5)));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        assert!(futures_util::poll!(&mut another).is_pending());
        outbox.close();
        assert!(matches!(
            futures_util::poll!(&mut another),
            std::task::Poll::Ready(Err(Closed))
        ));
        assert_eq!(queue.recv().await.unwrap().frame.len(), 3);
        assert!(waiting.await.is_err());
        assert!(queue.try_recv().is_none());
    }
}
