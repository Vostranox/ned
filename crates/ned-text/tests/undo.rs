// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use common::{change, edit_seeds};
use ned_base::{CommandId, FaceId, InvocationId, Pos, Version};
use ned_text::{
    ChangeSet, Committed, HistoryPolicy, Inherit, MergeKey, NodeIx, NothingToRedo, Plan, RegionUndoError,
    SelectionSet, SpanKeys, SpanOp, SpanPatch, SpanProps, SpanTree, Text, UndoLimits, UndoTree,
};
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

#[derive(Clone)]
struct Buffer {
    text: Text,
    spans: SpanTree,
    version: Version,
    tree: UndoTree,
}

impl Buffer {
    fn new(text: &str) -> Self {
        Self {
            text: Text::from(text),
            spans: SpanTree::new(),
            version: Version::ZERO,
            tree: UndoTree::new(HistoryPolicy::Record, UndoLimits::default()),
        }
    }

    fn string(&self) -> String {
        self.text.rope().to_string()
    }

    /// The face of every byte.
    fn faces(&self) -> Vec<Option<u32>> {
        let mut faces = vec![None; self.text.len()];
        for (range, props) in self.spans.runs(0..self.text.len()) {
            faces[range].fill(props.face.map(|f| f.0));
        }
        faces
    }

    fn commit(&mut self, cs: ChangeSet, key: Option<MergeKey>, before: usize, after: usize) -> NodeIx {
        self.commit_mixed(cs, &[], key, (before, after))
    }

    /// Face ranges refer to the text after `cs`. Only span inverses use the pre-edit positions.
    fn commit_mixed(
        &mut self,
        cs: ChangeSet,
        faces: &[(Range<Pos>, Option<u32>)],
        key: Option<MergeKey>,
        (before, after): (usize, usize),
    ) -> NodeIx {
        let mut committed = self.apply_mixed(cs, faces);
        if let Some(MergeKey::Amalgamate(command)) = key {
            committed.command = Some(command);
        }
        let redo = faces
            .iter()
            .map(|(range, f)| SpanOp::new(range.clone(), face(*f)))
            .collect();
        let sels = |at| SelectionSet::new(at).snapshot();
        self.tree
            .record_with_redo(committed, redo, key, sels(before), sels(after))
            .expect("recorded")
    }

    fn apply_mixed(&mut self, cs: ChangeSet, faces: &[(Range<Pos>, Option<u32>)]) -> Committed {
        let inverse = cs.apply(&mut self.text);
        self.spans.apply(&cs, Inherit::None);
        let spans = faces
            .iter()
            .map(|(range, f)| self.spans.set(range.clone(), &face(*f)).map(&inverse))
            .collect();
        self.version = self.version.next();
        Committed {
            changes: Arc::new(cs),
            inverse: Arc::new(inverse),
            spans,
            version: self.version,
            command: None,
            time: SystemTime::UNIX_EPOCH,
        }
    }

    fn amend(&mut self, s: &str) -> bool {
        let len = self.text.len();
        let mut b = ChangeSet::builder(len);
        b.replace(0..len, s);
        let committed = self.apply_mixed(b.build(), &[]);
        self.tree
            .amend(committed, Vec::new(), SelectionSet::new(0).snapshot())
    }

    fn type_text(&mut self, s: &str, key: Option<MergeKey>) -> NodeIx {
        let len = self.text.len();
        let mut b = ChangeSet::builder(len);
        b.insert(len, s);
        self.commit(b.build(), key, len, len + s.len())
    }

    fn run(&mut self, plan: Plan) -> Plan {
        plan.changes.apply(&mut self.text);
        self.spans.apply(&plan.changes, Inherit::None);
        for op in &plan.spans {
            self.spans.restore(op);
        }
        self.version = self.version.next();
        self.tree.finish(&plan, self.version);
        plan
    }

    fn region(&mut self, r: Range<Pos>, n: usize, chained: bool) -> Result<Plan, RegionUndoError> {
        let plan = self.tree.plan_region(r, n, chained)?;
        Ok(self.run(plan))
    }

