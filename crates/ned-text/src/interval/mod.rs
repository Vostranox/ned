// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Half-open intervals with per-end gravity. Each pair of trees separates starts that move
//! on insertion from those that stay put, so edits preserve order within each tree.

pub mod bulk;
pub mod iter;
pub(crate) mod node;

use std::ops::Range;

use ned_base::Pos;
use slotmap::SlotMap;
use smallvec::SmallVec;

pub use self::iter::Overlapping;
use self::node::{Fate, Hooks, NodeId, Tree};
use crate::anchor::Gravity;
use crate::change::{Assoc, ChangeSet};

slotmap::new_key_type! {
    pub struct IKey;
}

/// What happens to an interval that an edit emptied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Keep {
    Keep,
    Remove,
}

#[derive(Clone, Debug)]
pub(crate) struct Sides<P> {
    staying: Tree<P>,
    moving: Tree<P>,
}

pub(crate) trait Owner<P>: Hooks<P> {
    fn side(&self, payload: &P, range: &Range<Pos>) -> Gravity;

    /// Report leaf changes when tracking moves, and always report reinserted entries.
    fn moved(&mut self, payload: &P, side: Gravity, leaf: NodeId);

    fn removed(&mut self, payload: P);
}

impl<P: Clone> Sides<P> {
    pub(crate) fn new(track_moves: bool) -> Self {
        Self {
            staying: Tree::new(Gravity::Left, track_moves),
            moving: Tree::new(Gravity::Right, track_moves),
        }
    }

    pub(crate) fn tree(&self, side: Gravity) -> &Tree<P> {
        match side {
            Gravity::Left => &self.staying,
            Gravity::Right => &self.moving,
        }
    }

    pub(crate) fn tree_mut(&mut self, side: Gravity) -> &mut Tree<P> {
        match side {
            Gravity::Left => &mut self.staying,
            Gravity::Right => &mut self.moving,
        }
    }

    pub(crate) fn reserve(&mut self, additional: usize) {
        self.staying.reserve(additional);
        self.moving.reserve(additional);
    }

    pub(crate) fn trees(&self) -> [&Tree<P>; 2] {
        [&self.staying, &self.moving]
    }

    pub(crate) fn len(&self) -> usize {
        self.staying.len() + self.moving.len()
    }

    /// Reinsert displaced entries only after editing both trees so no entry sees an edit twice.
    pub(crate) fn apply(&mut self, cs: &ChangeSet, owner: &mut impl Owner<P>) {
        if self.len() == 0 {
            return;
        }
        // On a large reload, mapping each entry once avoids repeated tree walks.
        if cs.edits().len() > self.len().max(FEW_EDITS) {
            self.map_each(cs, owner);
            return;
        }
        node::for_each_edit(cs, |at| {
            let mut displaced: SmallVec<[(P, Range<Pos>); 2]> = SmallVec::new();
            for side in SIDES {
                let tree = self.tree_mut(side);
                for taken in tree.edit(at, owner) {
                    if taken.removed {
                        owner.removed(taken.payload);
                    } else {
                        displaced.push((taken.payload, taken.range));
                    }
                }
                report_moves(tree, side, owner);
            }
            for (payload, range) in displaced {
                let side = owner.side(&payload, &range);
                let tree = self.tree_mut(side);
                let leaf = tree.insert(range.start, range.len(), payload.clone());
                owner.moved(&payload, side, leaf);
                report_moves(tree, side, owner);
            }
        });
    }

    fn map_each(&mut self, cs: &ChangeSet, owner: &mut impl Owner<P>) {
        let mut kept: [Vec<(Range<Pos>, P)>; 2] = [Vec::new(), Vec::new()];
        // Entries the change emptied with a staying end leave the moving tree.
        let mut displaced = Vec::new();
        for (side, kept) in SIDES.into_iter().zip(&mut kept) {
            for (old, payload) in self.tree_mut(side).drain() {
                let end = cs.map(old.end, assoc(owner.end_gravity(&payload, side)));
                let new = cs.map(old.start, assoc(side)).min(end)..end;
                let edit = cs
                    .edits()
                    .get(cs.edits().partition_point(|e| e.at.end <= old.start))
                    .map_or(old.start..old.start, |e| e.at.clone());
                if owner.fate(&payload, old, new.clone(), &edit) == Fate::Remove {
                    owner.removed(payload);
                } else if owner.side(&payload, &new) == side {
                    kept.push((new, payload));
                } else {
                    displaced.push((owner.side(&payload, &new), new, payload));
                }
            }
        }
        for (side, kept) in SIDES.into_iter().zip(kept) {
            let joining = displaced
                .iter()
                .filter(|(to, ..)| *to == side)
                .map(|(_, range, payload)| (range.clone(), payload.clone()));
            let entries =
                bulk::merge(kept, joining).map(|(range, payload)| (range.start, range.len(), payload));
            let tree = self.tree_mut(side);
            tree.refill(entries);
            report_moves(tree, side, owner);
        }
    }
}

