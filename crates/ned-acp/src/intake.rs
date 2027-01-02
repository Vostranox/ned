// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! One queue preserves wire order. Notifications can slow the stdout reader down.
//! Requests and replies must enter without waiting. Their senders limit how many can be in flight.

use std::collections::VecDeque;
use std::pin::pin;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::Notify;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capacity {
    pub items: usize,
    pub bytes: usize,
}

impl Capacity {
    pub const CONNECTION: Capacity = Capacity {
        items: 256,
        bytes: 16 << 20,
    };
}

#[derive(Debug, PartialEq, Eq)]
pub struct Gone<T>(pub T);

pub fn channel<T>(capacity: Capacity) -> (IntakeSender<T>, IntakeReceiver<T>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            items: VecDeque::new(),
            bytes: 0,
            closed: false,
            peak: 0,
        }),
        capacity,
        arrived: Notify::new(),
        room: Notify::new(),
    });
    (
        IntakeSender {
            shared: Arc::clone(&shared),
        },
        IntakeReceiver { shared },
    )
}

struct Shared<T> {
    state: Mutex<State<T>>,
    capacity: Capacity,
    arrived: Notify,
    room: Notify,
}

struct State<T> {
    items: VecDeque<(T, usize)>,
    bytes: usize,
    closed: bool,
    peak: usize,
}

impl<T> State<T> {
    fn add(&mut self, item: T, weight: usize) {
        self.items.push_back((item, weight));
        self.bytes += weight;
        self.peak = self.peak.max(self.items.len());
    }

    fn has_room(&self, capacity: Capacity, weight: usize) -> bool {
        self.items.is_empty()
            || (self.items.len() < capacity.items && self.bytes.saturating_add(weight) <= capacity.bytes)
    }
}

pub struct IntakeSender<T> {
    shared: Arc<Shared<T>>,
}

impl<T> Clone for IntakeSender<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> IntakeSender<T> {
    /// An oversized item can enter an empty queue so the sender can still make progress.
    ///
    /// # Errors
    ///
    /// [`Gone`] when the receiver is gone.
    pub async fn push(&self, mut item: T, weight: usize) -> Result<(), Gone<T>> {
        loop {
            let mut room = pin!(self.shared.room.notified());
            room.as_mut().enable();
            match self.add(item, weight, false) {
                Ok(()) => return Ok(()),
                Err(Refused::Gone(item)) => return Err(Gone(item)),
                Err(Refused::Full(back)) => item = back,
            }
            room.await;
        }
    }

    /// Bypasses both limits. Only callers that bound their own backlog may use this.
    ///
    /// # Errors
    ///
    /// [`Gone`] when the receiver is gone.
    pub fn push_now(&self, item: T, weight: usize) -> Result<(), Gone<T>> {
        match self.add(item, weight, true) {
            Ok(()) => Ok(()),
            Err(Refused::Gone(item) | Refused::Full(item)) => Err(Gone(item)),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.shared.state.lock().closed
    }

    /// The single stdout reader queues its current notification before waiting.
    /// Do not read another message until both limits allow it.
    pub(crate) async fn wait_for_room(&self) {
        loop {
            let mut room = pin!(self.shared.room.notified());
            room.as_mut().enable();
            {
                let state = self.shared.state.lock();
                if state.closed || state.has_room(self.shared.capacity, 1) {
                    return;
                }
            }
            room.await;
        }
    }

    fn add(&self, item: T, weight: usize, always: bool) -> Result<(), Refused<T>> {
        let mut state = self.shared.state.lock();
        if state.closed {
            return Err(Refused::Gone(item));
        }
        if !always && !state.has_room(self.shared.capacity, weight) {
            return Err(Refused::Full(item));
        }
        state.add(item, weight);
        let more = state.items.len() < self.shared.capacity.items && state.bytes < self.shared.capacity.bytes;
        drop(state);
        self.shared.arrived.notify_one();
        if more && !always {
            // One wake-up reaches only one sender, even if several items fit.
            self.shared.room.notify_one();
        }
        Ok(())
    }
}

enum Refused<T> {
    Full(T),
    Gone(T),
}

/// Dropping the receiver closes the queue and wakes blocked senders.
pub struct IntakeReceiver<T> {
    shared: Arc<Shared<T>>,
}

impl<T> IntakeReceiver<T> {
    /// Dropping all senders does not wake the receiver.
    pub async fn recv(&mut self) -> T {
        let shared = Arc::clone(&self.shared);
        loop {
            let mut arrived = pin!(shared.arrived.notified());
            arrived.as_mut().enable();
            if let Some(item) = self.try_recv() {
                return item;
            }
            arrived.await;
        }
    }

