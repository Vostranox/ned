// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Region undo walks the log on demand. Each step contributes at most one group of whole
//! edits, rebased through skipped edits that left their text intact. An empty region
//! takes entire steps, skipping those whose combined inverse makes no text edits.

use std::ops::Range;
use std::sync::Arc;
use std::time::SystemTime;

use ned_base::{Pos, Version};

use super::log::{Step, StepKind};
use super::node::{Edge, Part};
use super::plan::compose_all;
use super::{Chain, HistoryPolicy, NodeIx, Plan, Proposal, RegionUndoError, UndoTree};
use crate::change::{Assoc, ChangeSet};
use crate::select::{RegionState, SelSnapshot, Selection};

#[derive(Clone, Debug)]
pub(crate) struct RegionChain {
    builder: Builder,
    next: usize,
    /// The walk looks at the step before this log index next; it ends at the log's floor.
    walk: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct RegionNode {
    changes: Arc<ChangeSet>,
    inverse: Arc<ChangeSet>,
    selections: SelSnapshot,
}

/// Each group applies to the text left by undoing the newer groups.
#[derive(Clone, Debug)]
struct Group {
    undo: ChangeSet,
    redo: ChangeSet,
    /// Use the leftmost edit of the oldest contributing change. If it deleted text with point
    /// at the end, restore point after that text. Whole steps use the leftmost edit overall.
    point: Pos,
}

struct Undone {
    at: Range<Pos>,
    removed: Arc<str>,
    inserted: Arc<str>,
    /// Whether the edit only deleted, with the cursor at the end of what it deleted.
    cursor_after: bool,
}

impl UndoTree {
    /// `n` counts groups, at least one. A chained undo continues the current chain even if
    /// it started as plain undo.
    pub fn plan_region(&mut self, r: Range<Pos>, n: usize, chained: bool) -> Result<Plan, RegionUndoError> {
        self.proposal = None;
        if self.policy == HistoryPolicy::None {
            return Err(RegionUndoError::NoFurtherForRegion);
        }
        if chained {
            match self.chain {
                Chain::Region(_) => return self.continue_region(n),
                Chain::Exhausted => return Err(RegionUndoError::NoFurtherForRegion),
                Chain::Plain { resume } => {
                    return self
                        .plan_back(resume, n)
                        .ok_or(RegionUndoError::NoFurtherForRegion);
                }
                Chain::None => {}
            }
        }
        self.in_region = true;
        if !r.is_empty() && r.end <= self.prefix {
            self.chain = Chain::Exhausted;
            return Err(RegionUndoError::NoFurtherForRegion);
        }
        let r = r.start.saturating_sub(self.prefix)..r.end.saturating_sub(self.prefix);
        // The walk looks at each node's change as one, whatever merged into it.
        self.settle(self.current);
        let chain = RegionChain {
            builder: Builder::new(&r, self.len_at(self.current)),
            next: 0,
            walk: self.log.end(),
        };
        self.chain = Chain::Region(Box::new(chain));
        self.continue_region(n)
    }

    /// Controls the echo through redo. Either entry point can continue either kind of chain.
    pub fn in_region(&self) -> bool {
        self.in_region
    }

    /// Even reversing an entire commit creates a new node, so check the steps in the chain.
    pub fn region_undid(&self, node: NodeIx) -> bool {
        let Chain::Region(chain) = &self.chain else {
            return false;
        };
        chain.builder.groups[..chain.next]
            .iter()
            .any(|(step, _)| step.kind == StepKind::Commit && step.to == node)
    }

    /// The earlier state whose text an empty-region undo restored. A selective
    /// undo has no such state because it can leave edits out.
    pub fn region_restored(&self) -> Option<NodeIx> {
        let Chain::Region(chain) = &self.chain else {
            return None;
        };
        let (step, _) = chain.builder.groups[..chain.next].last()?;
        chain.builder.whole.then_some(step.from)
    }

