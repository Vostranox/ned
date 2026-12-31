// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Anchors follow edits. Separate trees let an insertion move all right-gravity anchors
//! at one position together without splitting the group.

use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use ned_base::{AnchorId, Pos};
use slotmap::SlotMap;

use crate::change::ChangeSet;
use crate::interval::node::{Fate, Hooks, NodeId};
use crate::interval::{Owner, Sides};

/// Where an anchor goes when text is inserted exactly at it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Gravity {
    #[default]
    Left,
    Right,
}

/// Positions saturate at 32 bits.
pub struct AnchorTree {
    sides: Sides<AnchorId>,
    slots: SlotMap<AnchorId, Slot>,
    released: ReleaseQueue,
}

/// Anchors whose positions the inverse of an edit cannot recover.
#[derive(Debug, Default)]
pub struct AnchorSnapshot {
    points: Vec<(AnchorId, Pos, bool)>,
    splits: Vec<Split>,
}

/// Edits preserve tree order. These temporary anchors mark the cut after the
/// start group and, on the left, the end of the group to move back.
#[derive(Debug)]
struct Split {
    gap: Range<Pos>,
    cut: Anchor,
    last: Option<Anchor>,
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    gravity: Gravity,
    leaf: NodeId,
    collapsed: bool,
}

/// Handles and Lua finalizers can queue releases on any thread.
/// The tree drains the queue on `create`, `set` and `apply`.
#[derive(Clone, Default)]
pub struct ReleaseQueue(Arc<Released>);

#[derive(Default)]
struct Released {
    /// Set whenever `ids` may be non-empty, so draining an empty queue takes no lock.
    pending: AtomicBool,
    ids: Mutex<Vec<AnchorId>>,
}

impl ReleaseQueue {
    /// Queues `a` for release; releasing an anchor twice, or after the tree released it, does nothing.
    pub fn release(&self, a: AnchorId) {
        self.0.ids.lock().unwrap_or_else(PoisonError::into_inner).push(a);
        self.0.pending.store(true, Ordering::Release);
    }