    fn undo(&mut self, n: usize, chained: bool) -> Option<Plan> {
        let plan = self.tree.plan_undo(n, chained)?;
        Some(self.run(plan))
    }

    fn redo(&mut self, n: usize) -> Result<Plan, NothingToRedo> {
        let plan = self.tree.plan_redo(n)?;
        Ok(self.run(plan))
    }
}

#[test]
fn a_jump_does_not_finish_an_abandoned_undo() {
    for buffer_undo in [false, true] {
        let mut buf = Buffer::new("");
        let first = buf.type_text("a", None);
        buf.type_text("b", None);
        let abandoned = if buffer_undo {
            buf.tree.plan_undo_buffer()
        } else {
            buf.tree.plan_undo(1, false)
        };
        assert_eq!(abandoned.unwrap().target, first);
        buf.run(buf.tree.plan_goto(first));
        assert_eq!(buf.redo(1).unwrap_err(), NothingToRedo);
        buf.undo(1, true).unwrap();
        assert_eq!(buf.string(), "ab", "undo goes back across the jump");
    }
}

#[test]
fn a_jump_does_not_pop_the_log_of_an_abandoned_redo() {
    let mut buf = Buffer::new("");
    buf.type_text("a", None);
    let tip = buf.type_text("b", None);
    buf.undo(1, false).unwrap();
    assert_eq!(buf.tree.plan_redo(1).unwrap().target, tip);
    buf.run(buf.tree.plan_goto(tip));
    buf.undo(1, false).unwrap();
    assert_eq!(buf.string(), "a");
    buf.undo(1, true).unwrap();
    assert_eq!(buf.string(), "ab", "the original undo still follows the jump");
}

#[test]
fn the_largest_amalgamation_limit_allows_256_commands() {
    let mut buf = Buffer::new("");
    buf.tree = UndoTree::new(
        HistoryPolicy::Record,
        UndoLimits {
            amalgamate: u8::MAX,
            ..UndoLimits::default()
        },
    );
    let key = Some(MergeKey::Amalgamate(CommandId(1)));
    for _ in 0..257 {
        buf.type_text("x", key);
    }
    buf.undo(1, false).unwrap();
    assert_eq!(buf.string().len(), 256);
    buf.undo(1, true).unwrap();
    assert_eq!(buf.string(), "");
}

#[test]
fn invocation_segments_merge_until_the_invocation_changes() {
    let mut buf = Buffer::new("");
    let first = Some(MergeKey::Invocation(InvocationId(1), 0));
    let a = buf.type_text("a", first);
    assert_eq!(buf.type_text("b", first), a);
    assert_eq!(
        buf.type_text("c", first),
        a,
        "segments of one invocation never stop merging"
    );
    let backgrounded = buf.type_text("d", Some(MergeKey::Invocation(InvocationId(1), 1)));
    assert_ne!(backgrounded, a, "a backgrounded invocation starts a node");
    let other = buf.type_text("e", Some(MergeKey::Invocation(InvocationId(2), 0)));
    assert_ne!(other, backgrounded);
    buf.undo(3, false).unwrap();
    assert_eq!(buf.string(), "");
}

#[test]
fn a_save_is_a_merge_barrier() {
    let mut buf = Buffer::new("");
    let key = Some(MergeKey::Amalgamate(CommandId(1)));
    buf.type_text("a", key);
    buf.tree.mark_saved(buf.version);
    buf.type_text("b", key);
    assert!(buf.tree.modified());
    buf.undo(1, false).unwrap();
    assert_eq!(buf.string(), "a");
    assert!(!buf.tree.modified(), "the saved text is still a node");
}