    pub(super) fn continue_region(&mut self, n: usize) -> Result<Plan, RegionUndoError> {
        let Chain::Region(mut chain) = std::mem::replace(&mut self.chain, Chain::Exhausted) else {
            return Err(RegionUndoError::NoFurtherForRegion);
        };
        let want = chain.next.saturating_add(n.max(1));
        self.extend_chain(&mut chain, want)?;
        let groups = &chain.builder.groups;
        let end = want.min(groups.len());
        let taken = groups.get(chain.next..end).unwrap_or(&[]);
        let (Some((first, _)), Some((_, last))) = (taken.first(), taken.last()) else {
            return Err(RegionUndoError::NoFurtherForRegion);
        };
        let changes = compose_all(taken.iter().map(|(_, g)| &g.undo)).unwrap_or_default();
        let inverse = compose_all(taken.iter().rev().map(|(_, g)| &g.redo)).unwrap_or_default();
        let (point, redo) = (last.point, chain.builder.whole && first.kind.undoes());
        let stale = changes.len_before() != self.len_at(self.current);
        self.chain = Chain::Region(chain);
        if stale {
            return Err(RegionUndoError::Stale);
        }
        let selections = one_cursor(point);
        let target = self.nodes.reserve().map_err(|_| RegionUndoError::Full)?;
        self.proposal = Some(Proposal::Region {
            target,
            next: end,
            node: Box::new(RegionNode {
                changes: Arc::new(changes.clone()),
                inverse: Arc::new(inverse),
                selections: selections.clone(),
            }),
        });
        Ok(self.absolute(Plan {
            changes,
            spans: Vec::new(),
            selections,
            target,
            region: true,
            redo,
            move_id: None,
        }))
    }

    fn extend_chain(&self, chain: &mut RegionChain, want: usize) -> Result<(), RegionUndoError> {
        while chain.builder.groups.len() < want && chain.walk > self.log.floor() {
            chain.walk -= 1;
            let Some(step) = self.log.get(chain.walk) else {
                break;
            };
            let parts = self.path_parts(step.from, step.to);
            chain.builder.step(&parts, step, self.cursor_before(step))?;
        }
        Ok(())
    }

    fn cursor_before(&self, step: Step) -> Option<Pos> {
        if step.kind != StepKind::Commit || self.parent_or_self(step.to) != step.from {
            return None;
        }
        let before = &self.edge(step.to)?.before;
        before.sels.get(before.primary).map(|s| s.head)
    }

    pub(super) fn finish_region(&mut self, target: NodeIx, next: usize, node: RegionNode, version: Version) {
        let from = self.current;
        let sels = (node.selections.mapped(&node.inverse), node.selections);
        let part = Part::new(node.changes, node.inverse, Vec::new(), Vec::new());
        let edge = Edge::new(part, version, None, SystemTime::now(), sels, None);
        self.add_node(target, edge);
        self.log.push(Step {
            from,
            to: target,
            kind: StepKind::Region,
        });
        self.current = target;
        if let Chain::Region(chain) = &mut self.chain {
            chain.next = next;
        }
    }
}

fn one_cursor(point: Pos) -> SelSnapshot {
    SelSnapshot {
        sels: Arc::from([Selection {
            head: point,
            mark: None,
            goal: None,
        }]),
        primary: 0,
        region: RegionState::Inactive,
        rect: false,
    }
}

/// Start combining skipped edits outside the region once the map grows past this size.
const MERGE_AT: usize = 32;

#[derive(Clone, Debug)]
struct Builder {
    whole: bool,
    start: Pos,
    /// The region's end in the text the next group applies to.
    end: Pos,
    /// Maps the text after the next step in the log to the text the next group applies to.
    left_out: Shape,
    merge_at: usize,
    len: usize,
    /// The groups found and the steps they undo, newest first.
    groups: Vec<(Step, Group)>,
}

impl Builder {
    fn new(r: &Range<Pos>, len: usize) -> Self {
        Self {
            whole: r.is_empty(),
            start: r.start,
            end: r.end,
            left_out: Shape::identity(len),
            merge_at: MERGE_AT,
            len,
            groups: Vec::new(),
        }
    }

    /// `parts` are in application order. `cursor` is the primary head before the commit.
    fn step(
        &mut self,
        parts: &[(Arc<ChangeSet>, Arc<ChangeSet>)],
        step: Step,
        cursor: Option<Pos>,
    ) -> Result<(), RegionUndoError> {
        if self.whole {
            let undo = compose_all(parts.iter().rev().map(|(_, inverse)| &**inverse));
            if let Some(undo) = undo
                && let Some(leftmost) = undo.edits().first()
            {
                let point = leftmost.at.start;
                let redo = compose_all(parts.iter().map(|(forward, _)| &**forward)).unwrap_or_default();
                self.groups.push((step, Group { undo, redo, point }));
            }
            return Ok(());
        }
        let mut undos: Vec<ChangeSet> = Vec::new();
        let mut redos: Vec<ChangeSet> = Vec::new();
        let mut point = None;
        for (forward, inverse) in parts.iter().rev() {
            if let Some(group) = self.part(forward, inverse, cursor)? {
                point = Some(group.point);
                undos.push(group.undo);
                redos.push(group.redo);
            }
        }
        if let Some(point) = point {
            let group = Group {
                undo: compose_all(&undos).unwrap_or_default(),
                redo: compose_all(redos.iter().rev()).unwrap_or_default(),
                point,
            };
            self.groups.push((step, group));
        }
        Ok(())
    }