    fn take(&self) -> Vec<AnchorId> {
        if !self.0.pending.swap(false, Ordering::Acquire) {
            return Vec::new();
        }
        std::mem::take(&mut *self.0.ids.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn peek(&self) -> Vec<AnchorId> {
        self.0.ids.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl fmt::Debug for ReleaseQueue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReleaseQueue")
            .field("pending", &self.0.pending.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// Dropping the handle queues the anchor for release.
#[derive(Debug)]
pub struct Anchor {
    id: AnchorId,
    queue: Option<ReleaseQueue>,
}

impl Anchor {
    pub fn id(&self) -> AnchorId {
        self.id
    }

    /// Gives up the handle and keeps the anchor: the caller releases it with [`AnchorTree::release`].
    pub fn into_id(mut self) -> AnchorId {
        self.queue = None;
        self.id
    }
}

impl Drop for Anchor {
    fn drop(&mut self) {
        if let Some(queue) = &self.queue {
            queue.release(self.id);
        }
    }
}

impl Default for AnchorTree {
    fn default() -> Self {
        Self {
            sides: Sides::new(true),
            slots: SlotMap::with_key(),
            released: ReleaseQueue::default(),
        }
    }
}

impl Clone for AnchorTree {
    /// Copy pending releases into a separate queue. Existing handles still release only in the original.
    fn clone(&self) -> Self {
        let released = ReleaseQueue::default();
        for id in self.released.peek() {
            released.release(id);
        }
        Self {
            sides: self.sides.clone(),
            slots: self.slots.clone(),
            released,
        }
    }
}

impl fmt::Debug for AnchorTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnchorTree")
            .field("anchors", &self.slots.len())
            .field("released", &self.released)
            .finish()
    }
}

impl AnchorTree {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create(&mut self, p: Pos, g: Gravity) -> AnchorId {
        self.drain_released();
        let id = self.slots.insert(Slot {
            gravity: g,
            leaf: 0,
            collapsed: false,
        });
        self.place(id, g, p);
        id
    }

    pub fn hold(&mut self, p: Pos, g: Gravity) -> Anchor {
        Anchor {
            id: self.create(p, g),
            queue: Some(self.released.clone()),
        }
    }

    pub fn release_queue(&self) -> ReleaseQueue {
        self.released.clone()
    }

    pub fn pos(&self, a: AnchorId) -> Option<Pos> {
        let slot = self.slots.get(a)?;
        let tree = self.sides.tree(slot.gravity);
        let loc = tree.find(slot.leaf, |&id| id == a)?;
        Some(tree.range(loc).start)
    }

    /// Whether the text around the anchor was deleted since it was created or set.
    pub fn collapsed(&self, a: AnchorId) -> bool {
        self.slots.get(a).is_some_and(|slot| slot.collapsed)
    }

    pub fn set(&mut self, a: AnchorId, p: Pos) {
        self.drain_released();
        self.move_to(a, p, false);
    }

    fn move_to(&mut self, a: AnchorId, p: Pos, collapsed: bool) {
        let Some(gravity) = self.take_entry(a) else {
            return;
        };
        if let Some(slot) = self.slots.get_mut(a) {
            slot.collapsed = collapsed;
        }
        self.place(a, gravity, p);
    }

    /// Save positions lost in a replacement. Consecutive deletions can move
    /// the same group at an edge many times. Keep one cut per group.
    pub fn capture(&mut self, cs: &ChangeSet) -> Option<AnchorSnapshot> {
        let mut saved = AnchorSnapshot::default();
        for (gravity, offset) in [(Gravity::Left, 1), (Gravity::Right, 0)] {
            let tree = self.sides.tree(gravity);
            if tree.len() == 0 {
                continue;
            }
            // On a large reload, one lookup per anchor is cheaper than one per edit.
            if cs.edits().len() > tree.len() {
                for (at, _, &id) in tree.iter() {
                    if at.start.checked_sub(offset).is_some_and(|p| cs.replaces(p)) {
                        saved.points.push((id, at.start, self.collapsed(id)));
                    }
                }
                continue;
            }
            for edit in cs.edits().iter().filter(|e| !e.at.is_empty()) {
                let gap = &edit.at;
                let tree = self.sides.tree(gravity);
                let edge = if gravity == Gravity::Left {
                    gap.end
                } else {
                    gap.start
                };
                let mut group = tree.iter_from(edge).take_while(|(at, ..)| at.start == edge);
                let first = group.next();
                let split = group.next().is_some();
                if !split && let Some((_, _, &id)) = first {
                    saved.points.push((id, edge, self.collapsed(id)));
                }
                if gap.len() > 1 {
                    for (at, _, &id) in tree
                        .iter_from(gap.start + 1)
                        .take_while(|(at, ..)| at.start < gap.end)
                    {
                        saved.points.push((id, at.start, self.collapsed(id)));
                    }
                }
                if split {
                    saved.splits.push(Split {
                        gap: gap.clone(),
                        cut: self.hold(gap.start, gravity),
                        last: (gravity == Gravity::Left).then(|| self.hold(gap.end, gravity)),
                    });
                }
            }
        }
        (!saved.points.is_empty() || !saved.splits.is_empty()).then_some(saved)
    }

    /// Restore the anchors still alive after applying the inverse text edit.
    pub fn restore(&mut self, snapshot: AnchorSnapshot) {
        self.drain_released();
        for split in snapshot.splits {
            let id = split.cut.id();
            let Some(slot) = self.slots.get(id) else { continue };
            let tree = self.sides.tree_mut(slot.gravity);
            if let Some(loc) = tree.find(slot.leaf, |&a| a == id) {
                tree.split_points(loc, split.gap.clone());
            }
            // New left anchors joined after the old end group. They stay at the start.
            if let Some(last) = split.last {
                let id = last.id();
                if let Some(loc) = self
                    .slots
                    .get(id)
                    .and_then(|slot| tree.find(slot.leaf, |&a| a == id))
                {
                    let added: Vec<_> = tree.rest_at(loc).copied().collect();
                    for a in added {
                        self.move_to(a, split.gap.start, self.collapsed(a));
                    }
                }
                self.release(last.into_id());
            }
            self.release(split.cut.into_id());
        }
        for (id, pos, collapsed) in snapshot.points {
            self.move_to(id, pos, collapsed);
        }
    }

    pub fn release(&mut self, a: AnchorId) {
        self.take_entry(a);
        self.slots.remove(a);
    }

    /// Anchors inside a replacement collapse to its start or end according to gravity.
    pub fn apply(&mut self, cs: &ChangeSet) {
        self.drain_released();
        if cs.is_empty() {
            return;
        }
        self.sides.apply(
            cs,
            &mut SlotOwner {
                slots: &mut self.slots,
            },
        );
    }

    /// The number of live anchors, including those still queued for release.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    fn drain_released(&mut self) {
        for id in self.released.take() {
            self.release(id);
        }
    }

    fn place(&mut self, a: AnchorId, g: Gravity, p: Pos) {
        let tree = self.sides.tree_mut(g);
        let leaf = tree.insert(p, 0, a);
        if let Some(slot) = self.slots.get_mut(a) {
            slot.leaf = leaf;
        }
        self.sync_moves(g);
    }

    fn take_entry(&mut self, a: AnchorId) -> Option<Gravity> {
        let slot = self.slots.get(a)?;
        let gravity = slot.gravity;
        let loc = self.sides.tree(gravity).find(slot.leaf, |&id| id == a)?;
        self.sides.tree_mut(gravity).remove(loc);
        self.sync_moves(gravity);
        Some(gravity)
    }

    fn sync_moves(&mut self, g: Gravity) {
        for (id, leaf) in self.sides.tree_mut(g).take_moves() {
            if let Some(slot) = self.slots.get_mut(id) {
                slot.leaf = leaf;
            }
        }
    }
}

struct SlotOwner<'a> {
    slots: &'a mut SlotMap<AnchorId, Slot>,
}

impl Hooks<AnchorId> for SlotOwner<'_> {
    fn end_gravity(&self, _: &AnchorId, start: Gravity) -> Gravity {
        start
    }