#[test]
fn an_undo_goes_past_the_text_an_amended_commit_replaced() {
    let mut buf = Buffer::new("base");
    buf.type_text(" mine", None);
    buf.type_text(" escapes", None);
    buf.tree.record_save(buf.version, SystemTime::UNIX_EPOCH);
    let states = buf.tree.node_count();
    assert!(buf.amend("text"));
    assert_eq!(buf.tree.node_count(), states, "no state of its own");
    assert!(buf.tree.modified(), "another text than the saved one");
    assert_eq!(buf.tree.saves().count(), 0);
    buf.tree.mark_saved(buf.version);
    assert!(!buf.tree.modified());
    buf.undo(1, false).unwrap();
    assert_eq!(buf.string(), "base mine");
    buf.redo(1).unwrap();
    assert_eq!(buf.string(), "text");
    assert!(!buf.tree.modified());
    let plan = buf
        .tree
        .plan_region(0..buf.text.len(), 1, false)
        .expect("the change");
    let mut undone = buf.text.clone();
    plan.changes.apply(&mut undone);
    assert_eq!(undone.rope().to_string(), "base mine");
}

#[test]
fn saving_an_old_version_marks_its_node() {
    let mut buf = Buffer::new("");
    buf.type_text("a", None);
    let saved = buf.version;
    buf.type_text("b", None);
    buf.tree.mark_saved(saved);
    assert!(buf.tree.modified(), "the buffer moved on while the save ran");
    buf.undo(1, false).unwrap();
    assert!(!buf.tree.modified());
}

#[test]
fn saves_keep_each_saved_state_with_its_last_save() {
    let at = |s: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
    let mut buf = Buffer::new("");
    buf.tree.record_save(buf.version, at(1));
    let a = buf.type_text("a", None);
    buf.tree.record_save(buf.version, at(2));
    let b = buf.type_text("b", None);
    let pending = buf.version;
    buf.type_text("c", None);
    buf.tree.record_save(pending, at(3));
    buf.undo(2, false).unwrap();
    assert_eq!(buf.tree.current(), a);
    buf.tree.record_save(buf.version, at(4));
    assert_eq!(
        buf.tree.saves().collect::<Vec<_>>(),
        [(NodeIx(0), at(1)), (b, at(3)), (a, at(4))],
        "each saved state once, the latest save last"
    );
    assert!(!buf.tree.modified());
    buf.tree.mark_saved(Version::ZERO);
    assert_eq!(
        buf.tree.saves().count(),
        3,
        "marking a version saved records no save"
    );
}

#[test]
fn a_pruned_saved_state_is_no_save() {
    let mut buf = limited(8 << 10);
    buf.tree.record_save(buf.version, SystemTime::UNIX_EPOCH);
    for _ in 0..2_000 {
        buf.type_text("z", None);
    }
    assert!(!buf.tree.contains(NodeIx(0)), "the root was pruned");
    assert_eq!(buf.tree.saves().count(), 0);
}

#[test]
fn plans_restore_the_selections_around_the_commit() {
    let mut buf = Buffer::new("");
    buf.type_text("hello", None);
    let undo = buf.undo(1, false).unwrap();
    assert_eq!(
        undo.selections.sels[0].head, 0,
        "undo restores the selections before"
    );
    let redo = buf.undo(1, false).unwrap();
    assert_eq!(
        redo.selections.sels[0].head, 5,
        "undoing the undo restores those after"
    );
}

fn face(f: Option<u32>) -> SpanPatch {
    SpanPatch {
        keys: SpanKeys::FACE,
        props: SpanProps {
            face: f.map(FaceId),
            ..SpanProps::default()
        },
    }
}

fn insertion(buf: &Buffer, at: Pos, text: &str) -> ChangeSet {
    let mut b = ChangeSet::builder(buf.text.len());
    b.insert(at, text);
    b.build()
}

#[test]
fn merged_commits_keep_their_spans_in_the_node_pre_image() {
    let mut buf = Buffer::new("0123456789");
    let key = Some(MergeKey::Invocation(InvocationId(1), 0));
    let cs = insertion(&buf, 0, "ab");
    let node = buf.commit(cs, key, 0, 2);
    let empty = ChangeSet::empty(buf.text.len());
    assert_eq!(buf.commit_mixed(empty, &[(4..6, Some(1))], key, (2, 2)), node);
    buf.undo(1, false).unwrap();
    assert_eq!(buf.string(), "0123456789");
    assert_eq!(buf.faces(), [None; 10]);
}

