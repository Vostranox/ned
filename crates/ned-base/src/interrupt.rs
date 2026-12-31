// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The UI and watchdog tag interrupts and traceback requests with the core's busy epoch.
//! A late request must never interrupt Lua in a later batch.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::Thread;
use std::time::Duration;

use arc_swap::ArcSwapOption;

use crate::budget::monotonic_us;
use crate::cancel::QuitGen;

const fn is_busy_epoch(epoch: u64) -> bool {
    epoch % 2 == 1
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InterruptReason {
    User,
    UnitTimeout(Arc<str>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterruptReport {
    pub seq: u64,
    pub reason: InterruptReason,
}

pub struct InterruptState {
    pub quit: Arc<QuitGen>,
    busy_depth: AtomicU32,
    /// Moves on at every start and end of a busy period: odd while busy, even while idle, never reused.
    busy_epoch: AtomicU64,
    /// Microseconds on the [`monotonic_us`] clock when the outermost busy guard started; 0 when idle.
    busy_since_us: AtomicU64,
    fired_epoch: AtomicU64,
    trace_epoch: AtomicU64,
    gate_held: AtomicBool,
    seq: AtomicU64,
    last: ArcSwapOption<InterruptReport>,
    signal: OnceLock<Box<dyn Fn() + Send + Sync>>,
    watcher: OnceLock<Thread>,
    watcher_waits: AtomicBool,
}

impl std::fmt::Debug for InterruptState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InterruptState")
            .field("quit", &self.quit.get())
            .field("busy_depth", &self.busy_depth.load(Ordering::SeqCst))
            .field("fired", &self.fired())
            .field("gate_held", &self.gate_held())
            .field("seq", &self.seq())
            .finish_non_exhaustive()
    }
}

impl Default for InterruptState {
    fn default() -> Self {
        Self::new(Arc::new(QuitGen::new()))
    }
}

impl InterruptState {
    pub fn new(quit: Arc<QuitGen>) -> Self {
        Self {
            quit,
            busy_depth: AtomicU32::new(0),
            busy_epoch: AtomicU64::new(0),
            busy_since_us: AtomicU64::new(0),
            fired_epoch: AtomicU64::new(0),
            trace_epoch: AtomicU64::new(0),
            gate_held: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            last: ArcSwapOption::empty(),
            signal: OnceLock::new(),
            watcher: OnceLock::new(),
            watcher_waits: AtomicBool::new(false),
        }
    }

    /// Core thread only. Nested guards share the outermost guard's busy period.
    /// Guard each batch, task poll and script call so interrupts cover all three.
    pub fn busy(&self) -> BusyGuard<'_> {
        if self.busy_depth.fetch_add(1, Ordering::SeqCst) == 0 {
            // Publish the epoch before the time and clear the time first on drop. Otherwise a
            // reader could see a busy time with the preceding idle epoch and lose a quit.
            self.busy_epoch.fetch_add(1, Ordering::SeqCst);
            self.busy_since_us.store(monotonic_us().max(1), Ordering::SeqCst);
            if self.watcher_waits.load(Ordering::SeqCst)
                && let Some(watcher) = self.watcher.get()
            {
                watcher.unpark();
            }
        }
        BusyGuard { state: self }
    }

    /// The traceback sampler sleeps between busy periods to avoid waking an idle editor.
    pub fn watch_busy(&self, thread: Thread) -> bool {
        self.watcher.set(thread).is_ok()
    }

    /// Set this before checking for idle so a concurrent busy start cannot miss the watcher.
    pub fn set_watcher_waits(&self, waits: bool) {
        self.watcher_waits.store(waits, Ordering::SeqCst);
    }

    pub fn busy_epoch(&self) -> u64 {
        self.epoch()
    }

    pub fn is_busy(&self) -> bool {
        is_busy_epoch(self.epoch())
    }

    pub fn busy_for(&self) -> Option<Duration> {
        match self.busy_since_us.load(Ordering::SeqCst) {
            0 => None,
            since => Some(Duration::from_micros(monotonic_us().saturating_sub(since))),
        }
    }

    pub fn set_gate_held(&self, held: bool) {
        self.gate_held.store(held, Ordering::SeqCst);
    }

    pub fn gate_held(&self) -> bool {
        self.gate_held.load(Ordering::SeqCst)
    }

    /// The first installation wins. The signal arms the Lua stop hook on the core thread.
    pub fn install_signal(&self, f: Box<dyn Fn() + Send + Sync>) -> bool {
        self.signal.set(f).is_ok()
    }

    /// Call before dispatch and attach the returned sequence to the key. A held gate
    /// still warrants cancellation while the core is idle.
    pub fn on_quit_key(&self) -> Option<u64> {
        let epoch = self.epoch();
        let busy = is_busy_epoch(epoch);
        if !busy && !self.gate_held() {
            return None;
        }
        let seq = self.record(InterruptReason::User);
        self.quit.bump();
        if busy {
            self.fire(epoch);
        }
        Some(seq)
    }

    /// Ignore a late watchdog timeout if the startup unit has already left the core idle.
    pub fn fire_timeout(&self, unit: &str) {
        let epoch = self.epoch();
        if !is_busy_epoch(epoch) {
            return;
        }
        self.record(InterruptReason::UnitTimeout(Arc::from(unit)));
        self.quit.bump();
        self.fire(epoch);
    }

    /// Ask the Lua stop hook for a traceback without interrupting the script.
    pub fn request_traceback(&self) {
        self.request_traceback_for(self.epoch());
    }

    pub fn request_traceback_for(&self, epoch: u64) {
        if is_busy_epoch(epoch) && self.epoch() == epoch {
            self.want_trace(epoch);
        }
    }

    pub fn take_trace_request(&self) -> bool {
        let epoch = self.epoch();
        is_busy_epoch(epoch)
            && self
                .trace_epoch
                .compare_exchange(epoch, 0, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
    }

    pub fn fired(&self) -> bool {
        let epoch = self.epoch();
        is_busy_epoch(epoch) && self.fired_epoch.load(Ordering::SeqCst) == epoch
    }

    /// Clears a fired interrupt once the outermost Lua frame has returned (`ned-lua`).
    pub fn clear_fired(&self) {
        self.fired_epoch.store(0, Ordering::SeqCst);
    }

    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::SeqCst)
    }

    pub fn last_interrupt(&self) -> Option<Arc<InterruptReport>> {
        self.last.load_full()
    }

    fn epoch(&self) -> u64 {
        self.busy_epoch.load(Ordering::SeqCst)
    }

    fn record(&self, reason: InterruptReason) -> u64 {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.publish(Arc::new(InterruptReport { seq, reason }));
        seq
    }

    fn publish(&self, report: Arc<InterruptReport>) {
        // The watchdog and UI can finish in the reverse order of sequence allocation.
        self.last.rcu(|last| match last {
            Some(newer) if newer.seq >= report.seq => last.clone(),
            _ => Some(Arc::clone(&report)),
        });
    }

    /// `fetch_max` prevents a late caller from overwriting a newer interrupt.
    fn fire(&self, epoch: u64) {
        self.fired_epoch.fetch_max(epoch, Ordering::SeqCst);
        self.signal();
    }

    fn want_trace(&self, epoch: u64) {
        self.trace_epoch.fetch_max(epoch, Ordering::SeqCst);
        self.signal();
    }

    fn signal(&self) {
        if let Some(signal) = self.signal.get() {
            signal();
        }
    }
}