    fn points(&self) -> bool {
        true
    }

    fn shift_at_end(&self) -> bool {
        true
    }

    fn fate(&mut self, &id: &AnchorId, old: Range<Pos>, _: Range<Pos>, edit: &Range<Pos>) -> Fate {
        if edit.start < old.start
            && old.start < edit.end
            && let Some(slot) = self.slots.get_mut(id)
        {
            slot.collapsed = true;
        }
        Fate::Keep
    }
}

impl Owner<AnchorId> for SlotOwner<'_> {
    fn side(&self, &id: &AnchorId, _: &Range<Pos>) -> Gravity {
        self.slots.get(id).map_or(Gravity::Left, |slot| slot.gravity)
    }

    fn moved(&mut self, &id: &AnchorId, _: Gravity, leaf: NodeId) {
        if let Some(slot) = self.slots.get_mut(id) {
            slot.leaf = leaf;
        }
    }

    fn removed(&mut self, id: AnchorId) {
        self.slots.remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::change;

    #[test]
    fn touching_deletions_save_one_split_per_boundary_group() {
        const N: usize = 256;
        for side in [Gravity::Left, Gravity::Right] {
            let mut tree = AnchorTree::new();
            let ids: Vec<_> = (0..=N).map(|p| tree.create(p, side)).collect();
            let mut undo = Vec::new();
            for len in (1..=N).rev() {
                let at = if side == Gravity::Left { len - 1 } else { 0 };
                let deletion = change(len, &[(at..at + 1, "")]);
                let saved = tree.capture(&deletion).unwrap();
                assert_eq!(saved.points.len() + saved.splits.len(), 1);
                undo.push((at, saved));
                tree.apply(&deletion);
            }
            tree.release(ids[N / 2]);
            let new = tree.create(0, side);
            for (len, (at, saved)) in undo.into_iter().rev().enumerate() {
                tree.apply(&change(len, &[(at..at, "x")]));
                tree.restore(saved);
                assert_eq!(tree.pos(ids[N]), Some(len + 1));
            }
            assert_eq!(tree.pos(new), Some(if side == Gravity::Left { 0 } else { N }));
            for (i, id) in ids.into_iter().enumerate() {
                assert_eq!(tree.pos(id), (i != N / 2).then_some(i));
            }
        }
    }

    #[test]
    fn the_ends_of_a_replaced_range_do_not_collapse() {
        let mut tree = AnchorTree::new();
        let ids: Vec<AnchorId> = [2, 3, 5, 6]
            .into_iter()
            .flat_map(|p| [Gravity::Left, Gravity::Right].map(|g| (p, g)))
            .map(|(p, g)| tree.create(p, g))
            .collect();
        tree.apply(&change(10, &[(3..6, "xy")]));
        let seen: Vec<(Option<Pos>, bool)> =
            ids.iter().map(|&id| (tree.pos(id), tree.collapsed(id))).collect();
        assert_eq!(
            seen,
            [
                (Some(2), false),
                (Some(2), false),
                (Some(3), false),
                (Some(5), false),
                (Some(3), true),
                (Some(5), true),
                (Some(3), false),
                (Some(5), false),
            ],
            "the anchors at 3 and 6 stay uncollapsed; at 6 they join the start or the end by gravity"
        );
    }

    #[test]
    fn a_dropped_handle_releases_its_anchor_at_the_next_change() {
        let mut tree = AnchorTree::new();
        let kept = tree.hold(3, Gravity::Left);
        let dropped = tree.hold(5, Gravity::Right);
        let id = dropped.id();
        drop(dropped);
        assert_eq!(tree.len(), 2, "queued until the tree changes");
        tree.apply(&change(8, &[(0..0, "z")]));
        assert_eq!((tree.pos(id), tree.pos(kept.id())), (None, Some(4)));
        let queue = tree.release_queue();
        let kept_id = kept.into_id();
        queue.release(kept_id);
        queue.release(kept_id);
        let mut copy = tree.clone();
        tree.apply(&ChangeSet::empty(9));
        assert!(tree.is_empty());
        copy.apply(&ChangeSet::empty(9));
        assert!(
            copy.is_empty(),
            "a copy keeps the releases queued before it was made"
        );
    }
}
