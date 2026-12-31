// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::Arc;
use std::time::SystemTime;

use ned_base::{CommandId, Version};
use smallvec::SmallVec;

use super::{HistoryFull, MergeKey, NodeIx};
use crate::change::ChangeSet;
use crate::select::{SelSnapshot, Selection};
use crate::span::SpanOp;

/// What one edit of a change set costs besides its text.
const EDIT_BYTES: usize = 48;

/// Estimated cost of one span patch against the history limit.
const PATCH_BYTES: usize = 160;

const NODE_BYTES: usize = size_of::<Option<Node>>() + size_of::<Edge>();

#[derive(Clone, Debug, Default)]
pub(crate) struct Node {
    pub(crate) parent: Option<NodeIx>,
    /// Depth stays relative to the original root so pruning preserves depth differences.
    pub(crate) depth: u64,
    pub(crate) children: SmallVec<[NodeIx; 2]>,
    pub(crate) edge: Option<Box<Edge>>,
}

/// Pruning or abandoning a region plan leaves an empty slot. Children always have higher
/// indices than their parents, so advancing the root can discard every earlier slot.
#[derive(Clone, Debug)]
pub(crate) struct Nodes {
    slots: VecDeque<Option<Node>>,
    base: u64,
    len: usize,
    absent: Node,
}

impl Nodes {
    pub(crate) fn new() -> Self {
        Self {
            slots: VecDeque::from([Some(Node::default())]),
            base: 0,
            len: 1,
            absent: Node::default(),
        }
    }

    /// The node at `ix`; an index that is not a node reads as a node without parent, children or edge.
    pub(crate) fn get(&self, ix: NodeIx) -> &Node {
        self.slot(ix).and_then(Option::as_ref).unwrap_or(&self.absent)
    }

    pub(crate) fn get_mut(&mut self, ix: NodeIx) -> Option<&mut Node> {
        let i = self.index(ix)?;
        self.slots.get_mut(i)?.as_mut()
    }

    pub(crate) fn contains(&self, ix: NodeIx) -> bool {
        self.slot(ix).is_some_and(Option::is_some)
    }

    pub(crate) fn reserve(&mut self) -> Result<NodeIx, HistoryFull> {
        let next = u64::try_from(self.slots.len())
            .ok()
            .and_then(|len| self.base.checked_add(len))
            .ok_or(HistoryFull)?;
        self.slots.push_back(None);
        Ok(NodeIx(next))
    }

    pub(crate) fn last(&self) -> NodeIx {
        let after_first = u64::try_from(self.slots.len().saturating_sub(1)).unwrap_or(u64::MAX);
        NodeIx(self.base.saturating_add(after_first))
    }

    pub(crate) fn restart_at(ix: NodeIx) -> Self {
        Self {
            slots: VecDeque::from([Some(Node::default())]),
            base: ix.0,
            len: 1,
            absent: Node::default(),
        }
    }

    pub(crate) fn insert(&mut self, ix: NodeIx, node: Node) {
        if let Some(i) = self.index(ix)
            && let Some(slot) = self.slots.get_mut(i)
            && slot.is_none()
        {
            *slot = Some(node);
            self.len += 1;
        }
    }

    pub(crate) fn remove(&mut self, ix: NodeIx) -> Option<Node> {
        let i = self.index(ix)?;
        let node = self.slots.get_mut(i)?.take()?;
        self.len -= 1;
        while self.slots.len() > 1 && self.slots.front().is_some_and(Option::is_none) {
            self.slots.pop_front();
            self.base += 1;
        }
        Some(node)
    }

