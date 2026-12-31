// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Undo to the common ancestor, then redo to the target. Map each span operation through
//! the rest of the path so it applies after the entire text change.

use std::borrow::Cow;
use std::sync::Arc;

use super::node::{Edge, Node, Part};
use super::{NodeIx, UndoTree};
use crate::change::ChangeSet;
use crate::select::{RegionState, SelSnapshot};
use crate::span::SpanOp;

pub(super) struct Leg<'a> {
    pub(super) changes: Cow<'a, ChangeSet>,
    pub(super) spans: Vec<SpanOp>,
}

impl<'a> Leg<'a> {
    pub(super) fn plain(changes: &'a ChangeSet) -> Self {
        Self {
            changes: Cow::Borrowed(changes),
            spans: Vec::new(),
        }
    }

    fn then(mut self, next: Leg<'a>) -> Leg<'a> {
        map_ops(&mut self.spans, &next.changes);
        self.spans.extend(next.spans);
        Leg {
            changes: Cow::Owned(self.changes.compose(&next.changes)),
            spans: self.spans,
        }
    }
}

/// Pairwise composition avoids quadratic copying on long jumps.
pub(super) fn compose_legs(mut legs: Vec<Leg<'_>>) -> Option<(ChangeSet, Vec<SpanOp>)> {
    while legs.len() > 1 {
        let mut joined = Vec::with_capacity(legs.len().div_ceil(2));
        let mut pairs = legs.into_iter();
        while let Some(first) = pairs.next() {
            joined.push(match pairs.next() {
                Some(second) => first.then(second),
                None => first,
            });
        }
        legs = joined;
    }
    legs.pop().map(|leg| (leg.changes.into_owned(), leg.spans))
}

pub(super) fn compose_all<'a>(changes: impl IntoIterator<Item = &'a ChangeSet>) -> Option<ChangeSet> {
    compose_legs(changes.into_iter().map(Leg::plain).collect()).map(|(changes, _)| changes)
}

impl UndoTree {
    pub(super) fn path(&self, from: NodeIx, to: NodeIx) -> (ChangeSet, Vec<SpanOp>) {
        let meet = self.common_ancestor(from, to);
        let mut legs: Vec<Leg<'_>> = Vec::new();
        let mut at = from;
        while at != meet && self.parent_or_self(at) != at {
            if let Some(edge) = self.edge(at) {
                legs.extend(edge.parts.iter().rev().map(|part| Leg {
                    changes: Cow::Borrowed(&*part.inverse),
                    spans: part.spans.iter().rev().cloned().collect(),
                }));
            }
            at = self.parent_or_self(at);
        }
        for ix in self.down(meet, to) {
            if let Some(edge) = self.edge(ix) {
                legs.extend(edge.parts.iter().map(|part| Leg {
                    changes: Cow::Borrowed(&*part.changes),
                    spans: part.redo_spans.clone(),
                }));
            }
        }
        compose_legs(legs).unwrap_or_else(|| (ChangeSet::empty(self.len_at(from)), Vec::new()))
    }

    /// Each pair holds a change in traversal order and its inverse.
    pub(super) fn path_parts(&self, from: NodeIx, to: NodeIx) -> Vec<(Arc<ChangeSet>, Arc<ChangeSet>)> {
        let meet = self.common_ancestor(from, to);
        let mut parts = Vec::new();
        let mut at = from;
        while at != meet && self.parent_or_self(at) != at {
            if let Some(edge) = self.edge(at) {
                parts.extend(
                    edge.parts
                        .iter()
                        .rev()
                        .map(|part: &Part| (Arc::clone(&part.inverse), Arc::clone(&part.changes))),
                );
            }
            at = self.parent_or_self(at);
        }
        for ix in self.down(meet, to) {
            if let Some(edge) = self.edge(ix) {
                parts.extend(
                    edge.parts
                        .iter()
                        .map(|part| (Arc::clone(&part.changes), Arc::clone(&part.inverse))),
                );
            }
        }
        parts
    }

    fn down(&self, top: NodeIx, to: NodeIx) -> Vec<NodeIx> {
        let mut down = Vec::new();
        let mut at = to;
        while at != top && self.parent_or_self(at) != at {
            down.push(at);
            at = self.parent_or_self(at);
        }
        down.reverse();
        down
    }

    /// Returning to an ancestor restores the selections just before the commit that left it.
    pub(super) fn arrival(&self, from: NodeIx, to: NodeIx) -> SelSnapshot {
        if from != to && self.is_ancestor(to, from) {
            let mut child = from;
            while self.parent_or_self(child) != to && self.parent_or_self(child) != child {
                child = self.parent_or_self(child);
            }
            if let Some(edge) = self.edge(child) {
                return edge.before.clone();
            }
        }
        self.resting_selections(to)
    }

    /// The selections a node was left with: after its commit, or for the root, before its first child.
    fn resting_selections(&self, ix: NodeIx) -> SelSnapshot {
        if let Some(edge) = self.edge(ix) {
            return edge.after.clone();
        }
        self.node(ix)
            .children
            .first()
            .and_then(|&child| self.edge(child))
            .map_or_else(no_selections, |edge| edge.before.clone())
    }

    /// Until the first commit the root length is unknown, but an empty change fits any text.
    pub(super) fn len_at(&self, ix: NodeIx) -> usize {
        match self.edge(ix) {
            Some(edge) => edge.len_after(),
            None => self
                .node(ix)
                .children
                .first()
                .and_then(|&child| self.edge(child))
                .map_or(0, Edge::len_before),
        }
    }

    fn common_ancestor(&self, a: NodeIx, b: NodeIx) -> NodeIx {
        let (mut a, mut b) = (a, b);
        while self.node(a).depth > self.node(b).depth {
            a = self.parent_or_self(a);
        }
        while self.node(b).depth > self.node(a).depth {
            b = self.parent_or_self(b);
        }
        while a != b && (self.parent_or_self(a) != a || self.parent_or_self(b) != b) {
            a = self.parent_or_self(a);
            b = self.parent_or_self(b);
        }
        a
    }

    /// Whether both nodes are live and the first is the second or one of its ancestors.
    pub fn is_ancestor(&self, ancestor: NodeIx, of: NodeIx) -> bool {
        if !self.live(ancestor) || !self.live(of) {
            return false;
        }
        let mut at = of;
        while self.node(at).depth > self.node(ancestor).depth {
            at = self.parent_or_self(at);
        }
        at == ancestor
    }

    pub(super) fn node(&self, ix: NodeIx) -> &Node {
        self.nodes.get(ix)
    }

    pub(super) fn edge(&self, ix: NodeIx) -> Option<&Edge> {
        self.node(ix).edge.as_deref()
    }

    pub(super) fn parent_or_self(&self, ix: NodeIx) -> NodeIx {
        self.node(ix).parent.unwrap_or(ix)
    }

    pub(super) fn live(&self, ix: NodeIx) -> bool {
        self.nodes.contains(ix)
    }
}

fn map_ops(ops: &mut Vec<SpanOp>, cs: &ChangeSet) {
    if cs.is_empty() || ops.is_empty() {
        return;
    }
    for op in ops.iter_mut() {
        *op = op.map(cs);
    }
    ops.retain(|op| !op.is_empty());
}

fn no_selections() -> SelSnapshot {
    SelSnapshot {
        sels: Arc::from([]),
        primary: 0,
        region: RegionState::Inactive,
        rect: false,
    }
}
