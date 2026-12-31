// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The last [`ScriptRef`] clone queues one release from whichever thread drops it.
//! Reusing a slot changes its generation so stale lookups and releases can't reach the new value.

use std::fmt;
use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender, unbounded};

#[derive(Clone)]
pub struct ScriptRef(Arc<ScriptSlot>);

struct ScriptSlot {
    id: u32,
    generation: u32,
    release: Sender<(u32, u32)>,
}

impl Drop for ScriptSlot {
    fn drop(&mut self) {
        // After engine shutdown there's no table left to release from.
        let _ = self.release.send((self.id, self.generation));
    }
}

impl ScriptRef {
    pub fn id(&self) -> u32 {
        self.0.id
    }

    pub fn generation(&self) -> u32 {
        self.0.generation
    }

    pub fn same(&self, other: &ScriptRef) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl fmt::Debug for ScriptRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ScriptRef({}v{})", self.0.id, self.0.generation)
    }
}

/// Handles can travel between threads. The engine releases their values on the core thread.
pub struct ScriptSlots<V> {
    slots: Vec<Slot<V>>,
    free: Vec<u32>,
    live: usize,
    release_tx: Sender<(u32, u32)>,
    release_rx: Receiver<(u32, u32)>,
}

struct Slot<V> {
    generation: u32,
    value: Option<V>,
}

impl<V> fmt::Debug for ScriptSlots<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptSlots")
            .field("live", &self.live)
            .field("slots", &self.slots.len())
            .finish_non_exhaustive()
    }
}

impl<V> Default for ScriptSlots<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> ScriptSlots<V> {
    pub fn new() -> Self {
        let (release_tx, release_rx) = unbounded();
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            live: 0,
            release_tx,
            release_rx,
        }
    }

    /// Panics if the next slot index exceeds `u32::MAX`.
    pub fn insert(&mut self, value: V) -> ScriptRef {
        let (id, generation) = match self.free.pop() {
            Some(id) => {
                let slot = &mut self.slots[id as usize];
                slot.generation = slot.generation.wrapping_add(1);
                slot.value = Some(value);
                (id, slot.generation)
            }
            None => {
                #[expect(
                    clippy::expect_used,
                    reason = "slots are reused, so the table holds at most the live script values, far fewer than 2^32"
                )]
                let id = u32::try_from(self.slots.len()).expect("fewer than 2^32 live script values");
                self.slots.push(Slot {
                    generation: 0,
                    value: Some(value),
                });
                (id, 0)
            }
        };
        self.live += 1;
        ScriptRef(Arc::new(ScriptSlot {
            id,
            generation,
            release: self.release_tx.clone(),
        }))
    }

    /// Reject handles issued by other tables.
    pub fn get(&self, r: &ScriptRef) -> Option<&V> {
        if !self.release_tx.same_channel(&r.0.release) {
            return None;
        }
        self.get_slot(r.id(), r.generation())
    }

    pub fn get_slot(&self, id: u32, generation: u32) -> Option<&V> {
        let slot = self.slots.get(id as usize)?;
        if slot.generation == generation {
            slot.value.as_ref()
        } else {
            None
        }
    }

    pub fn collect_released(&mut self, mut release: impl FnMut(V)) -> usize {
        let mut freed = 0;
        while let Ok((id, generation)) = self.release_rx.try_recv() {
            let Some(slot) = self.slots.get_mut(id as usize) else {
                continue;
            };
            if slot.generation != generation {
                continue;
            }
            if let Some(value) = slot.value.take() {
                self.free.push(id);
                self.live -= 1;
                freed += 1;
                release(value);
            }
        }
        freed
    }

    /// Released slots count until collected.
    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn the_last_clone_releases_exactly_once_from_any_thread() {
        let mut slots = ScriptSlots::new();
        let handle = slots.insert(String::from("hook"));
        let clones: Vec<ScriptRef> = (0..16).map(|_| handle.clone()).collect();
        drop(handle);
        let threads: Vec<_> = clones
            .into_iter()
            .map(|c| thread::spawn(move || drop(c)))
            .collect();
        for t in threads {
            t.join().unwrap();
        }

        assert_eq!(slots.release_rx.len(), 1);
        let mut released = Vec::new();
        assert_eq!(slots.collect_released(|v| released.push(v)), 1);
        assert_eq!(released, ["hook"]);
        assert_eq!(
            slots.collect_released(|v| released.push(v)),
            0,
            "no second release"
        );
        assert!(slots.is_empty());
    }
}