    fn part(
        &mut self,
        forward: &ChangeSet,
        inverse: &ChangeSet,
        cursor: Option<Pos>,
    ) -> Result<Option<Group>, RegionUndoError> {
        // Composition can break the pairing between edits and their inverses. Skip the entire
        // change if we cannot identify the text to restore for every edit.
        let paired = forward.edits().len() == inverse.edits().len()
            && (0..forward.edits().len()).all(|i| inverse.edits()[i].at == forward.post_range(i));
        let mut taken: Vec<Undone> = Vec::new();
        let mut kept: Vec<(Pos, usize, usize)> = Vec::new();
        let mut left: Vec<(Range<Pos>, usize)> = Vec::new();
        // Work from the right so undoing an edit cannot shift the ones still to check.
        for (i, made) in forward.edits().iter().enumerate().rev() {
            if let Some(back) = inverse.edits().get(i).filter(|_| paired)
                && let Some(at) = self.locate(back.at.start, back.at.len())
            {
                self.end = self.end - at.len() + back.text.len();
                kept.push((back.at.start, back.at.len(), back.text.len()));
                taken.push(Undone {
                    at,
                    removed: Arc::clone(&back.text),
                    inserted: Arc::clone(&made.text),
                    cursor_after: made.text.is_empty() && cursor == Some(made.at.end),
                });
            } else {
                left.push((made.at.clone(), made.text.len()));
            }
        }
        let group = if taken.is_empty() {
            None
        } else {
            let group = Group::new(&taken, self.len)?;
            self.len = group.undo.len_after();
            Some(group)
        };
        left.reverse();
        let left = Shape::new(forward.len_before(), left);
        self.left_out = if kept.is_empty() {
            left.then(&self.left_out)
        } else {
            kept.reverse();
            // Undo `kept` on both sides of the map so its input matches the output of `left`.
            left.then(&self.left_out.undo_kept(&kept))
        };
        if self.left_out.edits.len() > self.merge_at {
            self.left_out = self.left_out.merge_outside(self.start, self.end);
            self.merge_at = 2 * self.left_out.edits.len() + MERGE_AT;
        }
        Ok(group)
    }

    /// Skipped edits at either edge stay outside. Restore deleted text after any later
    /// insertion at the same position.
    fn locate(&self, p: Pos, len: usize) -> Option<Range<Pos>> {
        if self.left_out.changes_inside(p, len) {
            return None;
        }
        let start = self.left_out.map(p, Assoc::After);
        let end = if len == 0 {
            start
        } else {
            self.left_out.map(p + len, Assoc::Before)
        };
        (self.start <= start && end <= self.end).then_some(start..end)
    }
}

impl Group {
    /// The group of `taken` (rightmost first) for a text of `len` bytes.
    fn new(taken: &[Undone], len: usize) -> Result<Self, RegionUndoError> {
        let mut undo = ChangeSet::builder(len);
        let mut redo_edits: Vec<(Range<Pos>, &str)> = Vec::with_capacity(taken.len());
        let mut previous_end = 0;
        let mut shift: isize = 0;
        for edit in taken.iter().rev() {
            if edit.at.start < previous_end || edit.at.end > len {
                return Err(RegionUndoError::Stale);
            }
            undo.replace(edit.at.clone(), &edit.removed);
            let start = edit.at.start.saturating_add_signed(shift);
            redo_edits.push((start..start + edit.removed.len(), &edit.inserted));
            shift += signed(edit.removed.len()) - signed(edit.at.len());
            previous_end = edit.at.end;
        }
        let undo = undo.build();
        let mut redo = ChangeSet::builder(undo.len_after());
        for (at, text) in redo_edits {
            redo.replace(at, text);
        }
        let point = taken.last().map_or(0, |edit| {
            if edit.cursor_after {
                edit.at.start + edit.removed.len()
            } else {
                edit.at.start
            }
        });
        Ok(Self {
            undo,
            redo: redo.build(),
            point,
        })
    }
}

fn signed(n: usize) -> isize {
    isize::try_from(n).unwrap_or(isize::MAX)
}

/// Maps positions as [`ChangeSet::map`] does without retaining text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Shape {
    /// Sorted, non-touching input ranges with their output lengths. An empty range denotes an insertion
    /// with nonzero output.
    edits: Vec<(Range<Pos>, usize)>,
    post: Vec<Pos>,
    len_before: usize,
    len_after: usize,
}

