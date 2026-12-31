// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Prune by the newest log step that reaches each branch. Move the root no further
//! than the current node's parent so the current commit stays undoable.

use smallvec::SmallVec;

use super::log::STEP_BYTES;
use super::node::Edge;
use super::{NodeIx, Proposal, UndoTree};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UndoLimits {
    pub max_bytes: usize,
    /// Counts commands after the first, so the default of 20 allows 21 commands per node.
    pub amalgamate: u8,
}

impl Default for UndoLimits {
    fn default() -> Self {
        Self {
            max_bytes: 32 << 20,
            amalgamate: 20,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Unit {
    age: Option<usize>,
    kind: UnitKind,
}

#[derive(Clone, Copy, Debug)]
enum UnitKind {
    Branch(NodeIx),
    Root(NodeIx),
}

impl UndoTree {
    /// Prunes the history above its byte limit. The target of three quarters leaves room for growth
    /// between walks of the whole tree, unless the current commit alone is too large.
    pub(super) fn enforce_limits(&mut self) {
        if self.bytes() <= self.limits.max_bytes {
            return;
        }
        let goal = self.limits.max_bytes - self.limits.max_bytes / 4;
        let mut dropped: Vec<Box<Edge>> = Vec::new();
        for unit in self.units() {
            // Even below the goal, drop what no kept step reaches. The next pass would take it first.
            let unreached = unit.age.is_none_or(|age| age < self.log.floor());
            if self.bytes() <= goal && !unreached {
                break;
            }
            match unit.kind {
                UnitKind::Branch(top) => self.prune_subtree(top, &mut dropped),
                UnitKind::Root(next) => self.move_root(next, &mut dropped),
            }
            if let Some(age) = unit.age {
                self.log.raise_floor(age + 1);
            }
        }
        let excess = self.bytes().saturating_sub(goal);
        if excess > 0 {
            // Redo pops the undo step. Keep the preceding step for the next plain undo,
            // even when the commit alone exceeds the limit.
            let keep = 1 + usize::from(self.can_redo());
            let steps = excess
                .div_ceil(STEP_BYTES)
                .min(self.log.len().saturating_sub(keep));
            self.log.raise_floor(self.log.floor() + steps);
        }
        self.forget_pruned();
        debug_assert!(
            self.log
                .oldest_first()
                .all(|(_, step)| self.live(step.from) && self.live(step.to)),
            "a step kept reaches a pruned node"
        );
        if !dropped.is_empty() {
            ned_base::reaper::defer_drop(dropped);
        }
    }

    /// Each root move includes everything dropped by earlier moves when computing its age.
    fn units(&self) -> Vec<Unit> {
        let own = self.own_ages();
        let span = self.nodes.span();
        let mut protected = vec![false; span];
        // Off the paths, by the node they hang from: (parent, child).
        let mut hanging: Vec<(NodeIx, NodeIx)> = Vec::new();
        let trunk = self.walk_up(Some(self.current), &mut protected, &mut hanging);
        // Moving past a preview's fork or the last undo's fork would cut off the return path.
        let mut root_limit = self.current;
        let redo = self
            .log
            .last()
            .filter(|step| step.kind.undoes())
            .map(|step| step.from);
        let previews = self.previews.iter().filter_map(|pin| pin.upgrade().map(|ix| *ix));
        for origin in previews.chain(redo) {
            let branch = self.walk_up(Some(origin), &mut protected, &mut hanging);
            let fork = branch
                .first()
                .and_then(|&ix| self.node(ix).parent)
                .unwrap_or(origin);
            root_limit = root_limit.min(fork);
        }
        // The saved path hangs from the trunk where it forks, so moving the root past there drops it.
        self.walk_up(self.saved, &mut protected, &mut hanging);
        let mut dropped_at: Vec<Option<usize>> = vec![None; span];
        let mut branches = Vec::new();
        for (parent, child) in hanging {
            let (Some(p), Some(c)) = (self.nodes.offset(parent), self.nodes.offset(child)) else {
                continue;
            };
            let age = self.subtree_age(child, &own);
            dropped_at[p] = dropped_at[p].max(age);
            if !protected[c] {
                branches.push(Unit {
                    age,
                    kind: UnitKind::Branch(child),
                });
            }
        }
        branches.sort_by_key(|unit| unit.age);
        let mut moves = Vec::with_capacity(trunk.len().saturating_sub(2));
        let mut reached = None;
        for pair in trunk.windows(2).take(trunk.len().saturating_sub(2)) {
            let (old, next) = (pair[0], pair[1]);
            if next > root_limit {
                break;
            }
            if let Some(o) = self.nodes.offset(old) {
                reached = reached.max(own[o]).max(dropped_at[o]);
            }
            moves.push(Unit {
                age: reached,
                kind: UnitKind::Root(next),
            });
        }
        // On ties prune branches first, since moving the root can take those branches with it.
        oldest_first(branches, moves)
    }

    /// Newest step starting or ending at each node slot.
    fn own_ages(&self) -> Vec<Option<usize>> {
        let mut own = vec![None; self.nodes.span()];
        for (i, step) in self.log.oldest_first() {
            for ix in [step.from, step.to] {
                if let Some(at) = self.nodes.offset(ix) {
                    own[at] = Some(i);
                }
            }
        }
        own
    }

    /// The newest step that starts or ends at `top` or below it.
    fn subtree_age(&self, top: NodeIx, own: &[Option<usize>]) -> Option<usize> {
        let mut age = None;
        let mut stack = vec![top];
        while let Some(ix) = stack.pop() {
            if let Some(i) = self.nodes.offset(ix) {
                age = age.max(own[i]);
            }
            stack.extend(self.node(ix).children.iter().copied());
        }
        age
    }

    /// Returns the unprotected part of the path root first and collects off-path children.
    fn walk_up(
        &self,
        from: Option<NodeIx>,
        protected: &mut [bool],
        hanging: &mut Vec<(NodeIx, NodeIx)>,
    ) -> Vec<NodeIx> {
        let mut path = Vec::new();
        let mut below: Option<NodeIx> = None;
        let mut at = from;
        while let Some(ix) = at
            && let Some(i) = self.nodes.offset(ix)
            && !protected[i]
        {
            protected[i] = true;
            path.push(ix);
            let node = self.node(ix);
            hanging.extend(
                node.children
                    .iter()
                    .filter(|&&child| Some(child) != below)
                    .map(|&child| (ix, child)),
            );
            below = Some(ix);
            at = node.parent;
        }
        path.reverse();
        path
    }

    #[expect(
        clippy::vec_box,
        reason = "the edges leave their nodes boxed; unboxing them would copy each only to drop it"
    )]
    fn prune_subtree(&mut self, top: NodeIx, dropped: &mut Vec<Box<Edge>>) {
        if let Some(parent) = self.node(top).parent
            && let Some(node) = self.nodes.get_mut(parent)
        {
            node.children.retain(|c| *c != top);
        }
        let mut doomed = vec![top];
        while let Some(ix) = doomed.pop() {
            let Some(node) = self.nodes.remove(ix) else {
                continue;
            };
            doomed.extend(node.children);
            if let Some(edge) = node.edge {
                self.bytes = self.bytes.saturating_sub(edge.bytes);
                dropped.push(edge);
            }
            if self.saved == Some(ix) {
                self.saved = None;
            }
        }
    }

    #[expect(
        clippy::vec_box,
        reason = "the edges leave their nodes boxed; unboxing them would copy each only to drop it"
    )]
    fn move_root(&mut self, next: NodeIx, dropped: &mut Vec<Box<Edge>>) {
        let old = self.root;
        let others: SmallVec<[NodeIx; 2]> = self
            .node(old)
            .children
            .iter()
            .copied()
            .filter(|&child| child != next)
            .collect();
        for other in others {
            self.prune_subtree(other, dropped);
        }
        self.nodes.remove(old);
        if self.saved == Some(old) {
            self.saved = None;
        }
        if let Some(node) = self.nodes.get_mut(next) {
            node.parent = None;
            if let Some(edge) = node.edge.take() {
                self.bytes = self.bytes.saturating_sub(edge.bytes);
                dropped.push(edge);
            }
        }
        self.root = next;
    }

    fn forget_pruned(&mut self) {
        let nodes = &self.nodes;
        self.visits.retain(|(_, node)| nodes.contains(*node));
        if let Some(Proposal::Move { target, .. }) = &self.proposal
            && !self.live(*target)
        {
            self.proposal = None;
        }
    }
}

fn oldest_first(first: Vec<Unit>, second: Vec<Unit>) -> Vec<Unit> {
    let mut out = Vec::with_capacity(first.len() + second.len());
    let mut second = second.into_iter().peekable();
    for unit in first {
        while let Some(earlier) = second.next_if(|other| other.age < unit.age) {
            out.push(earlier);
        }
        out.push(unit);
    }
    out.extend(second);
    out
}
