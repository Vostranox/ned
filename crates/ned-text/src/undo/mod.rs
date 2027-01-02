// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The tree stores buffer states. A separate log lets plain undo retrace moves without
//! adding nodes. Region undo creates a node when its plan finishes. Either undo entry
//! point can continue the active chain until a commit ends it.

pub mod limits;
pub mod log;
pub mod node;
pub mod plan;
pub mod region;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::SystemTime;

use ned_base::{CommandId, ErrorKind, InvocationId, Kinded, Version};
use smallvec::SmallVec;

pub use self::limits::UndoLimits;
use self::log::{Log, Step, StepKind};
use self::node::{Edge, Node, Nodes, Part};
use self::region::{RegionChain, RegionNode};
use crate::change::ChangeSet;
use crate::select::SelSnapshot;
use crate::span::SpanOp;

/// Keep recent version-to-node mappings so a save can finish after further edits.
const VISITS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MergeKey {
    /// Segment commits of one invocation; the second field is the background generation, so a
    /// backgrounded invocation starts a new node.
    Invocation(InvocationId, u32),
    /// The first run commits without a key. Subsequent runs can join it by command id.
    Amalgamate(CommandId),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HistoryPolicy {
    #[default]
    Record,
    None,
}

#[derive(Clone, Debug)]
pub struct Committed {
    pub changes: Arc<ChangeSet>,
    pub inverse: Arc<ChangeSet>,
    /// Span inverses are oldest first, mapped back through earlier edits into the text before `changes`.
    pub spans: Vec<SpanOp>,
    pub version: Version,
    pub command: Option<CommandId>,
    pub time: SystemTime,
}

impl Committed {
    fn relative_to(&mut self, prefix: usize, redo: &mut [SpanOp], after: &mut SelSnapshot) -> bool {
        let crosses = |cs: &ChangeSet| {
            cs.len_before() < prefix || cs.edits().first().is_some_and(|e| e.at.start < prefix)
        };
        if crosses(&self.changes) || crosses(&self.inverse) {
            return false;
        }
        self.changes = Arc::new(shift_changes(&self.changes, prefix, 0));
        self.inverse = Arc::new(shift_changes(&self.inverse, prefix, 0));
        shift_spans(&mut self.spans, prefix, 0);
        shift_spans(redo, prefix, 0);
        shift_selections(after, prefix, 0);
        true
    }
}

fn shift_changes(changes: &ChangeSet, from: usize, to: usize) -> ChangeSet {
    let mut builder = ChangeSet::builder(changes.len_before() - from + to);
    for edit in changes.edits() {
        builder.replace_shared(edit.at.start - from + to..edit.at.end - from + to, &edit.text);
    }
    builder.build()
}

fn shift_spans(spans: &mut [SpanOp], from: usize, to: usize) {
    for op in spans {
        op.patches.retain_mut(|(range, _)| {
            range.start = range.start.saturating_sub(from) + to;
            range.end = range.end.saturating_sub(from) + to;
            range.start < range.end
        });
    }
}

fn shift_selections(snapshot: &mut SelSnapshot, from: usize, to: usize) {
    let shift = |p: usize| p.saturating_sub(from) + to;
    for sel in Arc::make_mut(&mut snapshot.sels) {
        sel.head = shift(sel.head);
        sel.mark = sel.mark.map(shift);
    }
}

/// Pruning never reuses an index, so stale plans cannot name a different node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeIx(pub u64);

/// Apply as one `Navigate` transaction. Buffer undo and redo restore every selection
/// even when the cursor counts differ.
/// When counts differ, ordinary undo keeps one selection at the mapped primary head.
#[derive(Clone, Debug)]
pub struct Plan {
    pub changes: ChangeSet,
    /// Apply after `changes` in target coordinates, inverses first and then forward operations.
    /// Region undo carries no span operations.
    pub spans: Vec<SpanOp>,
    pub selections: SelSnapshot,
    pub target: NodeIx,
    /// The chain can start in a region and continue through the plain undo command.
    pub region: bool,
    /// An undo that walks back over an undo after a break also echoes `Redo`.
    pub redo: bool,
    move_id: Option<MoveId>,
}

#[derive(Clone, Copy, Debug)]
struct MoveId {
    /// A new commit can merge into the same node, so the node index alone cannot identify the text.
    version: Version,
    /// Only a proposed undo or redo may change the chain or pop the log. A jump has no proposal.
    proposal: Option<u64>,
}

/// Counts inserted and deleted characters across all commits in a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateChange {
    pub time: SystemTime,
    pub inserted: usize,
    pub deleted: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("no further redo information")]