#[must_use = "the core is busy only while the guard lives"]
#[derive(Debug)]
pub struct BusyGuard<'a> {
    state: &'a InterruptState,
}

impl BusyGuard<'_> {
    pub fn depth(&self) -> u32 {
        self.state.busy_depth.load(Ordering::SeqCst)
    }
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        if self.state.busy_depth.fetch_sub(1, Ordering::SeqCst) == 1 {
            // Clear the time before ending the epoch (see `busy`).
            self.state.busy_since_us.store(0, Ordering::SeqCst);
            self.state.busy_epoch.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_raised_as_a_busy_period_ends_never_reach_the_next() {
        let state = InterruptState::default();
        let busy = state.busy();
        // End the busy period between the caller's check and its stores.
        let seen = state.epoch();
        drop(busy);
        state.fire(seen);
        state.want_trace(seen);
        assert!(!state.fired());

        let next = state.busy();
        assert!(!state.fired(), "a late C-g does not hit the next batch's Lua");
        assert!(!state.take_trace_request());
        assert!(state.on_quit_key().is_some());
        assert!(state.fired(), "an interrupt of the current period still fires");
        state.fire(seen);
        assert!(state.fired(), "a late, older interrupt never overwrites it");
        drop(next);
        assert!(!state.fired());
    }
}