const SIDES: [Gravity; 2] = [Gravity::Left, Gravity::Right];

/// Avoid rebuilding small trees on every keystroke with multiple cursors.
const FEW_EDITS: usize = 64;

fn assoc(g: Gravity) -> Assoc {
    match g {
        Gravity::Left => Assoc::Before,
        Gravity::Right => Assoc::After,
    }
}

fn report_moves<P: Clone>(tree: &mut Tree<P>, side: Gravity, owner: &mut impl Owner<P>) {
    for (payload, leaf) in tree.take_moves() {
        owner.moved(&payload, side, leaf);
    }
}

/// Positions and lengths saturate at 32 bits.
#[derive(Clone, Debug)]
pub struct IntervalTree<T> {
    short: Sides<Held>,
    /// Long intervals span many edits. Group them at insertion so moving their ends
    /// refreshes fewer leaves.
    long: Option<Box<Sides<Held>>>,
    slots: SlotMap<IKey, Slot<T>>,
    next_seq: u64,
}

const LONG: usize = 4096;

pub(crate) fn length_class(r: &Range<Pos>) -> usize {
    usize::from(r.len() > LONG)
}

/// Keep end gravity with the entry to avoid a slot lookup on every edit that moves the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) key: IKey,
    pub(crate) end: Gravity,
}

#[derive(Clone, Debug)]
struct Slot<T> {
    class: usize,
    side: Gravity,
    leaf: NodeId,
    gravity: (Gravity, Gravity),
    seq: u64,
    value: T,
}

impl<T> Default for IntervalTree<T> {
    fn default() -> Self {
        Self {
            short: Sides::new(true),
            long: None,
            slots: SlotMap::with_key(),
            next_seq: 0,
        }
    }
}

/// An empty interval with a stationary end must stay put so its start cannot pass its end.
pub(crate) fn side(r: &Range<Pos>, g: (Gravity, Gravity)) -> Gravity {
    match g {
        (Gravity::Right, Gravity::Left) if r.is_empty() => Gravity::Left,
        (start, _) => start,
    }
}

