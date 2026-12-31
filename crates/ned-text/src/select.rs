// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each view has a nonempty set of selections sorted by visible region or by head.
//! Equal heads and overlapping visible regions merge, preserving the primary selection.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::Pos;
use smallvec::{SmallVec, smallvec};

use crate::change::{Assoc, ChangeSet};

/// The column a run of vertical motions keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Goal {
    Visual {
        x_cells: u32,
    },
    Column(u32),
    Eol,
    /// Character column within one side of a diff. Vertical motion remembers the side
    /// even across lines that show neither text.
    Side {
        second: bool,
        column: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Selection {
    pub head: Pos,
    pub mark: Option<Pos>,
    pub goal: Option<Goal>,
}

impl Selection {
    pub const fn at(head: Pos) -> Self {
        Self {
            head,
            mark: None,
            goal: None,
        }
    }

    /// The region `mark..head` in ascending order, also when the region is inactive; `None` without a mark.
    pub fn range(&self) -> Option<Range<Pos>> {
        let mark = self.mark?;
        Some(mark.min(self.head)..mark.max(self.head))
    }

    fn extent(&self, shown: bool) -> Range<Pos> {
        match self.range() {
            Some(range) if shown => range,
            _ => self.head..self.head,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RegionState {
    /// Commands can still use the mark while the region is inactive.
    #[default]
    Inactive,
    Active,
    /// Active until the next unshifted motion.
    Temporary,
}

impl RegionState {
    pub fn is_active(self) -> bool {
        !matches!(self, RegionState::Inactive)
    }
}

static GENERATIONS: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> u64 {
    GENERATIONS.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug)]
pub struct SelectionSet {
    sels: SmallVec<[Selection; 1]>,
    primary: usize,
    /// Use [`SelectionSet::set_region`] to update the version and merge visible regions.
    pub region: RegionState,
    /// Use [`SelectionSet::set_rect`] to update the version.
    pub rect: bool,
    version: u64,
    generation: u64,
    writes: u64,
}

impl Clone for SelectionSet {
    fn clone(&self) -> Self {
        Self {
            sels: self.sels.clone(),
            primary: self.primary,
            region: self.region,
            rect: self.rect,
            version: self.version,
            generation: next_generation(),
            writes: self.writes,
        }
    }
}

impl PartialEq for SelectionSet {
    /// Generation identifies the set and does not affect equality.
    fn eq(&self, other: &Self) -> bool {
        self.sels == other.sels
            && self.primary == other.primary
            && self.region == other.region
            && self.rect == other.rect
            && self.version == other.version
    }
}

impl Eq for SelectionSet {}

impl SelectionSet {
    pub fn new(head: Pos) -> Self {
        Self {
            sels: smallvec![Selection::at(head)],
            primary: 0,
            region: RegionState::Inactive,
            rect: false,
            version: 0,
            generation: next_generation(),
            writes: 0,
        }
    }

    /// Use [`SelectionSet::restore`] on an existing view to keep its version increasing.
    pub fn from_snapshot(s: &SelSnapshot) -> Self {
        let mut set = Self {
            sels: s.sels.iter().copied().collect(),
            primary: s.primary,
            region: s.region,
            rect: s.rect,
            version: 0,
            generation: next_generation(),
            writes: 0,
        };
        if set.sels.is_empty() {
            set.sels.push(Selection::at(0));
        }
        set.primary = set.primary.min(set.sels.len() - 1);
        set.normalize();
        set
    }

    pub fn restore(&mut self, s: &SelSnapshot) {
        let (version, writes) = (self.version, self.writes);
        *self = Self::from_snapshot(s);
        self.version = version + 1;
        self.writes = writes + 1;
    }

    /// `before` counts selections before mapping through the plan, which can merge cursors.
    /// Check both counts to avoid bringing back cursors the user dismissed.
    pub fn restore_after_undo(&mut self, recorded: &SelSnapshot, before: usize) {
        if [before, self.sels.len()].contains(&recorded.sels.len()) {
            self.restore(recorded);
            return;
        }
        let mut one = Self::new(self.primary().head);
        one.region = recorded.region;
        self.restore(&one.snapshot());
    }

    pub fn primary(&self) -> &Selection {
        &self.sels[self.primary]
    }

    pub fn primary_index(&self) -> usize {
        self.primary
    }

    pub fn as_slice(&self) -> &[Selection] {
        &self.sels
    }

    pub fn get(&self, i: usize) -> Option<&Selection> {
        self.sels.get(i)
    }

    pub fn len(&self) -> usize {
        self.sels.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sels.is_empty()
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// Redisplay compares `(generation, version)`. A new generation on clone or restore
    /// prevents a replacement set from matching the same version of its predecessor.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Even a motion that stays put invalidates a cursor on a row outside the buffer.
    /// Mapping edits, clearing goals and changing region state leave this count alone.
    pub fn writes(&self) -> u64 {
        self.writes
    }

    pub fn region(&self, i: usize) -> Option<Range<Pos>> {
        self.sels.get(i)?.range()
    }

    /// Returns the index after sorting and merging.
    pub fn add(&mut self, s: Selection) -> usize {
        let shown = self.region.is_active();
        let key = order_key(&s, shown);
        let i = self.sels.partition_point(|x| order_key(x, shown) <= key);
        self.sels.insert(i, s);
        if self.primary >= i {
            self.primary += 1;
        }
        self.version += 1;
        self.writes += 1;
        self.place(i)
    }

    /// Returns the index after merging. An out-of-range index adds a selection.
    pub fn set(&mut self, i: usize, s: Selection) -> usize {
        let Some(slot) = self.sels.get_mut(i) else {
            return self.add(s);
        };
        self.writes += 1;
        if *slot == s {
            return i;
        }
        *slot = s;
        self.version += 1;
        self.place(i)
    }

    /// Sort and merge only once when a command runs at every cursor.
    pub fn update(&mut self, mut f: impl FnMut(usize, &mut Selection)) {
        self.writes += 1;
        let mut changed = false;
        for (i, s) in self.sels.iter_mut().enumerate() {
            let before = *s;
            f(i, s);
            changed |= *s != before;
        }
        if changed {
            self.version += 1;
            self.normalize();
        }
    }

    /// Returns the new index of each input selection. Merged inputs share an index.
    pub fn assign(
        &mut self,
        sels: &[Selection],
        primary: usize,
        region: RegionState,
        rect: bool,
    ) -> Vec<usize> {
        if sels.is_empty() {
            return Vec::new();
        }
        let mut next = Self {
            sels: SmallVec::from_slice(sels),
            primary: primary.min(sels.len() - 1),
            region,
            rect,
            version: self.version,
            generation: self.generation,
            writes: self.writes + 1,
        };
        let places = next
            .normalize_placed()
            .unwrap_or_else(|| (0..sels.len()).collect());
        // Sorting and merging can bump the version even if the final selections match.
        next.version = self.version;
        if next != *self {
            next.version += 1;
        }
        *self = next;
        places
    }

    pub fn clear_goals(&mut self) {
        let mut changed = false;
        for s in &mut self.sels {
            changed |= s.goal.take().is_some();
        }
        if changed {
            self.version += 1;
        }
    }

    /// Removes selection `i` unless it is the last one; the primary moves to its neighbour when removed.
    pub fn remove(&mut self, i: usize) {
        if self.sels.len() > 1 && i < self.sels.len() {
            self.sels.remove(i);
            if self.primary > i || self.primary == self.sels.len() {
                self.primary -= 1;
            }
            self.version += 1;
        }
    }

    pub fn set_primary(&mut self, i: usize) {
        if i < self.sels.len() && i != self.primary {
            self.primary = i;
            self.version += 1;
        }
    }

    /// Showing regions can merge selections. Deactivating them also ends a rectangle.
    pub fn set_region(&mut self, state: RegionState) {
        if self.region != state {
            self.region = state;
            if state == RegionState::Inactive {
                self.rect = false;
            }
            self.version += 1;
            self.normalize();
        }
    }

    pub fn set_rect(&mut self, rect: bool) {
        if self.rect != rect {
            self.rect = rect;
            self.version += 1;
        }
    }

    /// Maps every selection through `cs`; heads use `head`, marks stay before inserted text.
    pub fn map(&mut self, cs: &ChangeSet, head: Assoc) {
        self.map_with(head, |p, a| cs.map(p, a));
    }

    pub fn map_with(&mut self, head: Assoc, map: impl Fn(Pos, Assoc) -> Pos) {
        for s in &mut self.sels {
            s.head = map(s.head, head);
            s.mark = s.mark.map(|m| map(m, Assoc::Before));
        }
        self.version += 1;
        self.normalize();
    }

    pub fn normalize(&mut self) {
        self.normalize_tracking(self.primary);
    }

    pub fn snapshot(&self) -> SelSnapshot {
        SelSnapshot {
            sels: Arc::from(self.sels.as_slice()),
            primary: self.primary,
            region: self.region,
            rect: self.rect,
        }
    }

    /// Only `i` changed, so checking its neighbours is enough.
    fn place(&mut self, i: usize) -> usize {
        let shown = self.region.is_active();
        let sels = &self.sels;
        let before = i == 0 || apart(&sels[i - 1], &sels[i], shown);
        let after = i + 1 >= sels.len() || apart(&sels[i], &sels[i + 1], shown);
        if before && after {
            i
        } else {
            self.normalize_tracking(i)
        }
    }

    fn normalize_tracking(&mut self, track: usize) -> usize {
        self.normalize_placed()
            .and_then(|places| places.get(track).copied())
            .unwrap_or(track)
    }

    /// Returns the new index of each input, or `None` if already normalized.
    /// A backward merge can move the head onto its predecessor and force another merge.
    fn normalize_placed(&mut self) -> Option<Vec<usize>> {
        let shown = self.region.is_active();
        if self.sels.windows(2).all(|w| apart(&w[0], &w[1], shown)) {
            return None;
        }
        let mut order: Vec<(Selection, usize)> = self.sels.drain(..).zip(0..).collect();
        order.sort_by_key(|(s, _)| order_key(s, shown));
        // For each merged selection, the original index of the selection whose direction it keeps, and where
        // in `order` the ones it covers start.
        let mut keepers: Vec<(usize, usize)> = Vec::with_capacity(order.len());
        for (at, (s, i)) in order.iter().copied().enumerate() {
            match self.sels.len().checked_sub(1) {
                Some(last) if joins(&self.sels[last], &s, shown) => {
                    merge_into(
                        &mut self.sels[last],
                        &mut keepers[last].0,
                        s,
                        i,
                        self.primary,
                        shown,
                    );
                }
                _ => {
                    self.sels.push(s);
                    keepers.push((i, at));
                }
            }
            while let [.., before, last] = self.sels.as_slice()
                && joins(before, last, shown)
            {
                let (Some(last), Some((keeper, _))) = (self.sels.pop(), keepers.pop()) else {
                    break;
                };
                let at = self.sels.len() - 1;
                merge_into(
                    &mut self.sels[at],
                    &mut keepers[at].0,
                    last,
                    keeper,
                    self.primary,
                    shown,
                );
            }
        }
        let mut places = vec![0; order.len()];
        let mut place = 0;
        for (at, (_, i)) in order.iter().enumerate() {
            while keepers.get(place + 1).is_some_and(|(_, start)| *start <= at) {
                place += 1;
            }
            places[*i] = place;
        }
        self.primary = places[self.primary];
        self.version += 1;
        Some(places)
    }
}

/// The primary takes precedence over earlier selections.
fn merge_into(
    merged: &mut Selection,
    keeper: &mut usize,
    s: Selection,
    i: usize,
    primary: usize,
    shown: bool,
) {
    let keep_new = i == primary && *keeper != primary;
    *merged = if keep_new {
        union(&s, merged, shown)
    } else {
        union(merged, &s, shown)
    };
    if keep_new {
        *keeper = i;
    }
}

impl Extend<Selection> for SelectionSet {
    fn extend<I: IntoIterator<Item = Selection>>(&mut self, iter: I) {
        let len = self.sels.len();
        self.sels.extend(iter);
        if self.sels.len() > len {
            self.version += 1;
            self.writes += 1;
            self.normalize();
        }
    }
}

fn order_key(s: &Selection, shown: bool) -> (Pos, Pos, Pos) {
    let extent = s.extent(shown);
    (extent.start, extent.end, s.head)
}

fn joins(a: &Selection, b: &Selection, shown: bool) -> bool {
    a.head == b.head || b.extent(shown).start < a.extent(shown).end
}

fn apart(a: &Selection, b: &Selection, shown: bool) -> bool {
    order_key(a, shown) < order_key(b, shown) && !joins(a, b, shown)
}

/// If only one selection has a mark, its direction wins.
fn union(keep: &Selection, other: &Selection, shown: bool) -> Selection {
    if !shown || (keep.mark.is_none() && other.mark.is_none()) {
        return Selection {
            mark: keep.mark.or(other.mark),
            ..*keep
        };
    }
    let (a, b) = (keep.extent(true), other.extent(true));
    let (start, end) = (a.start.min(b.start), a.end.max(b.end));
    let forward = |s: &Selection| s.mark.map(|m| m <= s.head);
    let (head, mark) = if forward(keep).or(forward(other)).unwrap_or(true) {
        (end, start)
    } else {
        (start, end)
    };
    Selection {
        head,
        mark: Some(mark),
        goal: keep.goal,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelSnapshot {
    pub sels: Arc<[Selection]>,
    pub primary: usize,
    pub region: RegionState,
    pub rect: bool,
}

impl SelSnapshot {
    pub(crate) fn mapped(&self, changes: &ChangeSet) -> SelSnapshot {
        let mut set = SelectionSet::from_snapshot(self);
        set.map(changes, Assoc::After);
        set.snapshot()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn sel(mark: Pos, head: Pos) -> Selection {
        Selection {
            head,
            mark: Some(mark),
            goal: None,
        }
    }

    #[test]
    fn an_undo_restores_the_recorded_selections_only_when_as_many_are_left() {
        let mut recorded = SelectionSet::new(3);
        recorded.add(sel(8, 10));
        recorded.set_region(RegionState::Active);
        let recorded = recorded.snapshot();
        let mut two = SelectionSet::new(1);
        two.add(Selection::at(5));
        let version = two.version();
        two.restore_after_undo(&recorded, 2);
        assert_eq!(two.snapshot(), recorded);
        assert!(two.version() > version);
        let mut one = SelectionSet::new(7);
        one.restore_after_undo(&recorded, 1);
        assert_eq!(
            one.as_slice(),
            [Selection::at(7)],
            "the cursors that were left stay gone"
        );
        assert_eq!(one.region, RegionState::Active);
        let mut merged = SelectionSet::new(0);
        merged.restore_after_undo(&recorded, 2);
        assert_eq!(merged.snapshot(), recorded, "the undo's own change merged them");
        let mut merged = SelectionSet::new(0);
        merged.restore_after_undo(&recorded, 3);
        assert_eq!(
            merged.as_slice(),
            [Selection::at(0)],
            "another number was there before"
        );
    }

    #[test]
    fn mapping_moves_heads_by_their_gravity_and_marks_before() {
        let mut set = SelectionSet::new(4);
        set.set(0, sel(4, 4));
        let mut b = ChangeSet::builder(10);
        b.insert(4, "xx");
        let cs = b.build();
        let mut after = set.clone();
        after.map(&cs, Assoc::After);
        assert_eq!(after.as_slice(), [sel(4, 6)]);
        set.map(&cs, Assoc::Before);
        assert_eq!(set.as_slice(), [sel(4, 4)]);
    }

    fn reference(sels: &[Selection], primary: usize, shown: bool) -> (Vec<Selection>, usize, Vec<usize>) {
        let mut order: Vec<usize> = (0..sels.len()).collect();
        order.sort_by_key(|&i| order_key(&sels[i], shown));
        let mut merged: Vec<Selection> = Vec::new();
        let mut keeper: Vec<usize> = Vec::new();
        let mut moved_to = vec![0; sels.len()];
        let mut seen = Vec::new();
        for i in order {
            let s = sels[i];
            match merged.last() {
                Some(last) if joins(last, &s, shown) => {
                    let n = merged.len() - 1;
                    merge_into(&mut merged[n], &mut keeper[n], s, i, primary, shown);
                }
                _ => {
                    merged.push(s);
                    keeper.push(i);
                }
            }
            moved_to[i] = merged.len() - 1;
            seen.push(i);
            while merged.len() >= 2 && joins(&merged[merged.len() - 2], &merged[merged.len() - 1], shown) {
                let (last, k) = (merged.remove(merged.len() - 1), keeper.remove(keeper.len() - 1));
                let n = merged.len() - 1;
                merge_into(&mut merged[n], &mut keeper[n], last, k, primary, shown);
                for &j in &seen {
                    moved_to[j] = moved_to[j].min(n);
                }
            }
        }
        (merged, moved_to[primary], moved_to)
    }

    fn selection() -> impl Strategy<Value = Selection> {
        (0..40usize, proptest::option::of(0..40usize)).prop_map(|(head, mark)| Selection {
            head,
            mark,
            goal: None,
        })
    }

    fn set() -> impl Strategy<Value = SelectionSet> {
        (
            proptest::collection::vec(selection(), 1..12),
            0..12usize,
            any::<bool>(),
        )
            .prop_map(|(sels, primary, shown)| {
                let region = if shown {
                    RegionState::Active
                } else {
                    RegionState::Inactive
                };
                SelectionSet::from_snapshot(&SelSnapshot {
                    sels: Arc::from(sels),
                    primary: primary % 12,
                    region,
                    rect: false,
                })
            })
    }

    #[test]
    fn a_merge_whose_head_lands_on_its_predecessor_merges_with_it_too() {
        let snapshot = |sels: &[Selection], primary| SelSnapshot {
            sels: Arc::from(sels),
            primary,
            region: RegionState::Active,
            rect: false,
        };
        let set = SelectionSet::from_snapshot(&snapshot(&[Selection::at(6), sel(6, 7), sel(8, 6)], 2));
        assert_eq!(set.as_slice(), [sel(8, 6)]);
        assert_eq!(set.primary_index(), 0);
        let mut set = SelectionSet::from_snapshot(&snapshot(
            &[
                Selection::at(6),
                sel(6, 14),
                Selection::at(19),
                sel(19, 20),
                sel(33, 19),
                Selection::at(36),
            ],
            4,
        ));
        assert_eq!(
            set.as_slice(),
            [Selection::at(6), sel(6, 14), sel(33, 19), Selection::at(36)],
            "no two selections keep head 19"
        );
        assert_eq!(set.primary_index(), 2);
        assert_eq!(set.add(Selection::at(4)), 0);
        assert_eq!(set.len(), 5);
    }

    fn assert_reference(set: &SelectionSet, raw: &[Selection], primary: usize) -> Vec<usize> {
        let (sels, primary, moved_to) = reference(raw, primary, set.region.is_active());
        assert_eq!(set.as_slice(), sels.as_slice(), "from {raw:?}");
        assert_eq!(set.primary_index(), primary, "the primary of {raw:?}");
        moved_to
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn every_set_is_in_normal_form(set in set()) {
            let shown = set.region.is_active();
            prop_assert!(
                set.as_slice().windows(2).all(|w| apart(&w[0], &w[1], shown)),
                "{:?}",
                set.as_slice()
            );
        }

        #[test]
        fn set_and_add_reach_the_normal_form(mut set in set(), s in selection(), i in 0..12usize) {
            let mut raw = set.as_slice().to_vec();
            let primary = set.primary_index();
            if i < raw.len() {
                raw[i] = s;
                let at = set.set(i, s);
                prop_assert_eq!(at, assert_reference(&set, &raw, primary)[i]);
            } else {
                raw.push(s);
                let at = set.add(s);
                prop_assert_eq!(at, assert_reference(&set, &raw, primary)[raw.len() - 1]);
            }
        }

        #[test]
        fn batches_reach_the_normal_form(
            mut set in set(),
            moves in proptest::collection::vec(-5..6isize, 12),
            added in proptest::collection::vec(selection(), 0..4),
        ) {
            let primary = set.primary_index();
            let mut raw = set.as_slice().to_vec();
            for (s, d) in raw.iter_mut().zip(&moves) {
                s.head = s.head.saturating_add_signed(*d);
            }
            set.update(|i, s| s.head = s.head.saturating_add_signed(moves[i]));
            assert_reference(&set, &raw, primary);
            let primary = set.primary_index();
            let mut raw = set.as_slice().to_vec();
            raw.extend(added.iter().copied());
            set.extend(added);
            assert_reference(&set, &raw, primary);
        }
    }
}