    pub fn try_recv(&mut self) -> Option<T> {
        let mut state = self.shared.state.lock();
        let (item, weight) = state.items.pop_front()?;
        state.bytes -= weight;
        drop(state);
        self.shared.room.notify_one();
        Some(item)
    }

    pub fn len(&self) -> usize {
        self.shared.state.lock().items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn peak(&self) -> usize {
        self.shared.state.lock().peak
    }
}

impl<T> Drop for IntakeReceiver<T> {
    fn drop(&mut self) {
        let items = {
            let mut state = self.shared.state.lock();
            state.closed = true;
            std::mem::take(&mut state.items)
        };
        // Dropping an item can send another item and take the same lock.
        drop(items);
        self.shared.room.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::FutureExt;

    use super::*;

    const SMALL: Capacity = Capacity { items: 2, bytes: 100 };

    #[tokio::test]
    async fn items_come_out_in_the_order_they_went_in_whichever_way() {
        let (sender, mut receiver) = channel(Capacity::CONNECTION);
        sender.push(1, 1).await.unwrap();
        sender.push_now(2, 1).unwrap();
        sender.push(3, 1).await.unwrap();
        assert_eq!(
            [
                receiver.recv().await,
                receiver.recv().await,
                receiver.recv().await
            ],
            [1, 2, 3]
        );
        assert!(receiver.try_recv().is_none());
    }

    #[tokio::test]
    async fn a_full_queue_holds_its_sender_back_until_an_item_leaves() {
        let (sender, mut receiver) = channel(SMALL);
        sender.push(1, 1).await.unwrap();
        sender.push(2, 1).await.unwrap();
        let waiting = tokio::spawn({
            let sender = sender.clone();
            async move { sender.push(3, 1).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished(), "two items fill the queue");
        assert_eq!(receiver.len(), 2);
        assert_eq!(receiver.recv().await, 1);
        waiting.await.unwrap().unwrap();
        assert_eq!([receiver.recv().await, receiver.recv().await], [2, 3]);
        assert_eq!(receiver.peak(), 2, "the bound held");
    }

    #[tokio::test]
    async fn bytes_bound_the_queue_too_and_a_large_item_goes_in_alone() {
        let (sender, mut receiver) = channel(SMALL);
        sender.push("small", 60).await.unwrap();
        assert!(
            sender.push("over", 50).now_or_never().is_none(),
            "110 bytes would pass the 100 the queue holds"
        );
        assert_eq!(receiver.recv().await, "small");
        sender.push("huge", 1000).await.unwrap();
        assert_eq!(
            receiver.recv().await,
            "huge",
            "an item over the limit enters an empty queue"
        );
    }

    #[tokio::test]
    async fn push_now_never_waits_and_keeps_its_place() {
        let (sender, mut receiver) = channel(SMALL);
        sender.push(1, 1).await.unwrap();
        sender.push(2, 1).await.unwrap();
        sender.push_now(3, 1).unwrap();
        assert_eq!(receiver.len(), 3, "past the capacity");
        let waiting = tokio::spawn({
            let sender = sender.clone();
            async move { sender.push(4, 1).await }
        });
        for expected in 1..=4 {
            assert_eq!(receiver.recv().await, expected);
        }
        waiting.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn many_waiting_senders_all_get_in_once_there_is_room() {
        let (sender, mut receiver) = channel(SMALL);
        let senders: Vec<_> = (0..20)
            .map(|n| {
                let sender = sender.clone();
                tokio::spawn(async move { sender.push(n, 1).await })
            })
            .collect();
        let mut got = Vec::new();
        for _ in 0..20 {
            got.push(receiver.recv().await);
        }
        for sender in senders {
            sender.await.unwrap().unwrap();
        }
        got.sort_unstable();
        assert_eq!(got, (0..20).collect::<Vec<_>>());
        assert!(receiver.peak() <= SMALL.items);
    }

    #[tokio::test]
    async fn a_gone_receiver_gives_the_items_back() {
        let (sender, receiver) = channel(SMALL);
        sender.push(1, 1).await.unwrap();
        sender.push(2, 1).await.unwrap();
        let waiting = tokio::spawn({
            let sender = sender.clone();
            async move { sender.push(3, 1).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(receiver);
        assert_eq!(waiting.await.unwrap(), Err(Gone(3)));
        assert_eq!(sender.push_now(4, 1), Err(Gone(4)));
        assert!(sender.is_closed());
    }
}