#[test]
fn goto_maps_spans_through_the_whole_path() {
    let mut buf = Buffer::new("0123456789");
    let cs = insertion(&buf, 0, "abc");
    buf.commit(cs, None, 0, 3);
    let empty = ChangeSet::empty(buf.text.len());
    let faced = buf.commit_mixed(empty, &[(3..6, Some(1))], None, (3, 3));
    buf.undo(2, false).unwrap();
    let cs = insertion(&buf, 0, "zz");
    let other = buf.commit(cs, None, 0, 2);
    let plan = buf.tree.plan_goto(faced);
    buf.run(plan);
    assert_eq!(buf.string(), "abc0123456789");
    let plan = buf.tree.plan_goto(other);
    buf.run(plan);
    assert_eq!(buf.string(), "zz0123456789");
    assert_eq!(
        buf.faces(),
        [None; 12],
        "the face undone on the way, wherever the path moved it"
    );
}

#[test]
fn redoing_a_backspace_after_region_undo_returns_point_to_the_deletion() {
    for (text, at, remaining) in [("ab", 1, "a"), ("aé", 0, "é")] {
        let mut buf = Buffer::new(text);
        let mut edit = ChangeSet::builder(text.len());
        edit.delete(at..at + 1);
        buf.commit(edit.build(), None, at + 1, at);

        let undo = buf.region(0..buf.text.len(), 1, false).unwrap();
        assert_eq!(buf.string(), text);
        assert_eq!(undo.selections.sels[0].head, at + 1);
        let redo = buf.redo(1).unwrap();
        assert_eq!(buf.string(), remaining);
        assert_eq!(redo.selections.sels[0].head, at);
    }
}

#[test]
fn a_region_chain_rebases_older_edits_through_later_ones_left_out() {
    let mut buf = Buffer::new("alpha beta gamma delta");
    buf.commit(insertion(&buf, 11, "X"), None, 11, 12);
    buf.commit(insertion(&buf, 6, "YY"), None, 6, 8);
    assert_eq!(buf.string(), "alpha YYbeta Xgamma delta");
    buf.region(13..19, 3, false).unwrap();
    assert_eq!(
        buf.string(),
        "alpha YYbeta gamma delta",
        "X alone, where YY moved it"
    );
    let mut b = ChangeSet::builder(buf.text.len());
    b.delete(0..6);
    buf.commit(b.build(), None, 0, 0);
    assert_eq!(buf.string(), "YYbeta gamma delta");
    buf.region(0..18, 1, false).unwrap();
    assert_eq!(
        buf.string(),
        "alpha YYbeta gamma delta",
        "a new chain takes the newest edit first"
    );
}

#[test]
fn a_history_over_its_limit_loses_its_oldest_branches_first() {
    // Pruning targets 75% of the limit, so dropping a third makes enough room.
    let mut buf = limited(8 << 10);
    let block = "x".repeat(2600);
    let first = buf.type_text(&block, None);
    buf.undo(1, false).unwrap();
    let second = buf.type_text(&block, None);
    buf.undo(1, false).unwrap();
    let alive = |buf: &Buffer, node| buf.tree.plan_goto(node).target == node;
    while alive(&buf, first) {
        buf.type_text("y", None);
        assert!(buf.tree.bytes() <= 8 << 10);
    }
    assert!(alive(&buf, second), "the newer branch outlives the older one");
    while alive(&buf, second) {
        buf.type_text("y", None);
    }
    assert_eq!(
        undo_all(&mut buf),
        oldest(&buf),
        "b undoes back to the oldest state kept"
    );
    assert!(buf.tree.bytes() <= 8 << 10);
}