pub struct NothingToRedo;

/// Exhausting node indices restarts history at the committed text. Region undo cannot create its node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("the undo history is full")]
pub struct HistoryFull;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum RegionUndoError {
    #[error("no further undo information for region")]
    NoFurtherForRegion,
    #[error("the undo history of the region is stale")]
    Stale,
    #[error("the undo history is full")]
    Full,
}

impl Kinded for NothingToRedo {
    fn kind(&self) -> ErrorKind {
        ErrorKind::NotFound
    }
}

impl Kinded for RegionUndoError {
    fn kind(&self) -> ErrorKind {
        match self {
            RegionUndoError::NoFurtherForRegion => ErrorKind::NotFound,
            RegionUndoError::Stale => ErrorKind::Conflict,
            RegionUndoError::Full => ErrorKind::TooLarge,
        }
    }
}

#[derive(Clone, Debug)]
enum Chain {
    None,
    Plain {
        /// Continue just before this log index, skipping the undo steps the chain added.
        resume: usize,
    },
    Region(Box<RegionChain>),
    /// Nowhere. The chain ran out, or redo reverted down to an undo in region.
    Exhausted,
}

#[derive(Clone, Debug)]
enum Proposal {
    Move {
        id: u64,
        target: NodeIx,
        kind: Moved,
    },
    Region {
        target: NodeIx,
        next: usize,
        node: Box<RegionNode>,
    },
}

#[derive(Clone, Copy, Debug)]
enum Moved {
    Step(StepKind),
    Pop(usize),
}

#[derive(Clone, Debug)]
pub struct UndoTree {
    policy: HistoryPolicy,
    /// Nodes, including region chains, use offsets from the editable suffix.
    prefix: usize,
    limits: UndoLimits,
    nodes: Nodes,
    root: NodeIx,
    current: NodeIx,
    saved: Option<NodeIx>,
    /// Each open preview holds its own return point.
    previews: Vec<Weak<NodeIx>>,
    /// Keep the latest save per node, newest last. Pruned nodes remain until the next save.
    saves: Vec<(NodeIx, SystemTime)>,
    log: Log,
    chain: Chain,
    in_region: bool,
    proposal: Option<Proposal>,
    visits: VecDeque<(Version, NodeIx)>,
    /// Edge bytes only. The limit also includes log steps.
    bytes: usize,
}

impl Default for UndoTree {
    fn default() -> Self {
        Self::new(HistoryPolicy::default(), UndoLimits::default())
    }
}

impl UndoTree {
    pub fn new(policy: HistoryPolicy, limits: UndoLimits) -> Self {
        Self::after_prefix(policy, limits, 0)
    }

    pub fn after_prefix(policy: HistoryPolicy, limits: UndoLimits, prefix: usize) -> Self {
        Self {
            policy,
            prefix,
            limits,
            nodes: Nodes::new(),
            root: NodeIx(0),
            current: NodeIx(0),
            saved: Some(NodeIx(0)),
            previews: Vec::new(),
            saves: Vec::new(),
            log: Log::default(),
            chain: Chain::None,
            in_region: false,
            proposal: None,
            visits: VecDeque::new(),
            bytes: 0,
        }
    }

    /// A provider can replace the protected prefix without walking the tree.
    pub fn update_prefix(&mut self, c: &Committed) -> bool {
        if self.prefix == 0 || c.changes.edits().last().is_some_and(|e| e.at.end >= self.prefix) {
            return false;
        }
        self.prefix = c.changes.map(self.prefix, crate::Assoc::After);
        // Typing can still merge into the tip across a provider update.
        if self.at_newest_commit(c.version)
            && let Some(edge) = self
                .nodes
                .get_mut(self.current)
                .and_then(|node| node.edge.as_deref_mut())
        {
            edge.version = c.version;
        }
        self.proposal = None;
        self.visit(c.version, self.current);
        true
    }

