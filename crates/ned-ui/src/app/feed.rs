// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Taking a snapshot lets the core build the next background snapshot. Take it at draw time
//! unless no window is bound or hidden windows have stopped drawing.
//! Defer the last drop because a snapshot may own the last reference to a large rope.

#[cfg(debug_assertions)]
use std::cell::Cell;
use std::ops::Deref;
use std::sync::Arc;

use ned_base::{InputSeq, defer_drop};
use ned_display::{Snapshot, Subscriber};

#[cfg(debug_assertions)]
thread_local! {
    static INLINE_DROPS: Cell<u64> = const { Cell::new(0) };
}

pub(crate) fn retire<T: Send + Sync + 'static>(value: Arc<T>) {
    defer_drop(value);
}

/// Counts last references found by `Taken`, even when their drop was deferred.
#[cfg(debug_assertions)]
pub(crate) fn inline_drops() -> u64 {
    INLINE_DROPS.with(Cell::get)
}

pub(crate) struct Taken(Option<Arc<Snapshot>>);

impl Deref for Taken {
    type Target = Snapshot;

    #[expect(
        clippy::expect_used,
        reason = "the snapshot leaves the handle only when it is dropped"
    )]
    fn deref(&self) -> &Snapshot {
        self.0.as_deref().expect("a taken snapshot until dropped")
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        let Some(snapshot) = self.0.take() else {
            return;
        };
        if Arc::strong_count(&snapshot) == 1 {
            #[cfg(debug_assertions)]
            {
                INLINE_DROPS.with(|n| n.set(n.get() + 1));
                tracing::warn!(target: "ned_ui", "the UI thread held the last reference to a snapshot; dropped on ned-reaper");
            }
            defer_drop(snapshot);
        }
    }
}

pub(crate) struct SnapshotFeed {
    subscriber: Subscriber,
    shown: Option<Arc<Snapshot>>,
    /// How many snapshots the feed took: a window that saw this count saw the one shown.
    takes: u64,
}

impl SnapshotFeed {
    pub fn new(subscriber: Subscriber) -> SnapshotFeed {
        SnapshotFeed {
            subscriber,
            shown: None,
            takes: 0,
        }
    }

    pub fn shown(&self) -> Option<&Snapshot> {
        self.shown.as_deref()
    }

    /// The active keys can change while the same frame stays on screen.
    pub fn interrupt_keys(&self) -> Arc<ned_display::InterruptKeys> {
        self.subscriber.interrupt_keys()
    }

    pub fn takes(&self) -> u64 {
        self.takes
    }

    pub fn input_seq(&self) -> InputSeq {
        self.shown.as_ref().map_or(InputSeq::ZERO, |s| s.input_seq)
    }

    pub fn published(&mut self, bound: bool) -> bool {
        !bound && self.take()
    }

    pub fn take_undrawn(&mut self) -> bool {
        self.take()
    }

    pub fn for_frame(&mut self, drawable: bool) -> Option<Taken> {
        if !drawable {
            return None;
        }
        self.take();
        self.shown.clone().map(|s| Taken(Some(s)))
    }

    fn take(&mut self) -> bool {
        if self.shown.is_some() && !self.subscriber.pending() {
            return false;
        }
        if let Some(old) = self.shown.replace(self.subscriber.take()) {
            retire(old);
        }
        self.takes += 1;
        true
    }
}

impl Drop for SnapshotFeed {
    fn drop(&mut self) {
        if let Some(shown) = self.shown.take() {
            retire(shown);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::input_feed;

    #[test]
    fn busy_keys_work_before_the_first_frame_and_while_the_same_frame_is_shown() {
        use ned_display::{InputEvent, InterruptKeys, KeyInput, parse_keys};

        let (publisher, mut feed) = input_feed();
        let mut input = crate::input::InputState::new(Default::default());
        let interrupt = ned_base::InterruptState::default();
        let _busy = interrupt.busy();
        let mut fires = |feed: &SnapshotFeed, spec: &str| {
            let key = KeyInput::spec(spec).remove(0);
            matches!(
                input.key(key, &interrupt, &feed.interrupt_keys()),
                Some(InputEvent::Key {
                    interrupt: Some(_),
                    ..
                })
            )
        };

        assert!(feed.shown().is_none());
        assert!(fires(&feed, "C-g"));
        publisher.publish(Snapshot::default());
        assert!(feed.published(false));
        let keys = parse_keys("<f7>").unwrap();
        publisher
            .interrupt_keys()
            .store(Arc::new(InterruptKeys::new(keys.keys().to_vec()).unwrap()));
        assert!(!fires(&feed, "C-g"));
        assert!(fires(&feed, "<f7>"));
        assert_eq!(feed.takes(), 1);
    }

    #[test]
    fn replaced_snapshots_are_let_go_through_the_reaper() {
        let (publisher, mut feed) = input_feed();
        let index = Arc::new(ned_display::BufferIndex::default());
        let weak = Arc::downgrade(&index);
        publisher.publish(Snapshot {
            buffers: index,
            ..Snapshot::default()
        });
        assert!(feed.for_frame(true).is_some());
        for _ in 0..3 {
            publisher.publish(Snapshot::default());
            drop(feed.for_frame(true));
        }
        ned_base::reaper::barrier();
        assert!(
            weak.upgrade().is_none(),
            "the replaced index is gone once ned-reaper drained"
        );
        #[cfg(debug_assertions)]
        assert_eq!(inline_drops(), 0, "every draw's snapshot was the feed's too");
    }
}
