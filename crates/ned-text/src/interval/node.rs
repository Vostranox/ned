// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Relative B+tree for intervals with the same start gravity. Each start is a distance
//! from the previous start, even across leaves. Changing one distance shifts the suffix
//! without changing distances at leaf splits or merges. Distances and lengths saturate at `u32::MAX`.

use std::fmt;
use std::ops::Range;

use ned_base::Pos;
use smallvec::{SmallVec, smallvec};

use crate::anchor::Gravity;
use crate::change::ChangeSet;
use crate::to_u32;

/// Work backwards to preserve earlier positions. If that would overflow a 32-bit
/// distance in an intermediate text, shrink first and adjust the growing edits.
pub(crate) fn for_each_edit(cs: &ChangeSet, mut f: impl FnMut((Pos, Pos, usize))) {
    let edits = cs.edits();
    let mut len = cs.len_before();
    let mut longest = len;
    for edit in edits.iter().rev() {
        len = len - edit.at.len() + edit.text.len();
        longest = longest.max(len);
    }
    if longest <= u32::MAX as usize {
        for edit in edits.iter().rev() {
            f((edit.at.start, edit.at.end, edit.text.len()));
        }
        return;
    }
    let shrinks = |i: usize| edits[i].text.len() <= edits[i].at.len();
    for (_, edit) in edits.iter().enumerate().rev().filter(|(i, _)| shrinks(*i)) {
        f((edit.at.start, edit.at.end, edit.text.len()));
    }
    // A growing edit comes after every shrinking one, moved back by what those before it removed.
    let mut removed_before: Vec<usize> = Vec::with_capacity(edits.len());
    let mut removed = 0;
    for (i, edit) in edits.iter().enumerate() {
        removed_before.push(removed);
        if shrinks(i) {
            removed += edit.at.len() - edit.text.len();
        }
    }
    for (i, edit) in edits.iter().enumerate().rev().filter(|(i, _)| !shrinks(*i)) {
        let shift = removed_before[i];
        f((edit.at.start - shift, edit.at.end - shift, edit.text.len()));
    }
}

pub(crate) type NodeId = u32;

const NIL: NodeId = NodeId::MAX;

/// Leave one inline slot for the entry that triggers a split.
const LEAF_CAP: usize = 63;

const INNER_CAP: usize = 31;

type Entries<P> = SmallVec<[Entry<P>; LEAF_CAP + 1]>;

type Children = SmallVec<[NodeId; INNER_CAP + 1]>;
type Sums = SmallVec<[Summary; INNER_CAP + 1]>;

/// Bulk builds leave room in each node for later insertions.
const LEAF_FILL: usize = LEAF_CAP * 3 / 4;

const INNER_FILL: usize = INNER_CAP * 3 / 4;

#[derive(Clone, Debug)]
struct Entry<P> {
    delta: u32,
    len: u32,
    payload: P,
}

/// What a subtree adds up to, measured from the start before its first entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Summary {
    /// The distance to its last entry's start.
    span: usize,
    max_end: usize,
}

impl Summary {
    fn of_entries<P>(entries: &[Entry<P>]) -> Self {
        let mut start = 0;
        let mut max_end = 0;
        for entry in entries {
            start += entry.delta as usize;
            max_end = max_end.max(start + entry.len as usize);
        }
        Self { span: start, max_end }
    }

    fn of_children(sums: &[Summary]) -> Self {
        let mut base = 0;
        let mut max_end = 0;
        for sum in sums {
            max_end = max_end.max(base + sum.max_end);
            base += sum.span;
        }
        Self { span: base, max_end }
    }
}

#[derive(Clone, Debug)]
struct Leaf<P> {
    parent: NodeId,
    prev: NodeId,
    next: NodeId,
    entries: Entries<P>,
}

#[derive(Clone, Debug)]
struct Inner {
    parent: NodeId,
    children: Children,
    sums: Sums,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Loc {
    pub(crate) leaf: NodeId,
    pub(crate) index: usize,
}

/// `pred` is the start immediately before the gap, or zero at the beginning.
#[derive(Clone, Copy, Debug)]
struct Gap {
    leaf: NodeId,
    index: usize,
    pred: Pos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fate {
    Keep,
    Remove,
}

pub(crate) trait Hooks<P> {
    fn end_gravity(&self, payload: &P, start: Gravity) -> Gravity;