#[test]
fn pruning_drops_the_oldest_steps_and_keeps_the_undo_chain_whole() {
    let mut buf = limited(200 << 10);
    let block = "t".repeat(700);
    for _ in 0..284 {
        buf.type_text(&block, None);
    }
    let undone = buf.tree.current();
    buf.undo(1, false).unwrap();
    for _ in 0..3 {
        buf.type_text(&block, None);
    }
    assert!(buf.tree.bytes() <= 200 << 10);
    assert_eq!(
        buf.tree.plan_goto(undone).target,
        undone,
        "the branch an undo made a moment ago stays"
    );
    let kept = buf.tree.node_count();
    let root = oldest(&buf);
    let mut undos = 0;
    while buf.undo(1, undos > 0).is_some() {
        undos += 1;
    }
    assert_eq!(buf.tree.current(), root, "b undoes back to the oldest state kept");
    assert!(
        undos + 1 >= kept && kept > 100,
        "{undos} undos over the {kept} nodes kept"
    );
}

#[test]
fn pruned_nodes_are_freed() {
    let mut buf = limited(32 << 10);
    for _ in 0..20_000 {
        buf.type_text("z", None);
    }
    assert_eq!(buf.tree.len(), 20_001, "every commit had an index");
    assert!(
        buf.tree.node_count() < 1_000,
        "{} nodes held",
        buf.tree.node_count()
    );
    assert!(buf.tree.bytes() <= 32 << 10);
}

#[test]
fn a_region_plan_left_unfinished_leaves_no_node() {
    let mut buf = Buffer::new("one two\n");
    let key = Some(MergeKey::Amalgamate(CommandId(1)));
    let tip = buf.type_text("x", key);
    let plan = buf.tree.plan_region(0..9, 1, false).unwrap();
    let retried = buf.tree.plan_region(0..9, 1, true).unwrap();
    assert_eq!(buf.tree.node_count(), 2, "planning makes no node");
    assert_eq!(
        buf.tree.plan_goto(plan.target).target,
        tip,
        "a plan never finished leads nowhere"
    );
    assert_ne!(retried.target, plan.target);
    assert_eq!(
        buf.type_text("y", key),
        tip,
        "the tip still takes the next run of its command"
    );
}

#[test]
fn an_oversized_preview_keeps_its_return_path_until_closed() {
    let mut buf = limited(1000);
    let root = buf.tree.current();
    let block = "x".repeat(5000);
    let inserted = buf.type_text(&block, None);
    let origin = buf.tree.pin_current();
    buf.run(buf.tree.plan_goto(root));
    assert_eq!(buf.string(), "");
    buf.run(buf.tree.plan_goto(*origin));
    assert_eq!(buf.string(), block);
    assert!(buf.tree.modified());

    buf.run(buf.tree.plan_goto(root));
    buf.type_text("other", None);
    buf.type_text(" branch", None);
    assert!(buf.tree.contains(inserted), "the fork is still reachable");
    drop(origin);
    buf.type_text("!", None);
    assert!(!buf.tree.contains(inserted));
}

#[test]
fn a_history_over_its_limit_loses_its_oldest_commits_but_keeps_one_undo() {
    let mut buf = limited(16 << 10);
    let block = "y".repeat(3000);
    for _ in 0..6 {
        buf.type_text(&block, None);
    }
    assert!(buf.tree.bytes() <= 16 << 10);
    let mut undone = 0;
    while buf.undo(1, true).is_some() {
        undone += 1;
    }
    assert!((1..6).contains(&undone), "{undone} undos left");
    assert_eq!(
        buf.string().len(),
        (6 - undone) * 3000,
        "the text of the oldest node kept"
    );
    assert!(
        buf.tree.modified(),
        "the loaded text is gone, so is its saved state"
    );
    let mut huge = limited(1000);
    huge.type_text(&"z".repeat(5000), None);
    huge.type_text(&"z".repeat(5000), None);
    for _ in 0..3 {
        huge.undo(1, false).unwrap();
        assert_eq!(huge.string().len(), 5000, "the oversized commit stays undoable");
        huge.redo(1).unwrap();
        assert_eq!(huge.string().len(), 10_000, "the same commit stays redoable");
    }
}