    /// Use [`UndoTree::record_with_redo`] to restore span changes on redo.
    /// On [`HistoryFull`] history restarts at the text after `c`.
    pub fn record(
        &mut self,
        c: Committed,
        key: Option<MergeKey>,
        before: SelSnapshot,
        after: SelSnapshot,
    ) -> Result<NodeIx, HistoryFull> {
        self.record_with_redo(c, Vec::new(), key, before, after)
    }

    /// `redo` holds forward span operations in order, in the text after `changes`.
    pub fn record_with_redo(
        &mut self,
        mut c: Committed,
        mut redo: Vec<SpanOp>,
        key: Option<MergeKey>,
        mut before: SelSnapshot,
        mut after: SelSnapshot,
    ) -> Result<NodeIx, HistoryFull> {
        if self.policy == HistoryPolicy::None {
            return Ok(self.current);
        }
        if self.prefix != 0 {
            if !c.relative_to(self.prefix, &mut redo, &mut after) {
                self.restart(c.version);
                return Ok(self.current);
            }
            shift_selections(&mut before, self.prefix, 0);
        }
        self.chain = Chain::None;
        self.proposal = None;
        let version = c.version;
        let node = if self.merges(&c, key) {
            self.merge(c, redo, key, after);
            let current = self.current;
            // A pending save of the old text must not mark the merged node as saved.
            self.visits.retain(|(_, n)| *n != current);
            current
        } else {
            let Ok(ix) = self.nodes.reserve() else {
                self.restart(c.version);
                return Err(HistoryFull);
            };
            let part = Part::new(c.changes, c.inverse, c.spans, redo);
            let edge = Edge::new(part, c.version, c.command, c.time, (before, after), key);
            self.add_node(ix, edge);
            self.log.push(Step {
                from: self.current,
                to: ix,
                kind: StepKind::Commit,
            });
            self.current = ix;
            ix
        };
        self.visit(version, node);
        self.enforce_limits();
        Ok(node)
    }

    /// Fold `c` into the newest commit, invalidating its saved state. On failure the caller
    /// must restart history because it no longer matches the text.
    pub fn amend(&mut self, mut c: Committed, mut redo: Vec<SpanOp>, mut after: SelSnapshot) -> bool {
        if !self.at_newest_commit(c.version)
            || (self.prefix != 0 && !c.relative_to(self.prefix, &mut redo, &mut after))
        {
            return false;
        }
        self.chain = Chain::None;
        self.proposal = None;
        let (version, current) = (c.version, self.current);
        self.merge(c, redo, None, after);
        self.saved = self.saved.filter(|&saved| saved != current);
        self.saves.retain(|&(ix, _)| ix != current);
        self.visits.retain(|&(_, node)| node != current);
        self.visit(version, current);
        self.enforce_limits();
        true
    }

    fn restart(&mut self, version: Version) {
        let last = self.nodes.last();
        *self = Self {
            nodes: Nodes::restart_at(last),
            root: last,
            current: last,
            saved: None,
            ..Self::new(self.policy, self.limits)
        };
        self.visit(version, last);
    }

    /// A chained undo can continue a region chain. Zero requests one step, and larger counts
    /// stop at the oldest remaining step.
    pub fn plan_undo(&mut self, n: usize, chained: bool) -> Option<Plan> {
        self.proposal = None;
        if self.policy == HistoryPolicy::None {
            return None;
        }
        if chained {
            match self.chain {
                Chain::Region(_) => {
                    return match self.continue_region(n) {
                        Ok(plan) => Some(plan),
                        Err(e) => {
                            debug_assert_eq!(
                                e,
                                RegionUndoError::NoFurtherForRegion,
                                "a region chain that does not fit the text"
                            );
                            None
                        }
                    };
                }
                Chain::Exhausted => return None,
                Chain::Plain { resume } => return self.plan_back(resume, n),
                Chain::None => {}
            }
        }
        self.in_region = false;
        self.plan_back(self.log.end(), n)
    }

