// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ops::Range;

use ned_base::Pos;

use super::node::Tree;
use super::{Held, IKey, IntervalTree, length_class};
use crate::anchor::Gravity;

pub const BULK_GRAVITY: (Gravity, Gravity) = (Gravity::Right, Gravity::Left);

/// Rebuild when the swap touches at least `1 / REBUILD_SHARE` of the tree.
pub(crate) const REBUILD_SHARE: usize = 8;

impl<T> IntervalTree<T> {
    /// Replaces every interval inside `within` (all when `None`) by `items`, returning the removed values
    /// by start, then end, then insertion. Text inserted at either end of a new interval stays outside it.
    pub fn bulk_replace(&mut self, within: Option<Range<Pos>>, items: Vec<(Range<Pos>, T)>) -> Vec<T> {
        let mut doomed = self.inside(within.as_ref());
        self.sort(&mut doomed);
        let doomed = doomed.into_iter().map(|(key, _)| key).collect();
        let items = items
            .into_iter()
            .map(|(range, value)| (range, BULK_GRAVITY, value))
            .collect();
        self.swap(doomed, items).0
    }

    /// Returns values in key order, skipping stale keys.
    pub fn remove_many(&mut self, keys: Vec<IKey>) -> Vec<T> {
        self.swap(keys, Vec::new()).0
    }

    pub(crate) fn keys_inside(&self, within: Option<&Range<Pos>>) -> Vec<IKey> {
        self.inside(within).into_iter().map(|(key, _)| key).collect()
    }

    /// Both results preserve input order, even when rebuilding in start order.
    pub(crate) fn swap(
        &mut self,
        doomed: Vec<IKey>,
        items: Vec<(Range<Pos>, (Gravity, Gravity), T)>,
    ) -> (Vec<T>, Vec<IKey>) {
        if (doomed.len() + items.len()) * REBUILD_SHARE < self.len() {
            let removed = doomed
                .into_iter()
                .filter_map(|key| self.remove(key).map(|(_, value)| value))
                .collect();
            let keys = items
                .into_iter()
                .map(|(range, gravity, value)| self.insert(range, gravity, value))
                .collect();
            return (removed, keys);
        }
        let removed = doomed
            .into_iter()
            .filter_map(|key| self.slots.remove(key).map(|slot| slot.value))
            .collect();
        let mut keys = Vec::with_capacity(items.len());
        let mut added: Vec<(Range<Pos>, Held)> = Vec::with_capacity(items.len());
        for (r, gravity, value) in items {
            let range = r.start..r.end.max(r.start);
            let key = self.new_slot(&range, gravity, value);
            keys.push(key);
            added.push((range, Held { key, end: gravity.1 }));
        }
        // Stable: intervals with one start stay in insertion order.
        added.sort_by_key(|(range, _)| range.start);
        let long = added.iter().any(|(range, _)| length_class(range) == 1);
        for class in [0, 1] {
            if self.pair(class).is_none() && !(class == 1 && long) {
                continue;
            }
            for side in [Gravity::Left, Gravity::Right] {
                let drained = self.pair_mut(class).tree_mut(side).drain();
                let kept: Vec<_> = drained
                    .into_iter()
                    .filter(|(_, held)| self.slots.contains_key(held.key))
                    .collect();
                let new = added
                    .iter()
                    .filter(|(_, held)| {
                        self.slots
                            .get(held.key)
                            .is_some_and(|slot| slot.class == class && slot.side == side)
                    })
                    .cloned();
                let merged = merge(kept, new).map(|(range, held)| (range.start, range.len(), held));
                *self.pair_mut(class).tree_mut(side) = Tree::from_sorted(side, true, merged);
                self.sync_moves(class, side);
            }
        }
        (removed, keys)
    }

    fn inside(&self, within: Option<&Range<Pos>>) -> Vec<(IKey, Range<Pos>)> {
        let mut found = Vec::new();
        for tree in self.trees() {
            match within {
                None => found.extend(tree.iter().map(|(range, _, held)| (held.key, range))),
                Some(w) => found.extend(
                    tree.iter_from(w.start)
                        .take_while(|(range, _, _)| range.start <= w.end)
                        .filter(|(range, _, _)| range.end <= w.end)
                        .map(|(range, _, held)| (held.key, range)),
                ),
            }
        }
        found
    }
}

/// The entries of `old` and `new` (both sorted by start) by start, `old` first among equal starts.
pub(crate) fn merge<K>(
    old: Vec<(Range<Pos>, K)>,
    new: impl Iterator<Item = (Range<Pos>, K)>,
) -> impl Iterator<Item = (Range<Pos>, K)> {
    let mut old = old.into_iter().peekable();
    let mut new = new.peekable();
    std::iter::from_fn(move || match (old.peek(), new.peek()) {
        (Some((a, _)), Some((b, _))) if b.start < a.start => new.next(),
        (Some(_), _) => old.next(),
        (None, _) => new.next(),
    })
}