impl<T> IntervalTree<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// An inverted range becomes an empty interval at its start.
    pub fn insert(&mut self, r: Range<Pos>, g: (Gravity, Gravity), v: T) -> IKey {
        let range = r.start..r.end.max(r.start);
        let key = self.new_slot(&range, g, v);
        self.place(key, range);
        key
    }

    pub fn reserve(&mut self, additional: usize) {
        self.slots.reserve(additional);
        self.short.reserve(additional);
    }

    pub fn remove(&mut self, k: IKey) -> Option<(Range<Pos>, T)> {
        let slot = self.slots.get(k)?;
        let (class, side) = (slot.class, slot.side);
        let loc = self
            .pair(class)?
            .tree(side)
            .find(slot.leaf, |held| held.key == k)?;
        let (range, _) = self.pair_mut(class).tree_mut(side).remove(loc);
        self.sync_moves(class, side);
        self.slots.remove(k).map(|slot| (range, slot.value))
    }

    pub fn get(&self, k: IKey) -> Option<(Range<Pos>, &T)> {
        let slot = self.slots.get(k)?;
        let tree = self.pair(slot.class)?.tree(slot.side);
        let loc = tree.find(slot.leaf, |held| held.key == k)?;
        Some((tree.range(loc), &slot.value))
    }

    /// The intervals overlapping `r` (empty intervals at a position inside `r` count), by start, then end,
    /// then insertion. An empty `r` finds the intervals containing its position and empty ones at it.
    pub fn overlapping(&self, r: Range<Pos>) -> Overlapping<'_, T> {
        let mut found = Vec::new();
        for tree in self.trees() {
            tree.overlapping(&r, |range, _, held| found.push((held.key, range)));
        }
        self.sort(&mut found);
        Overlapping::new(&self.slots, found)
    }

    /// Unlike [`IntervalTree::overlapping`], visits matches in no particular order.
    pub(crate) fn for_each_overlapping<'a>(&'a self, r: &Range<Pos>, mut f: impl FnMut(Range<Pos>, &'a T)) {
        for tree in self.trees() {
            tree.overlapping(r, |range, _, held| {
                if let Some(slot) = self.slots.get(held.key) {
                    f(range, &slot.value);
                }
            });
        }
    }

    pub fn next_start_after(&self, p: Pos) -> Option<(IKey, Range<Pos>, &T)> {
        let start = self
            .trees()
            .filter_map(|tree| tree.first_after(p).map(|(range, _)| range.start))
            .min()?;
        let mut ties = Vec::new();
        for tree in self.trees() {
            ties.extend(
                tree.iter_from(start)
                    .take_while(|(range, _, _)| range.start == start)
                    .map(|(range, _, held)| (held.key, range)),
            );
        }
        self.sort(&mut ties);
        let (key, range) = ties.into_iter().next()?;
        self.slots.get(key).map(|slot| (key, range, &slot.value))
    }

    /// `emptied` skips intervals that were already empty before the edit.
    pub fn apply(&mut self, cs: &ChangeSet, emptied: impl FnMut(IKey, &T) -> Keep) {
        let mut owner = SlotOwner {
            slots: &mut self.slots,
            emptied,
        };
        self.short.apply(cs, &mut owner);
        if let Some(long) = &mut self.long {
            long.apply(cs, &mut owner);
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub(crate) fn trees(&self) -> impl Iterator<Item = &Tree<Held>> {
        self.short
            .trees()
            .into_iter()
            .chain(self.long.iter().flat_map(|long| long.trees()))
    }

    pub(crate) fn pair(&self, class: usize) -> Option<&Sides<Held>> {
        if class == 0 {
            Some(&self.short)
        } else {
            self.long.as_deref()
        }
    }

    pub(crate) fn pair_mut(&mut self, class: usize) -> &mut Sides<Held> {
        if class == 0 {
            &mut self.short
        } else {
            self.long.get_or_insert_with(|| Box::new(Sides::new(true)))
        }
    }

    fn new_slot(&mut self, range: &Range<Pos>, g: (Gravity, Gravity), v: T) -> IKey {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.slots.insert(Slot {
            class: length_class(range),
            side: side(range, g),
            leaf: 0,
            gravity: g,
            seq,
            value: v,
        })
    }

    fn place(&mut self, key: IKey, range: Range<Pos>) {
        let Some(slot) = self.slots.get_mut(key) else {
            return;
        };
        let (class, side) = (length_class(&range), side(&range, slot.gravity));
        slot.class = class;
        slot.side = side;
        let held = Held {
            key,
            end: slot.gravity.1,
        };
        let leaf = self
            .pair_mut(class)
            .tree_mut(side)
            .insert(range.start, range.len(), held);
        if let Some(slot) = self.slots.get_mut(key) {
            slot.leaf = leaf;
        }
        self.sync_moves(class, side);
    }

    fn sync_moves(&mut self, class: usize, side: Gravity) {
        let moves = self.pair_mut(class).tree_mut(side).take_moves();
        for (held, leaf) in moves {
            if let Some(slot) = self.slots.get_mut(held.key) {
                slot.leaf = leaf;
            }
        }
    }

    fn sort(&self, found: &mut [(IKey, Range<Pos>)]) {
        let seq = |key: IKey| self.slots.get(key).map_or(u64::MAX, |slot| slot.seq);
        found.sort_by_cached_key(|(key, range)| (range.start, range.end, seq(*key)));
    }
}

struct SlotOwner<'a, T, F> {
    slots: &'a mut SlotMap<IKey, Slot<T>>,
    emptied: F,
}

impl<T, F: FnMut(IKey, &T) -> Keep> Hooks<Held> for SlotOwner<'_, T, F> {
    fn end_gravity(&self, held: &Held, _: Gravity) -> Gravity {
        held.end
    }

    /// A shift alone cannot empty an interval, so it needs no call to `emptied`.
    fn shift_at_end(&self) -> bool {
        true
    }

    fn fate(&mut self, held: &Held, old: Range<Pos>, new: Range<Pos>, _: &Range<Pos>) -> Fate {
        if old.is_empty() || !new.is_empty() {
            return Fate::Keep;
        }
        match self.slots.get(held.key) {
            Some(slot) if (self.emptied)(held.key, &slot.value) == Keep::Remove => Fate::Remove,
            _ => Fate::Keep,
        }
    }
}