fn undo_all(buf: &mut Buffer) -> NodeIx {
    let mut chained = false;
    while buf.undo(1, chained).is_some() {
        chained = true;
    }
    buf.tree.current()
}

/// Parents have lower indices than their children.
fn oldest(buf: &Buffer) -> NodeIx {
    (0..u64::try_from(buf.tree.len()).unwrap_or(u64::MAX))
        .map(NodeIx)
        .find(|&ix| buf.tree.plan_goto(ix).target == ix)
        .unwrap_or(buf.tree.current())
}

fn limited(max_bytes: usize) -> Buffer {
    let mut buf = Buffer::new("");
    buf.tree = UndoTree::new(
        HistoryPolicy::Record,
        UndoLimits {
            max_bytes,
            amalgamate: 20,
        },
    );
    buf
}

#[derive(Clone, Debug)]
enum Step {
    Edit(Vec<(usize, usize, String)>, bool),
    Undo(usize, bool),
    Redo(usize),
    Goto(u64),
    Region(usize, usize, usize, bool),
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let step = prop_oneof![
        4 => (edit_seeds(), any::<bool>()).prop_map(|(e, merge)| Step::Edit(e, merge)),
        2 => (1..4usize, any::<bool>()).prop_map(|(n, chained)| Step::Undo(n, chained)),
        1 => (1..3usize).prop_map(Step::Redo),
        1 => (0..12u64).prop_map(Step::Goto),
        2 => (0..40usize, 0..20usize, 1..3usize, any::<bool>()).prop_map(|(s, l, n, c)| Step::Region(s, l, n, c)),
    ];
    prop::collection::vec(step, 1..40)
}

fn session(steps: Vec<Step>, limits: UndoLimits) -> Result<(), TestCaseError> {
    let mut buf = Buffer::new("seed\ntext\n");
    buf.tree = UndoTree::new(HistoryPolicy::Record, limits);
    let mut texts: HashMap<NodeIx, String> = HashMap::from([(buf.tree.current(), buf.string())]);
    for step in steps {
        match step {
            Step::Edit(seeds, merge) => {
                let cs = change(&buf.string(), &seeds);
                let key = merge.then_some(MergeKey::Amalgamate(CommandId(9)));
                let node = buf.commit(cs, key, 0, 0);
                texts.insert(node, buf.string());
            }
            Step::Undo(n, chained) => {
                if let Some(plan) = buf.undo(n, chained) {
                    let text = texts.entry(plan.target).or_insert_with(|| buf.string());
                    prop_assert_eq!(&buf.string(), text);
                }
            }
            Step::Redo(n) => {
                if let Ok(plan) = buf.redo(n) {
                    prop_assert_eq!(&buf.string(), &texts[&plan.target]);
                }
            }
            Step::Goto(node) => {
                let plan = buf.tree.plan_goto(NodeIx(node));
                let plan = buf.run(plan);
                prop_assert_eq!(&buf.string(), &texts[&plan.target]);
            }
            Step::Region(start, len, n, chained) => {
                let start = start % (buf.text.len() + 1);
                let r = start..(start + len).min(buf.text.len());
                // A chained region undo can revisit an existing node. A fresh region plan creates one.
                if let Ok(plan) = buf.region(r, n, chained) {
                    match texts.get(&plan.target) {
                        Some(text) => prop_assert_eq!(&buf.string(), text),
                        None => {
                            texts.insert(plan.target, buf.string());
                        }
                    }
                }
            }
        }
        prop_assert_eq!(&buf.string(), &texts[&buf.tree.current()]);
        // Pruning keeps the root and current commit even if they exceed the limit.
        prop_assert!(
            buf.tree.bytes() <= limits.max_bytes || buf.tree.node_count() <= 2,
            "{} bytes in {} nodes",
            buf.tree.bytes(),
            buf.tree.node_count()
        );
    }
    Ok(())
}