impl Shape {
    fn identity(len: usize) -> Self {
        Self {
            edits: Vec::new(),
            post: Vec::new(),
            len_before: len,
            len_after: len,
        }
    }

    fn new(len: usize, edits: impl IntoIterator<Item = (Range<Pos>, usize)>) -> Self {
        let mut merged: Vec<(Range<Pos>, usize)> = Vec::new();
        for (at, n) in edits {
            if at.is_empty() && n == 0 {
                continue;
            }
            match merged.last_mut() {
                Some(last) if last.0.end == at.start => {
                    last.0.end = at.end;
                    last.1 += n;
                }
                _ => merged.push((at, n)),
            }
        }
        let mut post = Vec::with_capacity(merged.len());
        let mut grown: isize = 0;
        for (at, n) in &merged {
            post.push(at.start.saturating_add_signed(grown));
            grown += signed(*n) - signed(at.len());
        }
        Self {
            edits: merged,
            post,
            len_before: len,
            len_after: len.saturating_add_signed(grown),
        }
    }

    fn map(&self, p: Pos, a: Assoc) -> Pos {
        let i = self.edits.partition_point(|(at, _)| at.end < p);
        match self.edits.get(i) {
            Some((at, n)) if at.start <= p => match a {
                Assoc::Before => self.post[i],
                Assoc::After => self.post[i] + n,
            },
            Some((at, _)) => self.post[i] - (at.start - p),
            None => p + self.len_after - self.len_before,
        }
    }

    /// Whether an edit changes text strictly inside `p..p + len`, or, for an empty range, covers `p`.
    fn changes_inside(&self, p: Pos, len: usize) -> bool {
        let i = self.edits.partition_point(|(at, _)| at.end <= p);
        self.edits.get(i).is_some_and(|(at, _)| {
            if len == 0 {
                at.start < p
            } else {
                at.start < p + len
            }
        })
    }

    /// Merge edits that touch or overlap in the intermediate text.
    fn then(&self, then: &Shape) -> Shape {
        let mut out: Vec<(Range<Pos>, usize)> = Vec::new();
        let (mut i, mut j) = (0, 0);
        // Subtract growth so far to map intermediate positions back to the input.
        let mut grown: isize = 0;
        loop {
            let start = match (self.post.get(i), then.edits.get(j)) {
                (None, None) => break,
                (Some(&b), None) => b,
                (None, Some((at, _))) => at.start,
                (Some(&b), Some((at, _))) => b.min(at.start),
            };
            let from = start.saturating_add_signed(-grown);
            let mut end = start;
            let mut produced: isize = 0;
            loop {
                if let Some((at, n)) = self.edits.get(i).filter(|_| self.post[i] <= end) {
                    end = end.max(self.post[i] + n);
                    grown += signed(*n) - signed(at.len());
                    i += 1;
                } else if let Some((at, m)) = then.edits.get(j).filter(|(at, _)| at.start <= end) {
                    end = end.max(at.end);
                    produced += signed(*m) - signed(at.len());
                    j += 1;
                } else {
                    break;
                }
            }
            let to = end.saturating_add_signed(-grown);
            let len = usize::try_from(signed(end - start) + produced).unwrap_or(0);
            out.push((from..to, len));
        }
        Shape::new(self.len_before, out)
    }

    /// `kept` lists (start, inserted length, removed length) in ascending order. As in
    /// [`Builder::locate`], restored text follows an insertion at the same position.
    /// A replacement starting there must include the restored length on both sides.
    fn undo_kept(&self, kept: &[(Pos, usize, usize)]) -> Shape {
        let mut k = 0;
        let mut shift: isize = 0;
        let mut edits = Vec::with_capacity(self.edits.len());
        for (at, n) in &self.edits {
            while let Some(&(_, len, removed)) = kept
                .get(k)
                .filter(|&&(p, len, _)| p + len <= at.start && !(len == 0 && p == at.start))
            {
                shift += signed(removed) - signed(len);
                k += 1;
            }
            let start = at.start.saturating_add_signed(shift);
            let (mut end, mut out) = (at.end.saturating_add_signed(shift), *n);
            while let Some(&(_, _, removed)) = kept.get(k).filter(|&&(p, len, _)| len == 0 && p == at.start) {
                if !at.is_empty() {
                    end += removed;
                    out += removed;
                }
                shift += signed(removed);
                k += 1;
            }
            edits.push((start..end, out));
        }
        let len = kept.iter().fold(self.len_before, |len, &(_, inserted, removed)| {
            len - inserted + removed
        });
        Shape::new(len, edits)
    }

