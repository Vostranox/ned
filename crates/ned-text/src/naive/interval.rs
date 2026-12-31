// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ops::Range;

use ned_base::Pos;
use slotmap::SlotMap;

use super::anchor::assoc;
use crate::anchor::Gravity;
use crate::change::ChangeSet;
use crate::interval::{IKey, Keep};

pub use crate::interval::bulk::BULK_GRAVITY;

#[derive(Clone, Debug)]
pub struct Intervals<T> {
    slots: SlotMap<IKey, Interval<T>>,
    next_seq: u64,
}

#[derive(Clone, Debug)]
struct Interval<T> {
    range: Range<Pos>,
    gravity: (Gravity, Gravity),
    /// Insertion order, the last tie-breaker of every ordering.
    seq: u64,
    value: T,
}

impl<T> Default for Intervals<T> {
    fn default() -> Self {
        Self {
            slots: SlotMap::with_key(),
            next_seq: 0,
        }
    }
}

impl<T> Intervals<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, r: Range<Pos>, g: (Gravity, Gravity), v: T) -> IKey {
        let range = r.start..r.end.max(r.start);
        let seq = self.next_seq;
        self.next_seq += 1;
        self.slots.insert(Interval {
            range,
            gravity: g,
            seq,
            value: v,
        })
    }

    pub fn remove(&mut self, k: IKey) -> Option<(Range<Pos>, T)> {
        self.slots.remove(k).map(|i| (i.range, i.value))
    }

    pub fn get(&self, k: IKey) -> Option<(Range<Pos>, &T)> {
        self.slots.get(k).map(|i| (i.range.clone(), &i.value))
    }

    pub fn overlapping(&self, r: Range<Pos>) -> Vec<IKey> {
        let mut found: Vec<(IKey, &Interval<T>)> = self
            .slots
            .iter()
            .filter(|(_, i)| overlaps(&i.range, &r))
            .collect();
        found.sort_by_key(|(_, i)| order(i));
        found.into_iter().map(|(k, _)| k).collect()
    }

    pub fn next_start_after(&self, p: Pos) -> Option<IKey> {
        self.slots
            .iter()
            .filter(|(_, i)| i.range.start > p)
            .min_by_key(|(_, i)| order(i))
            .map(|(k, _)| k)
    }

    pub fn bulk_replace(&mut self, within: Option<Range<Pos>>, items: Vec<(Range<Pos>, T)>) -> Vec<T> {
        let doomed: Vec<IKey> = match &within {
            None => self.overlapping_all(),
            Some(w) => {
                let mut keys: Vec<(IKey, &Interval<T>)> = self
                    .slots
                    .iter()
                    .filter(|(_, i)| w.start <= i.range.start && i.range.end <= w.end)
                    .collect();
                keys.sort_by_key(|(_, i)| order(i));
                keys.into_iter().map(|(k, _)| k).collect()
            }
        };
        let removed = doomed
            .into_iter()
            .filter_map(|k| self.slots.remove(k).map(|i| i.value))
            .collect();
        for (range, value) in items {
            self.insert(range, BULK_GRAVITY, value);
        }
        removed
    }

    pub fn apply(&mut self, cs: &ChangeSet, mut emptied: impl FnMut(IKey, &T) -> Keep) {
        if cs.is_empty() {
            return;
        }
        let mut doomed = Vec::new();
        for (key, interval) in &mut self.slots {
            let was_empty = interval.range.is_empty();
            let end = cs.map(interval.range.end, assoc(interval.gravity.1));
            let start = cs.map(interval.range.start, assoc(interval.gravity.0)).min(end);
            interval.range = start..end;
            if !was_empty && start == end && emptied(key, &interval.value) == Keep::Remove {
                doomed.push(key);
            }
        }
        for key in doomed {
            self.slots.remove(key);
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    fn overlapping_all(&self) -> Vec<IKey> {
        let mut all: Vec<(IKey, &Interval<T>)> = self.slots.iter().collect();
        all.sort_by_key(|(_, i)| order(i));
        all.into_iter().map(|(k, _)| k).collect()
    }
}

pub fn overlaps(i: &Range<Pos>, q: &Range<Pos>) -> bool {
    match (i.is_empty(), q.is_empty()) {
        (true, true) => i.start == q.start,
        (true, false) => q.start <= i.start && i.start < q.end,
        (false, true) => i.start <= q.start && q.start < i.end,
        (false, false) => i.start < q.end && q.start < i.end,
    }
}

fn order<T>(i: &Interval<T>) -> (Pos, Pos, u64) {
    (i.range.start, i.range.end, i.seq)
}