    /// Undo the most recent change on the current branch, regardless of cursor motion or region.
    pub fn plan_undo_buffer(&mut self) -> Option<Plan> {
        self.proposal = None;
        self.in_region = false;
        self.chain = Chain::None;
        let target = self.parent(self.current)?;
        let plan = self.plan_goto(target);
        Some(self.propose_move(plan, Moved::Step(StepKind::BufferUndo)))
    }

    /// Finishing a redo removes the reverted steps from the log.
    /// The log must end with an undo. A larger count can revert changes preceding the undos.
    pub fn plan_redo(&mut self, n: usize) -> Result<Plan, NothingToRedo> {
        self.proposal = None;
        if !self.can_redo() {
            return Err(NothingToRedo);
        }
        let end = self.log.end();
        let steps = n.clamp(1, end - self.log.floor());
        let oldest = self.log.get(end - steps).ok_or(NothingToRedo)?;
        let mut plan = self.plan_to(oldest.from, self.arrival(oldest.to, oldest.from));
        plan.redo = true;
        Ok(self.propose_move(plan, Moved::Pop(steps)))
    }

    /// Count only consecutive undos. One counted undo records its entire move in one step.
    pub fn redo_steps(&self, limit: usize) -> usize {
        (self.log.floor()..self.log.end())
            .rev()
            .take(limit)
            .take_while(|&i| self.log.get(i).is_some_and(|s| s.kind.undoes()))
            .count()
    }

    pub fn can_redo(&self) -> bool {
        self.log.last().is_some_and(|step| step.kind.undoes())
    }

    /// A missing or pruned target plans an empty change at the current node.
    pub fn plan_goto(&self, target: NodeIx) -> Plan {
        let target = if self.live(target) { target } else { self.current };
        let mut plan = self.plan_to(target, self.arrival(self.current, target));
        plan.region = false;
        plan
    }

    pub fn can_apply(&self, plan: &Plan) -> bool {
        match plan.move_id {
            Some(id) => self.last_version() == id.version && self.live(plan.target),
            None => matches!(&self.proposal, Some(Proposal::Region { target, .. }) if *target == plan.target),
        }
    }

    /// Call after applying the plan. Keep the version for a jump to the current node.
    /// A region plan makes its node here, at the index reserved for it alone.
    /// A move to a different live node without a matching proposal is logged as a jump.
    pub fn finish(&mut self, plan: &Plan, version: Version) {
        match self.proposal.take() {
            Some(Proposal::Region { target, next, node }) if target == plan.target => {
                self.finish_region(target, next, *node, version);
            }
            proposal => {
                if !self.live(plan.target) {
                    return;
                }
                let kind = match proposal {
                    Some(Proposal::Move { id, target, kind })
                        if plan.move_id.and_then(|m| m.proposal) == Some(id) && target == plan.target =>
                    {
                        kind
                    }
                    _ => Moved::Step(StepKind::Goto),
                };
                self.finish_move(plan.target, kind);
            }
        }
        if self.visits.back() != Some(&(version, self.current)) {
            self.visit(version, self.current);
        }
        self.enforce_limits();
    }

    /// A version newer than the history refers to the current node, as after a load.
    /// An unknown older version leaves the buffer modified.
    pub fn mark_saved(&mut self, at: Version) {
        self.saved = match self.visits.iter().rev().find(|(v, _)| *v == at) {
            Some((_, node)) => Some(*node),
            None if self.visits.back().is_none_or(|(newest, _)| at > *newest) => Some(self.current),
            None => None,
        };
    }

    pub fn record_save(&mut self, at: Version, time: SystemTime) {
        self.mark_saved(at);
        let Some(node) = self.saved else {
            return;
        };
        let nodes = &self.nodes;
        self.saves.retain(|&(ix, _)| ix != node && nodes.contains(ix));
        self.saves.push((node, time));
    }

    /// Use the file modification time once it becomes available after saving.
    pub fn date_save(&mut self, time: SystemTime) {
        if let Some((node, at)) = self.saves.last_mut()
            && self.saved == Some(*node)
        {
            *at = time;
        }
    }