    pub(crate) fn made(&self) -> usize {
        usize::try_from(self.base)
            .unwrap_or(usize::MAX)
            .saturating_add(self.slots.len())
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn offset(&self, ix: NodeIx) -> Option<usize> {
        let i = self.index(ix)?;
        (i < self.slots.len()).then_some(i)
    }

    pub(crate) fn span(&self) -> usize {
        self.slots.len()
    }

    fn slot(&self, ix: NodeIx) -> Option<&Option<Node>> {
        self.slots.get(self.index(ix)?)
    }

    fn index(&self, ix: NodeIx) -> Option<usize> {
        usize::try_from(ix.0.checked_sub(self.base)?).ok()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Edge {
    /// Parts are oldest first. Joining the last two like a binary counter limits copying
    /// to O(log n) per byte even for an unlimited stream of segments.
    pub(crate) parts: SmallVec<[Part; 1]>,
    pub(crate) version: Version,
    pub(crate) command: Option<CommandId>,
    pub(crate) time: SystemTime,
    pub(crate) before: SelSnapshot,
    pub(crate) after: SelSnapshot,
    pub(crate) merge: Option<MergeKey>,
    /// How many commits the node holds. The largest amalgamation limit allows 255 more after the first.
    pub(crate) commands: u16,
    pub(crate) bytes: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct Part {
    pub(crate) changes: Arc<ChangeSet>,
    pub(crate) inverse: Arc<ChangeSet>,
    /// The inverses of its span operations, newest last, in its pre-image.
    pub(crate) spans: Vec<SpanOp>,
    /// The span operations that redo its span changes, in order, in its post-image.
    pub(crate) redo_spans: Vec<SpanOp>,
    commits: u32,
    bytes: usize,
}

impl Part {
    pub(crate) fn new(
        changes: Arc<ChangeSet>,
        inverse: Arc<ChangeSet>,
        spans: Vec<SpanOp>,
        redo_spans: Vec<SpanOp>,
    ) -> Self {
        let bytes =
            change_bytes(&changes) + change_bytes(&inverse) + spans_bytes(&spans) + spans_bytes(&redo_spans);
        Self {
            changes,
            inverse,
            spans,
            redo_spans,
            commits: 1,
            bytes,
        }
    }

    /// This part, then `next`: `next`'s span inverses move into this part's pre-image, this part's forward
    /// operations into `next`'s post-image.
    fn then(self, next: Part) -> Part {
        let mut spans = self.spans;
        spans.extend(
            next.spans
                .iter()
                .map(|op| op.map(&self.inverse))
                .filter(|op| !op.is_empty()),
        );
        let mut redo_spans: Vec<SpanOp> = self
            .redo_spans
            .iter()
            .map(|op| op.map(&next.changes))
            .filter(|op| !op.is_empty())
            .collect();
        redo_spans.extend(next.redo_spans);
        let mut joined = Part::new(
            Arc::new(self.changes.compose(&next.changes)),
            Arc::new(next.inverse.compose(&self.inverse)),
            spans,
            redo_spans,
        );
        joined.commits = self.commits.saturating_add(next.commits);
        joined
    }
}

impl Edge {
    pub(crate) fn new(
        part: Part,
        version: Version,
        command: Option<CommandId>,
        time: SystemTime,
        (before, after): (SelSnapshot, SelSnapshot),
        merge: Option<MergeKey>,
    ) -> Self {
        let mut edge = Self {
            parts: SmallVec::new(),
            version,
            command,
            time,
            before,
            after,
            merge,
            commands: 1,
            bytes: 0,
        };
        edge.parts.push(part);
        edge.bytes = edge.count();
        edge
    }

    /// The caller must recount [`Edge::bytes`] after a push.
    pub(crate) fn push(&mut self, part: Part) {
        self.parts.push(part);
        while let [.., older, newer] = self.parts.as_slice()
            && older.commits <= newer.commits
        {
            self.join_last();
        }
    }

    /// Joins every part into one, newest first, so each byte is copied about once more.
    pub(crate) fn settle(&mut self) {
        while self.parts.len() > 1 {
            self.join_last();
        }
    }

    fn join_last(&mut self) {
        if let (Some(newer), Some(older)) = (self.parts.pop(), self.parts.pop()) {
            self.parts.push(older.then(newer));
        }
    }

    pub(crate) fn len_before(&self) -> usize {
        self.parts.first().map_or(0, |part| part.changes.len_before())
    }

    pub(crate) fn len_after(&self) -> usize {
        self.parts.last().map_or(0, |part| part.changes.len_after())
    }

    pub(crate) fn count(&self) -> usize {
        NODE_BYTES
            + self.parts.iter().map(|part| part.bytes).sum::<usize>()
            + (self.before.sels.len() + self.after.sels.len()) * size_of::<Selection>()
    }
}

fn change_bytes(cs: &ChangeSet) -> usize {
    cs.edits().iter().map(|e| e.text.len() + EDIT_BYTES).sum()
}

fn spans_bytes(ops: &[SpanOp]) -> usize {
    ops.iter().map(|op| op.patches.len() * PATCH_BYTES).sum()
}
