// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The UI paces background snapshots. Input wakes it on every batch so keys never
//! wait for a background frame. Defer drops to `ned-reaper` when available because
//! a replaced snapshot can hold the last reference to a large rope.

use std::cell::RefCell;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use arc_swap::ArcSwap;
use ned_base::defer_drop;

use crate::InterruptKeys;
use crate::snapshot::{Snapshot, Urgency};

pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Runs on the UI thread as each take returns.
pub type TakeTap = Box<dyn Fn(&Snapshot) + Send>;

struct Shared {
    slot: ArcSwap<Snapshot>,
    /// A startup unit can change these and then stall before the next snapshot.
    interrupt_keys: Arc<ArcSwap<InterruptKeys>>,
    pending: AtomicBool,
    /// A background build was skipped while `pending`; the UI's next take asks for it.
    wanted: AtomicBool,
    published: AtomicU64,
    wake_ui: Wake,
    repaint: Wake,
}

/// `wake_ui` signals a new snapshot. `repaint` wakes the core to build one it skipped.
pub fn publish_channel(initial: Snapshot, wake_ui: Wake, repaint: Wake) -> (Publisher, Subscriber) {
    let shared = Arc::new(Shared {
        interrupt_keys: Arc::new(ArcSwap::from_pointee(InterruptKeys::default())),
        slot: ArcSwap::from_pointee(initial),
        pending: AtomicBool::new(false),
        wanted: AtomicBool::new(false),
        published: AtomicU64::new(0),
        wake_ui,
        repaint,
    });
    let subscriber = Subscriber {
        shared: Arc::clone(&shared),
        shown: RefCell::new([None, None]),
        tap: None,
    };
    (Publisher(shared), subscriber)
}

#[derive(Clone)]
pub struct Publisher(Arc<Shared>);

impl fmt::Debug for Publisher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Publisher")
            .field("published", &self.published())
            .field("pending", &self.0.pending.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl Publisher {
    /// Skip animation steps while the UI is behind without requesting a catch-up build.
    pub fn for_animation(&self) -> Option<Snapshot> {
        (!self.0.pending.load(Ordering::SeqCst)).then(|| (**self.0.slot.load()).clone())
    }

    /// The input gate writes this cell as soon as an option change takes effect.
    pub fn interrupt_keys(&self) -> Arc<ArcSwap<InterruptKeys>> {
        Arc::clone(&self.0.interrupt_keys)
    }

    pub fn should_build(&self, u: Urgency) -> bool {
        let shared = &*self.0;
        if u == Urgency::Input || !shared.pending.load(Ordering::SeqCst) {
            return true;
        }
        shared.wanted.store(true, Ordering::SeqCst);
        // The UI may have taken between the first check and the store and missed `wanted`: then build now,
        // unless the UI's take already claimed the request (it will wake the core instead).
        !shared.pending.load(Ordering::SeqCst) && shared.wanted.swap(false, Ordering::SeqCst)
    }

    pub fn publish(&self, s: Snapshot) {
        if !self.swap_in(s) {
            (self.0.wake_ui)();
        }
    }

    pub fn publish_input(&self, s: Snapshot) {
        self.swap_in(s);
        (self.0.wake_ui)();
    }

    /// Returns whether the previous snapshot was still pending.
    fn swap_in(&self, s: Snapshot) -> bool {
        let shared = &*self.0;
        defer_drop(shared.slot.swap(Arc::new(s)));
        shared.published.fetch_add(1, Ordering::SeqCst);
        shared.pending.swap(true, Ordering::SeqCst)
    }

    pub fn published(&self) -> u64 {
        self.0.published.load(Ordering::SeqCst)
    }
}

/// Keep the last two snapshots so the UI never drops the last reference when
/// replacing its own snapshot. The next take hands it to `ned-reaper`.
pub struct Subscriber {
    shared: Arc<Shared>,
    shown: RefCell<[Option<Arc<Snapshot>>; 2]>,
    tap: Option<TakeTap>,
}

impl fmt::Debug for Subscriber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscriber")
            .field("pending", &self.pending())
            .field("tapped", &self.tap.is_some())
            .finish_non_exhaustive()
    }
}

impl Subscriber {
    pub fn interrupt_keys(&self) -> Arc<InterruptKeys> {
        self.shared.interrupt_keys.load_full()
    }

    pub fn tapped(mut self, tap: TakeTap) -> Subscriber {
        self.tap = Some(tap);
        self
    }

    pub fn pending(&self) -> bool {
        self.shared.pending.load(Ordering::SeqCst)
    }

    pub fn take(&self) -> Arc<Snapshot> {
        let shared = &*self.shared;
        shared.pending.store(false, Ordering::SeqCst);
        if shared.wanted.swap(false, Ordering::SeqCst) {
            (shared.repaint)();
        }
        let latest = shared.slot.load_full();
        let mut shown = self.shown.borrow_mut();
        let previous = shown[0].replace(Arc::clone(&latest));
        let oldest = std::mem::replace(&mut shown[1], previous);
        drop(shown);
        if let Some(oldest) = oldest {
            defer_drop(oldest);
        }
        if let Some(tap) = &self.tap {
            tap(&latest);
        }
        latest
    }
}

#[cfg(test)]
mod tests {
    use ned_base::InputSeq;

    use super::*;

    #[test]
    fn input_snapshots_wake_the_ui_though_it_has_not_taken_the_last_one() {
        let wakes = Arc::new(AtomicU64::new(0));
        let woke = Arc::clone(&wakes);
        let wake: Wake = Arc::new(move || {
            woke.fetch_add(1, Ordering::SeqCst);
        });
        let (publisher, subscriber) = publish_channel(Snapshot::default(), wake, Arc::new(|| {}));
        let snapshot = |seq| Snapshot {
            input_seq: InputSeq(seq),
            ..Snapshot::default()
        };
        publisher.publish(snapshot(0));
        publisher.publish(snapshot(0));
        assert_eq!(wakes.load(Ordering::SeqCst), 1, "background: one wake per pickup");
        publisher.publish_input(snapshot(1));
        publisher.publish_input(snapshot(2));
        assert_eq!(wakes.load(Ordering::SeqCst), 3, "a wake for each input snapshot");
        assert!(subscriber.pending());
        assert_eq!(subscriber.take().input_seq, InputSeq(2), "the newest is taken");
        publisher.publish(snapshot(2));
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            4,
            "the pickup re-arms the background wake"
        );
    }
}