    /// A pure shift can bypass this hook.
    fn fate(&mut self, payload: &P, old: Range<Pos>, new: Range<Pos>, edit: &Range<Pos>) -> Fate;

    /// For points with matching start and end gravity, no earlier entry needs checking.
    fn points(&self) -> bool {
        false
    }

    /// Allow the whole group at the edit's end to shift without calling [`Hooks::fate`].
    /// This is safe for emptiness checks because the moving tree never holds empty entries
    /// with stationary ends.
    fn shift_at_end(&self) -> bool {
        false
    }
}

/// An entry removed by its owner or displaced by an edit. An entry is displaced when its start
/// would pass its end and stops there, or when it becomes empty with a staying end in the moving tree.
#[derive(Debug)]
pub(crate) struct Taken<P> {
    pub(crate) range: Range<Pos>,
    pub(crate) payload: P,
    pub(crate) removed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Visit {
    Go,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Subtree {
    Enter,
    Skip,
    Stop,
}

#[derive(Clone)]
pub(crate) struct Tree<P> {
    gravity: Gravity,
    leaves: Vec<Leaf<P>>,
    inners: Vec<Inner>,
    free_leaves: Vec<NodeId>,
    free_inners: Vec<NodeId>,
    root: NodeId,
    height: u32,
    len: usize,
    leaf_count: usize,
    moves: Option<Vec<(P, NodeId)>>,
}

impl<P> fmt::Debug for Tree<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tree")
            .field("gravity", &self.gravity)
            .field("len", &self.len)
            .field("leaves", &self.leaf_count)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Both endpoints must map as in [`ChangeSet::map`].
pub(crate) fn map_pos(p: Pos, (s, e, ins): (Pos, Pos, usize), g: Gravity) -> Pos {
    if p < s {
        p
    } else if p <= e {
        match g {
            Gravity::Left => s,
            Gravity::Right => s + ins,
        }
    } else {
        p + ins - (e - s)
    }
}

/// Empty intervals and empty queries count as points, including two at the same position.
pub(crate) fn overlaps(i: &Range<Pos>, q: &Range<Pos>) -> bool {
    match (i.is_empty(), q.is_empty()) {
        (true, true) => i.start == q.start,
        (true, false) => q.start <= i.start && i.start < q.end,
        (false, true) => i.start <= q.start && q.start < i.end,
        (false, false) => i.start < q.end && q.start < i.end,
    }
}

/// Leaves whose summaries an edit changed, in order and without repeats.
#[derive(Default)]
struct Touched(SmallVec<[NodeId; 4]>);

impl Touched {
    fn add(&mut self, leaf: NodeId) {
        if self.0.last() != Some(&leaf) {
            self.0.push(leaf);
        }
    }
}

impl<P: Clone> Tree<P> {
    pub(crate) fn new(gravity: Gravity, track_moves: bool) -> Self {
        Self {
            gravity,
            leaves: vec![Leaf {
                parent: NIL,
                prev: NIL,
                next: NIL,
                entries: SmallVec::new(),
            }],
            inners: Vec::new(),
            free_leaves: Vec::new(),
            free_inners: Vec::new(),
            root: 0,
            height: 0,
            len: 0,
            leaf_count: 1,
            moves: track_moves.then(Vec::new),
        }
    }

    pub(crate) fn reserve(&mut self, additional: usize) {
        self.leaves.reserve(additional / LEAF_FILL + 1);
        self.inners.reserve(additional / (LEAF_FILL * INNER_FILL) + 1);
    }

    /// Input must be sorted by start. Ties retain their order.
    pub(crate) fn from_sorted(
        gravity: Gravity,
        track_moves: bool,
        items: impl IntoIterator<Item = (Pos, usize, P)>,
    ) -> Self {
        let mut previous = 0;
        let entries = items
            .into_iter()
            .map(|(start, len, payload)| {
                debug_assert!(start >= previous, "entries sorted by start");
                let delta = start.saturating_sub(previous);
                previous = previous.max(start);
                Entry {
                    delta: to_u32(delta),
                    len: to_u32(len),
                    payload,
                }
            })
            .collect();
        let mut tree = Self::new(gravity, track_moves);
        tree.build(entries);
        tree
    }

    pub(crate) fn refill(&mut self, items: impl IntoIterator<Item = (Pos, usize, P)>) {
        *self = Self::from_sorted(self.gravity, self.moves.is_some(), items);
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// The entries that changed leaves since the last call, each with its new leaf (newest last).
    /// A bulk build reports all entries when tracking moves.
    pub(crate) fn take_moves(&mut self) -> Vec<(P, NodeId)> {
        match self.moves.as_mut() {
            Some(moves) if !moves.is_empty() => std::mem::take(moves),
            _ => Vec::new(),
        }
    }

    /// Insert after equal starts so ties keep insertion order.
    pub(crate) fn insert(&mut self, start: Pos, len: usize, payload: P) -> NodeId {
        let gap = self.seek(start, true);
        let delta = to_u32(start - gap.pred);
        self.leaves[gap.leaf as usize].entries.insert(
            gap.index,
            Entry {
                delta,
                len: to_u32(len),
                payload,
            },
        );
        self.len += 1;
        // Saturate to avoid wrapping a distance already clipped at 4 GiB.
        self.adjust_successor(gap.leaf, gap.index + 1, |d| d.saturating_sub(delta));
        self.refresh(gap.leaf);
        if self.leaves[gap.leaf as usize].entries.len() > LEAF_CAP {
            let upper = self.split_leaf(gap.leaf);
            if gap.index >= self.leaves[gap.leaf as usize].entries.len() {
                return upper;
            }
        }
        gap.leaf
    }

    pub(crate) fn find(&self, leaf: NodeId, is: impl Fn(&P) -> bool) -> Option<Loc> {
        let entries = &self.leaves.get(leaf as usize)?.entries;
        let index = entries.iter().position(|e| is(&e.payload))?;
        Some(Loc { leaf, index })
    }

    pub(crate) fn range(&self, loc: Loc) -> Range<Pos> {
        let entries = &self.leaves[loc.leaf as usize].entries;
        let start = self.leaf_base(loc.leaf)
            + entries[..=loc.index]
                .iter()
                .map(|e| e.delta as usize)
                .sum::<usize>();
        start..start + entries[loc.index].len as usize
    }

    pub(crate) fn payload(&self, loc: Loc) -> &P {
        &self.leaves[loc.leaf as usize].entries[loc.index].payload
    }

    pub(crate) fn rest_at(&self, loc: Loc) -> impl Iterator<Item = &P> {
        Iter {
            tree: self,
            leaf: loc.leaf,
            index: loc.index + 1,
            start: 0,
        }
        .take_while(|(at, ..)| at.start == 0)
        .map(|(_, _, value)| value)
    }

    /// Reopen a deleted gap in a tree of points after the inverse put both
    /// ends together. Move the distance back to the entry just after `split`.
    pub(crate) fn split_points(&mut self, split: Loc, gap: Range<Pos>) {
        let from = match self.gravity {
            Gravity::Left => self.seek(gap.start, true),
            Gravity::Right => self.seek(gap.end, false),
        };
        let len = to_u32(gap.len());
        self.adjust_successor(from.leaf, from.index, |d| d - len);
        self.adjust_successor(split.leaf, split.index + 1, |d| d + len);
        self.refresh(from.leaf);
        self.refresh(split.leaf);
    }

    pub(crate) fn set_len(&mut self, loc: Loc, len: usize) {
        self.leaves[loc.leaf as usize].entries[loc.index].len = to_u32(len);
        self.refresh(loc.leaf);
    }

    pub(crate) fn remove(&mut self, loc: Loc) -> (Range<Pos>, P) {
        let range = self.range(loc);
        let payload = self.remove_entry(loc);
        self.compact_if_sparse();
        (range, payload)
    }

    /// Both bounds are inclusive. Removed entries retain tree order.
    pub(crate) fn remove_starting_in(
        &mut self,
        from: Pos,
        to: Pos,
        mut doomed: impl FnMut(&Range<Pos>, &P) -> bool,
    ) -> Vec<(Range<Pos>, P)> {
        let mut found: Vec<(Range<Pos>, Loc)> = Vec::new();
        for (range, loc, payload) in self.iter_from(from) {
            if range.start > to {
                break;
            }
            if doomed(&range, payload) {
                found.push((range, loc));
            }
        }
        // Last first, so that the locations of the others stay valid.
        let mut removed: Vec<(Range<Pos>, P)> = found
            .into_iter()
            .rev()
            .map(|(range, loc)| (range, self.remove_entry(loc)))
            .collect();
        removed.reverse();
        self.compact_if_sparse();
        removed
    }

    pub(crate) fn overlapping(&self, q: &Range<Pos>, mut f: impl FnMut(Range<Pos>, Loc, &P)) {
        self.visit(
            self.root,
            self.height,
            0,
            &mut |range, loc, payload| {
                if range.start > q.end {
                    return Visit::Stop;
                }
                if overlaps(&range, q) {
                    f(range, loc, payload);
                }
                Visit::Go
            },
            &|base, sum| {
                if base > q.end {
                    Subtree::Stop
                } else if base + sum.max_end >= q.start {
                    Subtree::Enter
                } else {
                    Subtree::Skip
                }
            },
        );
    }

    pub(crate) fn first_after(&self, p: Pos) -> Option<(Range<Pos>, Loc)> {
        let gap = self.seek(p, true);
        let loc = self.normalize(Loc {
            leaf: gap.leaf,
            index: gap.index,
        })?;
        let entry = &self.leaves[loc.leaf as usize].entries[loc.index];
        let start = gap.pred + entry.delta as usize;
        Some((start..start + entry.len as usize, loc))
    }

    pub(crate) fn last_at_or_before(&self, p: Pos) -> Option<(Range<Pos>, Loc)> {
        let gap = self.seek(p, true);
        let loc = if gap.index > 0 {
            Loc {
                leaf: gap.leaf,
                index: gap.index - 1,
            }
        } else {
            let prev = self.leaves[gap.leaf as usize].prev;
            let entries = &self.leaves.get(prev as usize)?.entries;
            Loc {
                leaf: prev,
                index: entries.len().checked_sub(1)?,
            }
        };
        let len = self.leaves[loc.leaf as usize].entries[loc.index].len as usize;
        Some((gap.pred..gap.pred + len, loc))
    }

    pub(crate) fn iter(&self) -> Iter<'_, P> {
        Iter {
            tree: self,
            leaf: self.first_leaf(),
            index: 0,
            start: 0,
        }
    }

    pub(crate) fn iter_from(&self, p: Pos) -> Iter<'_, P> {
        let gap = self.seek(p, false);
        Iter {
            tree: self,
            leaf: gap.leaf,
            index: gap.index,
            start: gap.pred,
        }
    }

    pub(crate) fn drain(&mut self) -> Vec<(Range<Pos>, P)> {
        let mut out = Vec::with_capacity(self.len);
        let mut start = 0;
        let mut leaf = self.first_leaf();
        while leaf != NIL {
            let node = &mut self.leaves[leaf as usize];
            for entry in node.entries.drain(..) {
                start += entry.delta as usize;
                out.push((start..start + entry.len as usize, entry.payload));
            }
            leaf = node.next;
        }
        *self = Self::new(self.gravity, self.moves.is_some());
        out
    }

    /// Returns removed and displaced entries in tree order. The owner must reinsert displaced
    /// entries using the gravity of their new range.
    pub(crate) fn edit(
        &mut self,
        (s, e, ins): (Pos, Pos, usize),
        hooks: &mut impl Hooks<P>,
    ) -> Vec<Taken<P>> {
        let edit = (s, e, ins);
        let at = s..e;
        let (lo, target) = match self.gravity {
            Gravity::Left => (s + 1, s),
            // A deletion leaves the whole group of points at its start in place.
            Gravity::Right if ins == 0 && hooks.points() => (s + 1, s),
            Gravity::Right => (s, s + ins),
        };
        // Skip the whole group at `e` only if it moves by the same amount as the suffix.
        let shifts_at_end = target == s + ins && hooks.shift_at_end();
        let mut touched = Touched::default();
        let mut taken: SmallVec<[(Loc, Range<Pos>, bool); 2]> = SmallVec::new();
        // Entries whose start stays put but whose end may move.
        let mut ends: SmallVec<[(Range<Pos>, Loc); 4]> = SmallVec::new();
        if !hooks.points() {
            self.visit(
                self.root,
                self.height,
                0,
                &mut |range, loc, _| {
                    if range.start >= lo {
                        return Visit::Stop;
                    }
                    if range.end >= s {
                        ends.push((range, loc));
                    }
                    Visit::Go
                },
                &|base, sum| {
                    if base >= lo {
                        Subtree::Stop
                    } else if base + sum.max_end >= s {
                        Subtree::Enter
                    } else {
                        Subtree::Skip
                    }
                },
            );
        }
        for (old, loc) in ends {
            let entry = &mut self.leaves[loc.leaf as usize].entries[loc.index];
            let end = map_pos(old.end, edit, hooks.end_gravity(&entry.payload, self.gravity));
            if end != old.end {
                let new = old.start..end;
                let fate = hooks.fate(&entry.payload, old, new.clone(), &at);
                entry.len = to_u32(new.len());
                touched.add(loc.leaf);
                if fate == Fate::Remove {
                    taken.push((loc, new, true));
                }
            }
        }
        let gap = self.seek(lo, false);
        let mut previous = gap.pred;
        let mut start = gap.pred;
        let mut next = self.normalize(Loc {
            leaf: gap.leaf,
            index: gap.index,
        });
        while let Some(loc) = next {
            let entry = &mut self.leaves[loc.leaf as usize].entries[loc.index];
            start += entry.delta as usize;
            touched.add(loc.leaf);
            // Adjust just the first shifted start. Later distances stay the same.
            if start > e || (start == e && shifts_at_end) {
                entry.delta = to_u32(start + ins - (e - s) - previous);
                break;
            }
            let old = start..start + entry.len as usize;
            let end_gravity = hooks.end_gravity(&entry.payload, self.gravity);
            let end = map_pos(old.end, edit, end_gravity);
            let new = target.min(end)..end;
            let fate = hooks.fate(&entry.payload, old, new.clone(), &at);
            entry.delta = to_u32(target - previous);
            entry.len = to_u32(new.len());
            // An entry the edit left empty with a staying end no longer moves with insertions either.
            let stays = self.gravity == Gravity::Right && new.is_empty() && end_gravity == Gravity::Left;
            if fate == Fate::Remove || new.start < target || stays {
                taken.push((loc, new, fate == Fate::Remove));
            }
            previous = target;
            next = self.normalize(Loc {
                leaf: loc.leaf,
                index: loc.index + 1,
            });
        }
        for &leaf in &touched.0 {
            self.refresh(leaf);
        }
        if taken.is_empty() {
            return Vec::new();
        }
        // Both scans append in tree order. Remove backwards to keep earlier locations valid.
        let mut out: Vec<Taken<P>> = taken
            .into_iter()
            .rev()
            .map(|(loc, range, removed)| Taken {
                range,
                payload: self.remove_entry(loc),
                removed,
            })
            .collect();
        out.reverse();
        self.compact_if_sparse();
        out
    }

    fn normalize(&self, loc: Loc) -> Option<Loc> {
        let mut loc = loc;
        while loc.index >= self.leaves[loc.leaf as usize].entries.len() {
            let next = self.leaves[loc.leaf as usize].next;
            if next == NIL {
                return None;
            }
            loc = Loc { leaf: next, index: 0 };
        }
        Some(loc)
    }

    fn visit(
        &self,
        node: NodeId,
        level: u32,
        base: Pos,
        f: &mut impl FnMut(Range<Pos>, Loc, &P) -> Visit,
        enter: &impl Fn(Pos, &Summary) -> Subtree,
    ) -> Visit {
        if level == 0 {
            let mut start = base;
            for (index, entry) in self.leaves[node as usize].entries.iter().enumerate() {
                start += entry.delta as usize;
                let loc = Loc { leaf: node, index };
                if f(start..start + entry.len as usize, loc, &entry.payload) == Visit::Stop {
                    return Visit::Stop;
                }
            }
            return Visit::Go;
        }
        let inner = &self.inners[node as usize];
        let mut base = base;
        for (&child, sum) in inner.children.iter().zip(&inner.sums) {
            match enter(base, sum) {
                Subtree::Stop => return Visit::Stop,
                Subtree::Skip => {}
                Subtree::Enter => {
                    if self.visit(child, level - 1, base, f, enter) == Visit::Stop {
                        return Visit::Stop;
                    }
                }
            }
            base += sum.span;
        }
        Visit::Go
    }

    /// The gap before the first entry whose start is `> p` (`strict`) or `≥ p`. O(log n).
    fn seek(&self, p: Pos, strict: bool) -> Gap {
        let past = |start: Pos| if strict { start > p } else { start >= p };
        let mut node = self.root;
        let mut base = 0;
        for _ in 0..self.height {
            let inner = &self.inners[node as usize];
            let last = inner.children.len() - 1;
            for (i, sum) in inner.sums.iter().enumerate() {
                if i == last || past(base + sum.span) {
                    node = inner.children[i];
                    break;
                }
                base += sum.span;
            }
        }
        let mut start = base;
        let entries = &self.leaves[node as usize].entries;
        for (index, entry) in entries.iter().enumerate() {
            let here = start + entry.delta as usize;
            if past(here) {
                return Gap {
                    leaf: node,
                    index,
                    pred: start,
                };
            }
            start = here;
        }
        Gap {
            leaf: node,
            index: entries.len(),
            pred: start,
        }
    }

    /// The successor can be in the next leaf. The caller must refresh the current leaf.
    fn adjust_successor(&mut self, leaf: NodeId, index: usize, f: impl FnOnce(u32) -> u32) {
        if let Some(entry) = self.leaves[leaf as usize].entries.get_mut(index) {
            entry.delta = f(entry.delta);
            return;
        }
        let next = self.leaves[leaf as usize].next;
        if let Some(entry) = self
            .leaves
            .get_mut(next as usize)
            .and_then(|l| l.entries.first_mut())
        {
            entry.delta = f(entry.delta);
            self.refresh(next);
        }
    }

    /// Defer compaction until the caller has used all saved locations.
    fn remove_entry(&mut self, loc: Loc) -> P {
        let entry = self.leaves[loc.leaf as usize].entries.remove(loc.index);
        self.len -= 1;
        self.adjust_successor(loc.leaf, loc.index, |d| d.saturating_add(entry.delta));
        if self.leaves[loc.leaf as usize].entries.is_empty() && self.leaf_count > 1 {
            self.unlink_leaf(loc.leaf);
        } else {
            self.refresh(loc.leaf);
        }
        entry.payload
    }

    fn leaf_base(&self, leaf: NodeId) -> Pos {
        let mut base = 0;
        let mut child = leaf;
        let mut parent = self.leaves[leaf as usize].parent;
        while parent != NIL {
            let inner = &self.inners[parent as usize];
            for (&c, sum) in inner.children.iter().zip(&inner.sums) {
                if c == child {
                    break;
                }
                base += sum.span;
            }
            child = parent;
            parent = inner.parent;
        }
        base
    }

    fn refresh(&mut self, leaf: NodeId) {
        let sum = Summary::of_entries(&self.leaves[leaf as usize].entries);
        let parent = self.leaves[leaf as usize].parent;
        self.propagate(parent, leaf, sum);
    }

    fn refresh_inner(&mut self, node: NodeId) {
        let sum = Summary::of_children(&self.inners[node as usize].sums);
        let parent = self.inners[node as usize].parent;
        self.propagate(parent, node, sum);
    }

    fn propagate(&mut self, parent: NodeId, child: NodeId, sum: Summary) {
        let (mut parent, mut child, mut sum) = (parent, child, sum);
        while parent != NIL {
            let inner = &mut self.inners[parent as usize];
            let Some(i) = inner.children.iter().position(|&c| c == child) else {
                return;
            };
            if inner.sums[i] == sum {
                return;
            }
            inner.sums[i] = sum;
            sum = Summary::of_children(&inner.sums);
            child = parent;
            parent = inner.parent;
        }
    }

    fn split_leaf(&mut self, leaf: NodeId) -> NodeId {
        let half = self.leaves[leaf as usize].entries.len() / 2;
        let entries: Entries<P> = self.leaves[leaf as usize].entries.drain(half..).collect();
        let (parent, next) = {
            let node = &self.leaves[leaf as usize];
            (node.parent, node.next)
        };
        let upper = self.alloc_leaf(Leaf {
            parent,
            prev: leaf,
            next,
            entries,
        });
        self.leaves[leaf as usize].next = upper;
        if next != NIL {
            self.leaves[next as usize].prev = upper;
        }
        if let Some(moves) = self.moves.as_mut() {
            moves.extend(
                self.leaves[upper as usize]
                    .entries
                    .iter()
                    .map(|e| (e.payload.clone(), upper)),
            );
        }
        let lower_sum = Summary::of_entries(&self.leaves[leaf as usize].entries);
        let upper_sum = Summary::of_entries(&self.leaves[upper as usize].entries);
        self.attach(parent, (leaf, lower_sum), (upper, upper_sum), 0);
        upper
    }

    fn attach(
        &mut self,
        parent: NodeId,
        (old, old_sum): (NodeId, Summary),
        (new, new_sum): (NodeId, Summary),
        level: u32,
    ) {
        if parent == NIL {
            let root = self.alloc_inner(Inner {
                parent: NIL,
                children: smallvec![old, new],
                sums: smallvec![old_sum, new_sum],
            });
            self.set_parent(old, root, level);
            self.set_parent(new, root, level);
            self.root = root;
            self.height += 1;
            return;
        }
        let inner = &mut self.inners[parent as usize];
        let i = inner
            .children
            .iter()
            .position(|&c| c == old)
            .unwrap_or(inner.children.len() - 1);
        inner.sums[i] = old_sum;
        inner.children.insert(i + 1, new);
        inner.sums.insert(i + 1, new_sum);
        self.set_parent(new, parent, level);
        if self.inners[parent as usize].children.len() > INNER_CAP {
            self.split_inner(parent, level + 1);
        } else {
            self.refresh_inner(parent);
        }
    }

    fn split_inner(&mut self, node: NodeId, level: u32) {
        let (children, sums, parent) = {
            let inner = &mut self.inners[node as usize];
            let half = inner.children.len() / 2;
            (
                inner.children.drain(half..).collect::<Children>(),
                inner.sums.drain(half..).collect::<Sums>(),
                inner.parent,
            )
        };
        let moved = children.clone();
        let upper = self.alloc_inner(Inner {
            parent,
            children,
            sums,
        });
        for child in moved {
            self.set_parent(child, upper, level - 1);
        }
        let lower_sum = Summary::of_children(&self.inners[node as usize].sums);
        let upper_sum = Summary::of_children(&self.inners[upper as usize].sums);
        self.attach(parent, (node, lower_sum), (upper, upper_sum), level);
    }

    fn set_parent(&mut self, child: NodeId, parent: NodeId, level: u32) {
        if level == 0 {
            self.leaves[child as usize].parent = parent;
        } else {
            self.inners[child as usize].parent = parent;
        }
    }

    fn unlink_leaf(&mut self, leaf: NodeId) {
        let (parent, prev, next) = {
            let node = &self.leaves[leaf as usize];
            (node.parent, node.prev, node.next)
        };
        if prev != NIL {
            self.leaves[prev as usize].next = next;
        }
        if next != NIL {
            self.leaves[next as usize].prev = prev;
        }
        self.free_leaves.push(leaf);
        self.leaf_count -= 1;
        self.detach(parent, leaf);
        self.collapse_root();
    }

    fn detach(&mut self, node: NodeId, child: NodeId) {
        let inner = &mut self.inners[node as usize];
        if let Some(i) = inner.children.iter().position(|&c| c == child) {
            inner.children.remove(i);
            inner.sums.remove(i);
        }
        if inner.children.is_empty() {
            let parent = inner.parent;
            self.free_inners.push(node);
            if parent != NIL {
                self.detach(parent, node);
            }
        } else {
            self.refresh_inner(node);
        }
    }

    fn collapse_root(&mut self) {
        while self.height > 0 && self.inners[self.root as usize].children.len() == 1 {
            let child = self.inners[self.root as usize].children[0];
            self.free_inners.push(self.root);
            self.height -= 1;
            self.set_parent(child, NIL, self.height);
            self.root = child;
        }
    }

    /// Waiting until leaves average below a quarter full amortizes the rebuild over removals.
    fn compact_if_sparse(&mut self) {
        if self.leaf_count > 4 && self.len < self.leaf_count * LEAF_CAP / 4 {
            let mut entries = Vec::with_capacity(self.len);
            let mut leaf = self.first_leaf();
            while leaf != NIL {
                let node = &mut self.leaves[leaf as usize];
                entries.extend(node.entries.drain(..));
                leaf = node.next;
            }
            self.build(entries);
        }
    }

    fn build(&mut self, entries: Vec<Entry<P>>) {
        self.leaves.clear();
        self.inners.clear();
        self.free_leaves.clear();
        self.free_inners.clear();
        self.len = entries.len();
        let count = entries.len().div_ceil(LEAF_FILL).max(1);
        let per = entries.len().div_ceil(count).max(1);
        let mut entries = entries.into_iter();
        let mut level: Vec<(NodeId, Summary)> = Vec::with_capacity(count);
        for i in 0..count {
            let chunk: Entries<P> = entries.by_ref().take(per).collect();
            let id = to_u32(i);
            if let Some(moves) = self.moves.as_mut() {
                moves.extend(chunk.iter().map(|e| (e.payload.clone(), id)));
            }
            let sum = Summary::of_entries(&chunk);
            self.leaves.push(Leaf {
                parent: NIL,
                prev: if i == 0 { NIL } else { id - 1 },
                next: if i + 1 == count { NIL } else { id + 1 },
                entries: chunk,
            });
            level.push((id, sum));
        }
        self.leaf_count = count;
        self.height = 0;
        while level.len() > 1 {
            let groups = level.len().div_ceil(INNER_FILL);
            let per = level.len().div_ceil(groups);
            let mut above = Vec::with_capacity(groups);
            for group in level.chunks(per) {
                let id = to_u32(self.inners.len());
                let sums: Sums = group.iter().map(|&(_, sum)| sum).collect();
                let sum = Summary::of_children(&sums);
                self.inners.push(Inner {
                    parent: NIL,
                    children: group.iter().map(|&(child, _)| child).collect(),
                    sums,
                });
                for &(child, _) in group {
                    self.set_parent(child, id, self.height);
                }
                above.push((id, sum));
            }
            level = above;
            self.height += 1;
        }
        self.root = level.first().map_or(0, |&(root, _)| root);
    }

    fn first_leaf(&self) -> NodeId {
        let mut node = self.root;
        for _ in 0..self.height {
            node = self.inners[node as usize].children[0];
        }
        node
    }

    fn alloc_leaf(&mut self, leaf: Leaf<P>) -> NodeId {
        self.leaf_count += 1;
        match self.free_leaves.pop() {
            Some(id) => {
                self.leaves[id as usize] = leaf;
                id
            }
            None => {
                self.leaves.push(leaf);
                to_u32(self.leaves.len() - 1)
            }
        }
    }

    fn alloc_inner(&mut self, inner: Inner) -> NodeId {
        match self.free_inners.pop() {
            Some(id) => {
                self.inners[id as usize] = inner;
                id
            }
            None => {
                self.inners.push(inner);
                to_u32(self.inners.len() - 1)
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct Iter<'a, P> {
    tree: &'a Tree<P>,
    leaf: NodeId,
    index: usize,
    /// The start of the entry before `index`.
    start: Pos,
}

impl<'a, P> Iterator for Iter<'a, P> {
    type Item = (Range<Pos>, Loc, &'a P);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let leaf = self.tree.leaves.get(self.leaf as usize)?;
            if let Some(entry) = leaf.entries.get(self.index) {
                self.start += entry.delta as usize;
                let loc = Loc {
                    leaf: self.leaf,
                    index: self.index,
                };
                self.index += 1;
                return Some((self.start..self.start + entry.len as usize, loc, &entry.payload));
            }
            self.leaf = leaf.next;
            self.index = 0;
        }
    }
}