/// Insertions (position seed and text) and face sets (start seed, length, face) of one commit.
type MixedCommit = (Vec<(usize, String)>, Vec<(usize, usize, Option<u32>)>);

fn mixed_session(commits: Vec<MixedCommit>) -> (Buffer, HashMap<NodeIx, Vec<Option<u32>>>) {
    let mut buf = Buffer::new("0123456789");
    let mut faces = HashMap::from([(buf.tree.current(), buf.faces())]);
    for (inserts, sets) in commits {
        let len = buf.text.len();
        let mut at: Vec<(Pos, String)> = inserts.into_iter().map(|(p, s)| (p % (len + 1), s)).collect();
        at.sort_by_key(|(p, _)| *p);
        at.dedup_by_key(|(p, _)| *p);
        let mut b = ChangeSet::builder(len);
        for (p, s) in &at {
            b.insert(*p, s);
        }
        let cs = b.build();
        let after = cs.len_after();
        let sets: Vec<_> = sets
            .into_iter()
            .map(|(start, n, f)| {
                let start = start % (after + 1);
                (start..(start + n).min(after), f)
            })
            .collect();
        let node = buf.commit_mixed(cs, &sets, None, (0, 0));
        faces.insert(node, buf.faces());
    }
    (buf, faces)
}

fn mixed_commits() -> impl Strategy<Value = Vec<MixedCommit>> {
    let inserts = prop::collection::vec((0..40usize, "[a-c]{1,3}"), 0..3);
    let faces = prop::collection::vec((0..40usize, 1..6usize, prop::option::of(1..4u32)), 0..3);
    prop::collection::vec((inserts, faces), 1..8)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Only insertions, since deletions can discard spans.
    #[test]
    fn undo_restores_the_spans_of_every_node(
        commits in mixed_commits(),
        counts in prop::collection::vec(1..4usize, 1..10),
        jump in any::<prop::sample::Index>(),
    ) {
        let (mut buf, faces) = mixed_session(commits);
        let mut nodes: Vec<NodeIx> = faces.keys().copied().collect();
        nodes.sort();
        let mut jumped = buf.clone();
        let target = nodes[jump.index(nodes.len())];
        let plan = jumped.tree.plan_goto(target);
        jumped.run(plan);
        prop_assert_eq!(&jumped.faces(), &faces[&target], "a jump back to an ancestor");
        for n in counts.into_iter().cycle().take(nodes.len()) {
            let Some(plan) = buf.undo(n, true) else { break };
            prop_assert_eq!(&buf.faces(), &faces[&plan.target], "undo landing on {:?}", plan.target);
        }
    }

    #[test]
    fn random_sessions_replay_against_the_text(steps in steps()) {
        session(steps, UndoLimits::default())?;
    }

    #[test]
    fn random_sessions_under_a_tiny_limit_replay_against_the_text(steps in steps()) {
        session(steps, UndoLimits { max_bytes: 1500, amalgamate: 20 })?;
    }

    #[test]
    fn redo_restores_the_spans_of_every_node(commits in mixed_commits()) {
        let (mut buf, faces) = mixed_session(commits);
        while let Some(plan) = buf.undo(1, true) {
            prop_assert_eq!(&buf.faces(), &faces[&plan.target], "undo landing on {:?}", plan.target);
        }
        while let Ok(plan) = buf.redo(1) {
            prop_assert_eq!(&buf.faces(), &faces[&plan.target], "redo landing on {:?}", plan.target);
        }
        while let Some(plan) = buf.undo(1, true) {
            prop_assert_eq!(&buf.faces(), &faces[&plan.target], "undo again landing on {:?}", plan.target);
        }
        while let Some(plan) = buf.undo(1, true) {
            prop_assert_eq!(&buf.faces(), &faces[&plan.target], "undoing the undos landing on {:?}", plan.target);
        }
    }
}