    /// Only merge edits strictly outside the output region so both boundary mappings survive.
    fn merge_outside(&self, start: Pos, end: Pos) -> Shape {
        let out_end = |i: usize| self.post[i] + self.edits[i].1;
        let before = (0..self.edits.len()).take_while(|&i| out_end(i) < start).count();
        let after = (before..self.edits.len())
            .find(|&i| self.post[i] > end)
            .unwrap_or(self.edits.len());
        let merged = |range: Range<usize>| {
            let last = range.end.checked_sub(1).filter(|&last| last >= range.start)?;
            let input = self.edits[range.start].0.start..self.edits[last].0.end;
            Some((input, out_end(last) - self.post[range.start]))
        };
        let edits = merged(0..before)
            .into_iter()
            .chain(self.edits[before..after].iter().cloned())
            .chain(merged(after..self.edits.len()));
        Shape::new(self.len_before, edits)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    impl Shape {
        fn of(cs: &ChangeSet) -> Self {
            Shape::new(
                cs.len_before(),
                cs.edits().iter().map(|e| (e.at.clone(), e.text.len())),
            )
        }
    }

    fn change(len: usize, seeds: &[(usize, usize, usize)]) -> ChangeSet {
        let mut spans: Vec<(usize, usize, usize)> =
            seeds.iter().map(|&(s, l, n)| (s % (len + 1), l, n)).collect();
        spans.sort_unstable();
        let mut b = ChangeSet::builder(len);
        let mut end = 0;
        for (start, l, n) in spans {
            let start = start.max(end);
            let stop = (start + l).min(len);
            b.replace(start..stop, &"x".repeat(n));
            end = stop;
        }
        b.build()
    }

    fn seeds() -> impl Strategy<Value = Vec<(usize, usize, usize)>> {
        prop::collection::vec((0..40usize, 0..5usize, 0..4usize), 0..6)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1024))]

        #[test]
        fn a_composed_shape_maps_like_the_composed_change(a in seeds(), b in seeds(), len in 0..30usize) {
            let first = change(len, &a);
            let second = change(first.len_after(), &b);
            let shape = Shape::of(&first).then(&Shape::of(&second));
            let composed = first.compose(&second);
            prop_assert_eq!(&shape, &Shape::of(&composed));
            for p in 0..=len {
                for assoc in [Assoc::Before, Assoc::After] {
                    prop_assert_eq!(shape.map(p, assoc), composed.map(p, assoc));
                }
            }
        }

        #[test]
        fn merging_outside_keeps_what_lands_inside(
            a in seeds(),
            len in 0..40usize,
            region in (0..40usize, 0..20usize),
            unit in (0..45usize, 0..6usize),
        ) {
            let shape = Shape::of(&change(len, &a));
            let (start, end) = (region.0, region.0 + region.1);
            let merged = shape.merge_outside(start, end);
            let classify = |s: &Shape| {
                let (p, l) = (unit.0.min(len), unit.1.min(len - unit.0.min(len)));
                if s.changes_inside(p, l) {
                    return None;
                }
                let at = if l == 0 {
                    s.map(p, Assoc::Before)..s.map(p, Assoc::Before)
                } else {
                    s.map(p, Assoc::After)..s.map(p + l, Assoc::Before)
                };
                (start <= at.start && at.end <= end).then_some(at)
            };
            prop_assert_eq!(classify(&merged), classify(&shape));
        }
    }

    fn appended(n: usize) -> UndoTree {
        let mut tree = UndoTree::default();
        for i in 0..n {
            append(&mut tree, i).expect("recorded");
        }
        tree
    }

    fn append(tree: &mut UndoTree, i: usize) -> Result<NodeIx, super::super::HistoryFull> {
        let len = 2 * i;
        let mut changes = ChangeSet::builder(len);
        changes.insert(len, "ab");
        let mut inverse = ChangeSet::builder(len + 2);
        inverse.delete(len..len + 2);
        let mut version = ned_base::Version::ZERO;
        for _ in 0..=i {
            version = version.next();
        }
        let commit = super::super::Committed {
            changes: Arc::new(changes.build()),
            inverse: Arc::new(inverse.build()),
            spans: Vec::new(),
            version,
            command: None,
            time: SystemTime::UNIX_EPOCH,
        };
        tree.record(commit, None, one_cursor(len), one_cursor(len + 2))
    }

    fn starting_at(ix: u64) -> UndoTree {
        let root = NodeIx(ix);
        UndoTree {
            nodes: super::super::node::Nodes::restart_at(root),
            root,
            current: root,
            saved: Some(root),
            ..UndoTree::default()
        }
    }

    #[test]
    fn a_history_past_u32_max_keeps_distinct_steps() {
        let mut tree = starting_at(u64::from(u32::MAX) - 1);
        let made: Vec<NodeIx> = (0..3).map(|i| append(&mut tree, i).expect("recorded")).collect();
        let first = u64::from(u32::MAX);
        assert_eq!(made, [NodeIx(first), NodeIx(first + 1), NodeIx(first + 2)]);
        assert_eq!(tree.parent(made[2]), Some(made[1]));
        assert_eq!(tree.parent(made[1]), Some(made[0]));
        let plan = tree.plan_undo(1, false).expect("an undo");
        assert_eq!(plan.target, made[1], "one step back");
        assert_eq!(plan.changes.len_after(), 4);
    }

    #[test]
    fn the_last_node_index_ends_in_a_defined_error() {
        let mut tree = starting_at(u64::MAX - 1);
        let last = append(&mut tree, 0).expect("the last index");
        assert_eq!(last, NodeIx(u64::MAX));
        assert_eq!(
            tree.plan_region(0..2, 1, false).map(|plan| plan.target),
            Err(RegionUndoError::Full),
            "no index for an undo in region"
        );
        assert_eq!(append(&mut tree, 1), Err(super::super::HistoryFull));
        assert_eq!(
            tree.current(),
            NodeIx(u64::MAX),
            "the history started over at the text"
        );
        assert!(tree.plan_undo(1, false).is_none(), "nothing before can be undone");
        assert!(tree.modified(), "the saved state is no longer known");
    }

    fn walked(tree: &UndoTree) -> usize {
        match &tree.chain {
            Chain::Region(chain) => tree.log.end() - chain.walk,
            _ => usize::MAX,
        }
    }

    #[test]
    fn a_region_chain_walks_back_only_as_far_as_its_plans_need() {
        let mut tree = appended(10_000);
        let newest = tree.current();
        let previous = tree.parent(newest).unwrap();
        let len = 20_000;
        let plan = tree.plan_region(len - 4..len, 1, false).unwrap();
        assert!(!tree.region_undid(newest), "the plan has not run");
        assert_eq!(plan.changes.len_after(), len - 2);
        assert_eq!(walked(&tree), 1, "the newest step holds the newest group");
        tree.finish(&plan, ned_base::Version(10_001));
        assert_eq!(tree.region_restored(), None, "the undo was selective");
        assert!(tree.region_undid(newest));
        assert!(!tree.region_undid(previous));
        let plan = tree.plan_region(0..0, 1, true).unwrap();
        assert_eq!(plan.changes.len_after(), len - 4);
        assert_eq!(walked(&tree), 3, "one step below the last one it took");
        tree.finish(&plan, ned_base::Version(10_002));
        assert!(tree.region_undid(previous));
        assert_eq!(
            tree.plan_region(0..0, 1, true).err(),
            Some(RegionUndoError::NoFurtherForRegion)
        );
        assert_eq!(
            walked(&tree),
            usize::MAX,
            "the chain ran out at the region's start"
        );
    }

    #[test]
    fn undoing_kept_edits_moves_the_edits_after_them() {
        let shape = Shape::new(20, [(2..2, 3), (10..12, 0)]);
        let undone = shape.undo_kept(&[(4, 2, 5)]);
        assert_eq!(undone.edits, [(2..2, 3), (13..15, 0)]);
        assert_eq!(undone.len_before, 23);
        let deletion = Shape::new(20, [(4..4, 1), (8..8, 1)]).undo_kept(&[(4, 0, 2)]);
        assert_eq!(
            deletion.edits,
            [(4..4, 1), (10..10, 1)],
            "a deletion comes back after what was inserted there"
        );
        let replaced = Shape::new(20, [(4..6, 1), (8..8, 1)]).undo_kept(&[(4, 0, 2)]);
        assert_eq!(
            replaced.edits,
            [(4..8, 3), (10..10, 1)],
            "and after what replaced the text after it"
        );
    }
}
