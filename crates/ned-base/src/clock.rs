// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Editor timers and debounces use the injected clock. The harness leaves Tokio time
//! running for I/O timeouts.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant, SystemTime};

use futures_util::future::BoxFuture;
use parking_lot::{Mutex, MutexGuard};

pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> Instant;

    fn sleep_until(&self, t: Instant) -> BoxFuture<'static, ()>;

    fn sleep(&self, d: Duration) -> BoxFuture<'static, ()> {
        self.sleep_until(self.now() + d)
    }

    /// `ManualClock` omits recurring checks from `next_deadline` so advancing through all
    /// pending timers can finish.
    fn sleep_until_recurring(&self, t: Instant) -> BoxFuture<'static, ()> {
        self.sleep_until(t)
    }

    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Fix the start at 2026-11-13 09:00:00 UTC for reproducible timestamps.
const MANUAL_WALL_START: u64 = 1_794_560_400;

fn manual_wall_start() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(MANUAL_WALL_START)
}

/// Requires a Tokio runtime with time enabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealClock;

impl Clock for RealClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep_until(&self, t: Instant) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep_until(t.into()))
    }
}

#[derive(Clone)]
pub struct ManualClock(Arc<Mutex<ManualState>>);

struct ManualState {
    start: Instant,
    now: Instant,
    next_id: u64,
    sleepers: BTreeMap<(Instant, u64), Sleeper>,
}

struct Sleeper {
    waker: Waker,
    recurring: bool,
}

impl fmt::Debug for ManualClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.0.lock();
        f.debug_struct("ManualClock")
            .field("sleepers", &state.sleepers.len())
            .finish_non_exhaustive()
    }
}

impl Default for ManualClock {
    fn default() -> Self {
        Self::new()
    }
}

impl ManualClock {
    pub fn new() -> Self {
        let now = Instant::now();
        Self(Arc::new(Mutex::new(ManualState {
            start: now,
            now,
            next_id: 0,
            sleepers: BTreeMap::new(),
        })))
    }

    pub fn advance(&self, d: Duration) {
        let state = self.0.lock();
        let to = state.now + d;
        advance_locked(state, to);
    }

    pub fn advance_to(&self, t: Instant) {
        advance_locked(self.0.lock(), t);
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.0
            .lock()
            .sleepers
            .iter()
            .find(|(_, sleeper)| !sleeper.recurring)
            .map(|((t, _), _)| *t)
    }
}

/// Unlock before waking sleepers because a woken task may poll its sleep immediately.
fn advance_locked(mut state: MutexGuard<'_, ManualState>, to: Instant) {
    if to > state.now {
        state.now = to;
    }
    let now = state.now;
    let pending = state.sleepers.split_off(&(now, u64::MAX));
    let due = std::mem::replace(&mut state.sleepers, pending);
    drop(state);
    for sleeper in due.into_values() {
        sleeper.waker.wake();
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.0.lock().now
    }

    fn wall(&self) -> SystemTime {
        let state = self.0.lock();
        manual_wall_start() + (state.now - state.start)
    }

    fn sleep_until(&self, t: Instant) -> BoxFuture<'static, ()> {
        Box::pin(ManualSleep {
            clock: Arc::clone(&self.0),
            deadline: t,
            id: None,
            recurring: false,
        })
    }

    fn sleep_until_recurring(&self, t: Instant) -> BoxFuture<'static, ()> {
        Box::pin(ManualSleep {
            clock: Arc::clone(&self.0),
            deadline: t,
            id: None,
            recurring: true,
        })
    }
}

struct ManualSleep {
    clock: Arc<Mutex<ManualState>>,
    deadline: Instant,
    id: Option<u64>,
    recurring: bool,
}

impl Future for ManualSleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let deadline = self.deadline;
        let mut state = self.clock.lock();
        if state.now >= deadline {
            if let Some(id) = self.id {
                state.sleepers.remove(&(deadline, id));
            }
            drop(state);
            self.id = None;
            return Poll::Ready(());
        }
        let id = match self.id {
            Some(id) => id,
            None => {
                let id = state.next_id;
                state.next_id += 1;
                id
            }
        };
        let sleeper = Sleeper {
            waker: cx.waker().clone(),
            recurring: self.recurring,
        };
        state.sleepers.insert((deadline, id), sleeper);
        drop(state);
        self.id = Some(id);
        Poll::Pending
    }
}

impl Drop for ManualSleep {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.clock.lock().sleepers.remove(&(self.deadline, id));
        }
    }
}