impl<T, F: FnMut(IKey, &T) -> Keep> Owner<Held> for SlotOwner<'_, T, F> {
    fn side(&self, held: &Held, range: &Range<Pos>) -> Gravity {
        self.slots
            .get(held.key)
            .map_or(Gravity::Left, |slot| side(range, slot.gravity))
    }

    fn moved(&mut self, held: &Held, side: Gravity, leaf: NodeId) {
        if let Some(slot) = self.slots.get_mut(held.key) {
            slot.side = side;
            slot.leaf = leaf;
        }
    }

    fn removed(&mut self, held: Held) {
        self.slots.remove(held.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(ranges: &[Range<Pos>]) -> (IntervalTree<usize>, Vec<IKey>) {
        let mut tree = IntervalTree::new();
        let keys = ranges
            .iter()
            .enumerate()
            .map(|(i, r)| tree.insert(r.clone(), (Gravity::Left, Gravity::Right), i))
            .collect();
        (tree, keys)
    }

    #[test]
    fn an_emptied_interval_whose_end_stays_stops_moving_with_its_start() {
        let mut tree = IntervalTree::new();
        let key = tree.insert(2..5, (Gravity::Right, Gravity::Left), ());
        let mut b = ChangeSet::builder(10);
        b.replace(1..6, "abc");
        tree.apply(&b.build(), |_, _| Keep::Keep);
        assert_eq!(tree.get(key).map(|(r, _)| r), Some(1..1));
        let mut b = ChangeSet::builder(8);
        b.insert(1, "zz");
        tree.apply(&b.build(), |_, _| Keep::Keep);
        assert_eq!(
            tree.get(key).map(|(r, _)| r),
            Some(1..1),
            "its start cannot pass its end"
        );
        assert_eq!(tree.remove(key).map(|(r, ())| r), Some(1..1));
        assert!(tree.is_empty());
    }

    #[test]
    fn a_change_that_grows_late_and_shrinks_early_keeps_the_last_interval_near_4_gib() {
        let max = u32::MAX as usize;
        if usize::BITS <= u32::BITS {
            return;
        }
        let mut tree = IntervalTree::new();
        tree.insert(4..5, (Gravity::Right, Gravity::Left), 0);
        let last = tree.insert(max - 1..max, (Gravity::Right, Gravity::Left), 1);
        let mut b = ChangeSet::builder(max);
        b.delete(0..2);
        b.replace(4..5, "abc");
        tree.apply(&b.build(), |_, _| Keep::Remove);
        assert_eq!(tree.len(), 1);
        assert_eq!(tree.get(last).map(|(r, _)| r), Some(max - 1..max));
    }

    #[test]
    fn removing_an_interval_saturates_the_new_gap() {
        let max = u32::MAX as usize;
        let Some(far) = max.checked_add(1) else {
            return;
        };
        let (mut tree, keys) = tree(&[1..1, far..far]);
        assert_eq!(tree.get(keys[1]).unwrap().0, far..far);
        tree.remove(keys[0]);
        assert_eq!(tree.get(keys[1]).unwrap().0, max..max);
    }

    #[test]
    fn keys_stay_valid_across_splits_and_compaction() {
        let mut tree = IntervalTree::new();
        let keys: Vec<IKey> = (0..3000)
            .map(|i| tree.insert(i * 3..i * 3 + 2, (Gravity::Right, Gravity::Left), i))
            .collect();
        for (i, &key) in keys.iter().enumerate().filter(|(i, _)| i % 5 != 0) {
            assert_eq!(tree.remove(key).map(|(r, v)| (r.start, v)), Some((i * 3, i)));
        }
        let mut b = ChangeSet::builder(9000);
        b.insert(0, "x");
        tree.apply(&b.build(), |_, _| Keep::Keep);
        for (i, &key) in keys.iter().enumerate().filter(|(i, _)| i % 5 == 0) {
            assert_eq!(tree.get(key).map(|(r, _)| r), Some(i * 3 + 1..i * 3 + 3));
        }
    }
}