    /// One entry per live saved node, ordered by last save.
    pub fn saves(&self) -> impl Iterator<Item = (NodeIx, SystemTime)> + '_ {
        self.saves.iter().copied().filter(|&(ix, _)| self.live(ix))
    }

    pub fn modified(&self) -> bool {
        self.saved != Some(self.current)
    }

    pub fn policy(&self) -> HistoryPolicy {
        self.policy
    }

    pub fn current(&self) -> NodeIx {
        self.current
    }

    /// Keep the current state reachable until the preview drops its return point.
    pub fn pin_current(&mut self) -> Arc<NodeIx> {
        self.pin_state(self.current)
    }

    /// Resume a preview at its return point, falling back to the current state if it was pruned.
    pub fn pin_state(&mut self, state: NodeIx) -> Arc<NodeIx> {
        let origin = Arc::new(if self.contains(state) { state } else { self.current });
        self.previews.retain(|pin| pin.strong_count() != 0);
        self.previews.push(Arc::downgrade(&origin));
        origin
    }

    /// Counts indices issued, including pruned nodes and unfinished region plans.
    /// Use [`UndoTree::node_count`] for live nodes.
    pub fn len(&self) -> usize {
        self.nodes.made()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.made() == 1
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn contains(&self, ix: NodeIx) -> bool {
        self.live(ix)
    }

    pub fn parent(&self, ix: NodeIx) -> Option<NodeIx> {
        self.nodes.get(ix).parent.filter(|&p| self.live(p))
    }

    pub fn children(&self, ix: NodeIx) -> &[NodeIx] {
        &self.nodes.get(ix).children
    }

    /// Counting characters scans all inserted and deleted text in the node.
    pub fn change(&self, ix: NodeIx) -> Option<StateChange> {
        let edge = self.nodes.get(ix).edge.as_deref()?;
        let chars =
            |changes: &ChangeSet| -> usize { changes.edits().iter().map(|e| e.text.chars().count()).sum() };
        let (inserted, deleted) = edge.parts.iter().fold((0, 0), |(inserted, deleted), part| {
            (inserted + chars(&part.changes), deleted + chars(&part.inverse))
        });
        Some(StateChange {
            time: edge.time,
            inserted,
            deleted,
        })
    }

    pub fn bytes(&self) -> usize {
        self.bytes + self.log.bytes()
    }

    fn plan_back(&mut self, end: usize, n: usize) -> Option<Plan> {
        if end <= self.log.floor() {
            return None;
        }
        let resume = end - n.clamp(1, end - self.log.floor());
        let oldest = self.log.get(resume)?;
        let newest = self.log.get(end - 1)?;
        let mut plan = self.plan_to(oldest.from, self.arrival(oldest.to, oldest.from));
        plan.redo = newest.kind.undoes();
        Some(self.propose_move(plan, Moved::Step(StepKind::Undo { resume })))
    }

    fn propose_move(&mut self, mut plan: Plan, kind: Moved) -> Plan {
        static MOVES: AtomicU64 = AtomicU64::new(1);
        let id = MOVES.fetch_add(1, Ordering::Relaxed);
        plan.move_id = Some(MoveId {
            version: self.last_version(),
            proposal: Some(id),
        });
        self.proposal = Some(Proposal::Move {
            id,
            target: plan.target,
            kind,
        });
        plan
    }

    fn plan_to(&self, target: NodeIx, selections: SelSnapshot) -> Plan {
        let (changes, spans) = self.path(self.current, target);
        self.absolute(Plan {
            changes,
            spans,
            selections,
            target,
            region: self.in_region,
            redo: false,
            move_id: Some(MoveId {
                version: self.last_version(),
                proposal: None,
            }),
        })
    }

    fn absolute(&self, mut plan: Plan) -> Plan {
        if self.prefix != 0 {
            plan.changes = shift_changes(&plan.changes, 0, self.prefix);
            shift_selections(&mut plan.selections, 0, self.prefix);
            shift_spans(&mut plan.spans, 0, self.prefix);
        }
        plan
    }

    fn finish_move(&mut self, target: NodeIx, kind: Moved) {
        let from = self.current;
        if from != target {
            self.settle(from);
        }
        self.current = target;
        match kind {
            Moved::Step(kind) => {
                if from != target || matches!(kind, StepKind::Undo { .. }) {
                    self.log.push(Step {
                        from,
                        to: target,
                        kind,
                    });
                }
                self.chain = match kind {
                    StepKind::Undo { resume } => Chain::Plain { resume },
                    StepKind::Commit | StepKind::BufferUndo | StepKind::Region | StepKind::Goto => {
                        Chain::None
                    }
                };
            }
            Moved::Pop(steps) => {
                self.log.truncate(self.log.end().saturating_sub(steps));
                self.chain = match self.log.last().map(|step| step.kind) {
                    Some(StepKind::Undo { resume }) => Chain::Plain { resume },
                    Some(StepKind::Region) => Chain::Exhausted,
                    _ => Chain::None,
                };
            }
        }
    }

    /// Merging into the saved node would change the text that undo must restore on returning to it.
    fn merges(&self, c: &Committed, key: Option<MergeKey>) -> bool {
        let Some(edge) = self.node(self.current).edge.as_deref() else {
            return false;
        };
        let joins = match key {
            Some(MergeKey::Amalgamate(command)) => {
                // The limit counts repeats after the first run, so the comparison is inclusive.
                edge.command == Some(command) && edge.commands <= u16::from(self.limits.amalgamate)
            }
            Some(segment @ MergeKey::Invocation(..)) => edge.merge == Some(segment),
            None => false,
        };
        joins && self.saved != Some(self.current) && self.at_newest_commit(c.version)
    }

    /// Whether the current node is a childless tip whose commit produced the version just before `next`
    /// (nothing else touched the buffer meanwhile) and that no undo or jump has left since.
    fn at_newest_commit(&self, next: Version) -> bool {
        let node = self.node(self.current);
        node.children.is_empty()
            && node
                .edge
                .as_deref()
                .is_some_and(|edge| edge.version.next() == next)
            && matches!(self.log.last(), Some(s) if s.to == self.current && s.kind == StepKind::Commit)
    }

    fn merge(&mut self, c: Committed, redo: Vec<SpanOp>, key: Option<MergeKey>, after: SelSnapshot) {
        let Some(edge) = self
            .nodes
            .get_mut(self.current)
            .and_then(|node| node.edge.as_deref_mut())
        else {
            return;
        };
        // A commit without a command moves the previous selections only through its text edits.
        edge.after = if c.command.is_some() {
            after
        } else {
            edge.after.mapped(&c.changes)
        };
        // Each part keeps its span inverses relative to the text just before that part.
        edge.push(Part::new(c.changes, c.inverse, c.spans, redo));
        edge.version = c.version;
        edge.command = c.command;
        edge.time = c.time;
        edge.merge = key;
        edge.commands = edge.commands.saturating_add(1);
        let bytes = edge.count();
        self.bytes = self.bytes - edge.bytes + bytes;
        edge.bytes = bytes;
    }

    fn add_node(&mut self, ix: NodeIx, edge: Edge) {
        let parent = self.current;
        self.settle(parent);
        let depth = self.node(parent).depth + 1;
        self.bytes += edge.bytes;
        self.nodes.insert(
            ix,
            Node {
                parent: Some(parent),
                depth,
                children: SmallVec::new(),
                edge: Some(Box::new(edge)),
            },
        );
        if let Some(node) = self.nodes.get_mut(parent) {
            node.children.push(ix);
        }
    }

    /// Joins the parts of a node that takes no more merges.
    fn settle(&mut self, ix: NodeIx) {
        if let Some(edge) = self.nodes.get_mut(ix).and_then(|node| node.edge.as_deref_mut())
            && edge.parts.len() > 1
        {
            edge.settle();
            let bytes = edge.count();
            self.bytes = self.bytes - edge.bytes + bytes;
            edge.bytes = bytes;
        }
    }

    /// The latest recorded visit, including undo and redo within an unchanged tree.
    pub fn last_version(&self) -> Version {
        self.visits.back().map_or(Version::ZERO, |(version, _)| *version)
    }

    fn visit(&mut self, version: Version, node: NodeIx) {
        if self.visits.len() == VISITS {
            self.visits.pop_front();
        }
        self.visits.push_back((version, node));
    }
}
