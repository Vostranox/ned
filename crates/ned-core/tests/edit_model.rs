// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::ops::Range;

use common::TestCore;
use ned_base::{AnchorId, BufferId, DecorId, FaceId, ItemKey, NamespaceId, Version, ViewId};
use ned_core::buffer::BufferFlags;
use ned_core::cx::Cx;
use ned_core::edit::{Caps, EditError, abort_explicit, begin_explicit, end_explicit, flush_reaching};
use ned_core::list::index::{Item, ItemKind};
use ned_core::view::view::ViewRole;
use ned_text::{
    ChangeSet, DecorKind, DecorScope, Decoration, Gravity, PreparedChange, SelectionSet, SpanKeys, SpanPatch,
    SpanProps, Sticky, Text,
};
use proptest::prelude::*;

/// Use fractions of the current text so both runs see the same positions.
#[derive(Clone, Debug)]
enum Op {
    Insert {
        at: f64,
        text: String,
    },
    Delete {
        from: f64,
        len: usize,
    },
    Anchor {
        at: f64,
        right: bool,
    },
    Span {
        from: f64,
        len: usize,
        face: Option<u32>,
    },
    Decorate {
        from: f64,
        len: usize,
        evaporate: bool,
    },
    Item {
        from: f64,
        len: usize,
    },
    MoveOther {
        at: f64,
    },
    Read,
    FaceAt {
        at: f64,
    },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0.0..=1.0_f64, "[a-z\n]{1,4}").prop_map(|(at, text)| Op::Insert { at, text }),
        2 => (0.0..=1.0_f64, 1..4_usize).prop_map(|(from, len)| Op::Delete { from, len }),
        2 => (0.0..=1.0_f64, any::<bool>()).prop_map(|(at, right)| Op::Anchor { at, right }),
        1 => (0.0..=1.0_f64, 1..5_usize, proptest::option::of(1..4_u32))
            .prop_map(|(from, len, face)| Op::Span { from, len, face }),
        1 => (0.0..=1.0_f64, 0..5_usize, any::<bool>())
            .prop_map(|(from, len, evaporate)| Op::Decorate { from, len, evaporate }),
        1 => (0.0..=1.0_f64, 0..5_usize).prop_map(|(from, len)| Op::Item { from, len }),
        1 => (0.0..=1.0_f64).prop_map(|at| Op::MoveOther { at }),
        2 => Just(Op::Read),
        1 => (0.0..=1.0_f64).prop_map(|at| Op::FaceAt { at }),
    ]
}

/// The model uses ASCII so every byte is a boundary.
fn at(fraction: f64, len: usize) -> usize {
    ((fraction * len as f64).floor() as usize).min(len)
}

fn range(fraction: f64, len: usize, text_len: usize) -> Range<usize> {
    let start = at(fraction, text_len);
    start..(start + len).min(text_len)
}

#[derive(Default)]
struct Created {
    anchors: Vec<AnchorId>,
    decorations: Vec<DecorId>,
    items: Vec<ItemKey>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Reading {
    anchors: Vec<Option<usize>>,
    faces: Vec<Option<FaceId>>,
    decorations: Vec<Option<Range<usize>>>,
    items: Vec<Option<Range<usize>>>,
    other: Vec<(usize, Option<usize>)>,
}

fn read(cx: &mut Cx<'_>, b: BufferId, other: ViewId, created: &Created) -> Option<Reading> {
    let ed = cx.editor();
    ed.flush(b);
    let other = ed
        .views
        .get(other)?
        .sels
        .as_slice()
        .iter()
        .map(|s| (s.head, s.mark))
        .collect();
    let buf = ed.buffers.get_mut(b)?;
    let faces = (0..buf.text().len())
        .map(|p| buf.spans().at(p).and_then(|props| props.face))
        .collect();
    let derived = buf.derived();
    Some(Reading {
        anchors: created.anchors.iter().map(|a| derived.anchors.pos(*a)).collect(),
        faces,
        decorations: created
            .decorations
            .iter()
            .map(|d| derived.decor.get(*d).map(|(range, ..)| range))
            .collect(),
        items: created.items.iter().map(|i| derived.items.range(*i)).collect(),
        other,
    })
}

fn apply(cx: &mut Cx<'_>, b: BufferId, other: ViewId, created: &mut Created, op: &Op) -> Option<Reading> {
    let len = cx.editor().buffers.get(b).map_or(0, |buf| buf.text().len());
    match op {
        Op::Insert { at: f, text } => {
            let mut tx = cx.edit(b).expect("scratch is writable");
            tx.insert(at(*f, len), text).expect("inside the text");
        }
        Op::Delete { from, len: n } => {
            let r = range(*from, *n, len);
            if !r.is_empty() {
                cx.edit(b)
                    .expect("scratch is writable")
                    .delete(r)
                    .expect("inside the text");
            }
        }
        Op::Anchor { at: f, right } => {
            let ed = cx.editor();
            ed.flush(b);
            let gravity = if *right { Gravity::Right } else { Gravity::Left };
            if let Some(buf) = ed.buffers.get_mut(b) {
                created
                    .anchors
                    .push(buf.derived().anchors.create(at(*f, len), gravity));
            }
        }
        Op::Span { from, len: n, face } => {
            let r = range(*from, *n, len);
            if !r.is_empty() {
                let patch = SpanPatch {
                    keys: SpanKeys::FACE,
                    props: SpanProps {
                        face: face.map(FaceId),
                        ..SpanProps::default()
                    },
                };
                cx.edit(b)
                    .expect("scratch is writable")
                    .set_span(r, patch)
                    .expect("inside the text");
            }
        }
        Op::Decorate {
            from,
            len: n,
            evaporate,
        } => {
            let ed = cx.editor();
            ed.flush(b);
            let decoration = Decoration {
                range: range(*from, *n, len),
                kind: DecorKind::Highlight { face: FaceId(1) },
                priority: 0,
                scope: DecorScope::Buffer,
                gravity: (Gravity::Left, Gravity::Right),
                evaporate: *evaporate,
                data: None,
            };
            if let Some(buf) = ed.buffers.get_mut(b) {
                created
                    .decorations
                    .push(buf.derived().decor.add(NamespaceId(0), decoration));
            }
        }
        Op::Item { from, len: n } => {
            let ed = cx.editor();
            ed.flush(b);
            let item = Item::new(ItemKind::Match);
            if let Some(buf) = ed.buffers.get_mut(b) {
                created
                    .items
                    .push(buf.derived().items.insert(range(*from, *n, len), item));
            }
        }
        Op::MoveOther { at: f } => {
            let ed = cx.editor();
            ed.flush(b);
            if let Some(view) = ed.views.get_mut(other) {
                view.sels = SelectionSet::new(at(*f, len));
            }
        }
        Op::Read => return read(cx, b, other, created),
        Op::FaceAt { at: f } => {
            let p = at(*f, len);
            let ed = cx.editor();
            flush_reaching(ed, b, &(p..p + 1));
            let face = ed.buffers.get(b)?.spans().at(p).and_then(|props| props.face);
            return Some(Reading {
                faces: vec![face],
                ..Reading::default()
            });
        }
    }
    None
}

type Observed = (Vec<Reading>, String, Option<Reading>);

fn run(initial: &str, ops: &[Op], one_transaction: bool) -> Observed {
    let t = TestCore::new();
    let b = t.scratch();
    let other = t
        .core
        .update(|cx| {
            cx.edit(b)
                .expect("writable")
                .insert(0, initial)
                .expect("empty text");
            cx.editor().create_view(b, ViewRole::Window, 0)
        })
        .expect("free");
    let mut created = Created::default();
    let mut reads = Vec::new();
    if one_transaction {
        t.core
            .update(|cx| {
                for op in ops {
                    reads.extend(apply(cx, b, other, &mut created, op));
                }
            })
            .expect("free");
    } else {
        for op in ops {
            let read = t
                .core
                .update(|cx| apply(cx, b, other, &mut created, op))
                .expect("free");
            reads.extend(read);
        }
    }
    let finals = t.core.update(|cx| read(cx, b, other, &created)).expect("free");
    let text = t.text(b);
    if one_transaction && text != initial {
        // Inverse span edits must map back to the original text, which had no faces.
        let window = t.window();
        t.core
            .update(|cx| ned_core::edit::commit::undo(cx, window, 1, false))
            .expect("free")
            .expect("one step to undo");
        assert_eq!(t.text(b), initial, "the undo restores the text");
        let faces = t
            .core
            .update(|cx| read(cx, b, other, &created))
            .expect("free")
            .map(|reading| reading.faces);
        assert!(
            faces.as_ref().is_none_or(|f| f.iter().all(Option::is_none)),
            "the undo restores the spans: {faces:?}"
        );
    }
    (reads, text, finals)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn reads_inside_a_transaction_equal_reads_after_each_commit(
        initial in "[a-z\n]{0,24}",
        ops in proptest::collection::vec(op(), 1..24),
    ) {
        prop_assert_eq!(run(&initial, &ops, true), run(&initial, &ops, false));
    }

    #[test]
    fn a_prepared_change_equals_the_same_edits_made_one_by_one(
        initial in "[a-z\n]{1,40}",
        edits in proptest::collection::vec((0.0..=1.0_f64, 0..3_usize, "[A-Z]{0,3}"), 1..8),
        anchors in proptest::collection::vec((0.0..=1.0_f64, any::<bool>()), 0..6),
    ) {
        let edits = independent(&edits, initial.len());
        prop_assert_eq!(prepare(&initial, &edits, &anchors, true), prepare(&initial, &edits, &anchors, false));
    }
}

/// Leave a byte between edits so their ranges never touch.
fn independent(edits: &[(f64, usize, String)], len: usize) -> Vec<(Range<usize>, String)> {
    let mut sorted: Vec<(Range<usize>, String)> = edits
        .iter()
        .map(|(from, n, text)| (range(*from, *n, len), text.clone()))
        .filter(|(r, text)| !(r.is_empty() && text.is_empty()))
        .collect();
    sorted.sort_by_key(|(r, _)| r.start);
    let mut out: Vec<(Range<usize>, String)> = Vec::new();
    for (r, text) in sorted {
        if out.last().is_none_or(|(last, _)| r.start > last.end) {
            out.push((r, text));
        }
    }
    out
}

fn prepare(
    initial: &str,
    edits: &[(Range<usize>, String)],
    anchors: &[(f64, bool)],
    prepared: bool,
) -> (String, Vec<Option<usize>>, String, Vec<Option<usize>>) {
    let t = TestCore::new();
    let (b, window) = (t.scratch(), t.window());
    t.core
        .update(|cx| cx.edit(b).expect("writable").insert(0, initial).expect("empty"))
        .expect("free");
    let ids: Vec<AnchorId> = t
        .core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let buf = ed.buffers.get_mut(b).expect("scratch");
            anchors
                .iter()
                .map(|&(f, right)| {
                    let gravity = if right { Gravity::Right } else { Gravity::Left };
                    buf.derived().anchors.create(at(f, initial.len()), gravity)
                })
                .collect()
        })
        .expect("free");
    t.core
        .update(|cx| {
            if prepared {
                let (base, version) = {
                    let buf = cx.editor().buffers.get(b).expect("scratch");
                    (buf.text().clone(), buf.version())
                };
                let mut builder = ChangeSet::builder(base.len());
                for (r, text) in edits {
                    builder.replace(r.clone(), text);
                }
                let change = PreparedChange::from_edits(&base, version, builder.build());
                cx.edit(b)
                    .expect("writable")
                    .apply_prepared(change)
                    .expect("fresh");
            } else {
                let mut tx = cx.edit(b).expect("writable");
                for (r, text) in edits.iter().rev() {
                    tx.replace(r.clone(), text).expect("inside");
                }
            }
        })
        .expect("free");
    let positions = |t: &TestCore| {
        t.core
            .update(|cx| {
                let ed = cx.editor();
                ed.flush(b);
                let buf = ed.buffers.get_mut(b).expect("scratch");
                ids.iter()
                    .map(|a| buf.derived().anchors.pos(*a))
                    .collect::<Vec<_>>()
            })
            .expect("free")
    };
    let (text, after) = (t.text(b), positions(&t));
    t.core
        .update(|cx| ned_core::edit::commit::undo(cx, window, 1, false))
        .expect("free")
        .expect("one step to undo");
    (text, after, t.text(b), positions(&t))
}

#[test]
fn a_rollback_restores_the_text_the_anchors_and_the_selections() {
    let t = TestCore::new();
    let (b, window) = (t.scratch(), t.window());
    t.core
        .update(|cx| {
            cx.edit(b)
                .expect("writable")
                .insert(0, "hello world")
                .expect("empty")
        })
        .expect("free");
    let anchor = t
        .core
        .update(|cx| {
            let ed = cx.editor();
            ed.views[window].sels = ned_text::SelectionSet::new(6);
            // After the edited range, so its position survives the edits and their rollback exactly.
            ed.buffers
                .get_mut(b)
                .map(|buf| buf.derived().anchors.create(8, Gravity::Left))
        })
        .expect("free")
        .expect("scratch exists");
    t.core
        .update(|cx| {
            let mut tx = cx.edit(b).expect("writable");
            tx.delete(0..6).expect("inside");
            tx.insert(0, "goodbye ").expect("inside");
            let ed = cx.editor();
            ed.flush(b);
            ed.views[window].sels = ned_text::SelectionSet::new(0);
            cx.rollback(b);
        })
        .expect("free");
    assert_eq!(t.text(b), "hello world");
    let (pos, head, version) = t
        .core
        .update(|cx| {
            let ed = cx.editor();
            let head = ed.views[window].sels.primary().head;
            let buf = ed.buffers.get_mut(b).expect("scratch");
            let version = buf.version();
            (buf.derived().anchors.pos(anchor), head, version)
        })
        .expect("free");
    assert_eq!(pos, Some(8));
    assert_eq!(head, 6, "the issuing view's selections are restored");
    assert_eq!(version, Version(1), "a rolled-back transaction makes no version");
}

#[test]
fn a_rollback_or_a_rewind_puts_back_the_cursors_of_other_windows_inside_a_deletion() {
    let t = TestCore::new();
    let (b, window) = (t.scratch(), t.window());
    let other = t
        .core
        .update(|cx| {
            cx.edit(b)
                .expect("writable")
                .insert(0, "hello world")
                .expect("empty");
            ned_core::edit::commit::commit_buffer(cx, b);
            let other = ned_core::view::ops::split(cx, window, ned_core::view::Axis::Vertical, false, None)
                .expect("a split");
            let ed = cx.editor();
            ed.views[window].sels = ned_text::SelectionSet::new(0);
            ed.views[other].sels = ned_text::SelectionSet::new(8);
            other
        })
        .expect("free");
    let head = |cx: &mut Cx<'_>| cx.editor().views[other].sels.primary().head;
    t.core
        .update(|cx| {
            cx.edit(b).expect("writable").delete(6..11).expect("inside");
            cx.editor().flush(b);
            assert_eq!(head(cx), 6, "collapsed into the deletion's start");
            cx.rollback(b);
            assert_eq!(head(cx), 8, "a rollback puts it back");

            cx.edit(b).expect("writable").insert(0, ">").expect("inside");
            let section = begin_explicit(cx, b, Caps::empty()).expect("scratch exists");
            cx.edit(b).expect("writable").delete(7..12).expect("inside");
            cx.editor().flush(b);
            assert_eq!(head(cx), 7);
            abort_explicit(cx, section);
            assert_eq!(head(cx), 9, "a rewind puts it back where the section started");
            cx.rollback(b);
        })
        .expect("free");
    assert_eq!(t.text(b), "hello world");
}

fn read_only() -> SpanPatch {
    SpanPatch {
        keys: SpanKeys::READ_ONLY,
        props: SpanProps {
            read_only: Some(true),
            sticky: Sticky {
                front: SpanKeys::empty(),
                rear_nonsticky: SpanKeys::all(),
            },
            ..SpanProps::default()
        },
    }
}

fn read_only_positions(t: &TestCore, b: BufferId) -> Vec<usize> {
    t.core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let buf = ed.buffers.get_mut(b).expect("the buffer exists");
            let len = buf.text().len();
            let spans = buf.derived().spans;
            (0..len)
                .filter(|&p| spans.at(p).is_some_and(|s| s.read_only == Some(true)))
                .collect()
        })
        .expect("free")
}

#[test]
fn undo_restores_spans_set_after_edits_in_the_same_transaction() {
    for prepared in [false, true] {
        let t = TestCore::new();
        let (b, window) = (t.scratch(), t.window());
        t.core
            .update(|cx| {
                cx.edit(b)
                    .expect("writable")
                    .insert(0, "hello world")
                    .expect("empty")
            })
            .expect("free");
        let change = prepared.then(|| {
            t.core
                .read(|r| {
                    let buf = r.editor().buffers.get(b).expect("scratch");
                    let mut builder = ChangeSet::builder(buf.text().len());
                    builder.insert(0, "XX");
                    PreparedChange::from_edits(buf.text(), buf.version(), builder.build())
                })
                .expect("free")
        });
        t.core
            .update(|cx| {
                let mut tx = cx.edit(b).expect("writable");
                if let Some(change) = change {
                    tx.apply_prepared(change).expect("fresh");
                } else {
                    tx.insert(0, "XX").expect("inside");
                }
                // "hello" now lies at 2..7, "rl" at 10..12.
                tx.set_span(2..7, read_only()).expect("inside");
                tx.set_span(10..12, read_only()).expect("inside");
            })
            .expect("free");
        assert_eq!(read_only_positions(&t, b), [2, 3, 4, 5, 6, 10, 11]);
        t.core
            .update(|cx| ned_core::edit::commit::undo(cx, window, 1, false))
            .expect("free")
            .expect("one step to undo");
        assert_eq!(t.text(b), "hello world");
        assert!(read_only_positions(&t, b).is_empty());
    }
}

#[test]
fn a_jump_that_changes_nothing_keeps_a_later_redo_modified() {
    let t = TestCore::new();
    let (b, window) = (t.scratch(), t.window());
    for (at, s) in [(0, "a"), (1, "b")] {
        t.core
            .update(|cx| cx.edit(b).expect("writable").insert(at, s).expect("inside"))
            .expect("free");
    }
    let modified = |t: &TestCore| {
        t.core
            .read(|r| r.editor().buffers.get(b).expect("scratch").modified())
            .expect("free")
    };
    t.core
        .update(|cx| {
            // Quitting the undo tree where it opened still applies an empty plan.
            let history = cx.editor().buffers.get(b).expect("scratch").history();
            let plan = history.plan_goto(history.current());
            ned_core::edit::commit::apply_undo_plan(cx, window, plan)
        })
        .expect("free")
        .expect("an empty plan applies");
    t.core
        .update(|cx| ned_core::edit::commit::undo(cx, window, 1, false))
        .expect("free")
        .expect("one step to undo");
    assert_eq!(t.text(b), "a");
    t.core
        .update(|cx| cx.editor().buffers.get_mut(b).expect("scratch").set_unmodified())
        .expect("free");
    assert!(!modified(&t), "saved after the undo");
    t.core
        .update(|cx| ned_core::edit::commit::redo(cx, window, 1))
        .expect("free")
        .expect("the undo to redo");
    assert_eq!(t.text(b), "ab");
    assert!(modified(&t), "the redone text is not the saved one");
}

#[test]
fn undoing_and_redoing_span_changes_alone_commits_a_version() {
    let t = TestCore::new();
    let (b, window) = (t.scratch(), t.window());
    t.core
        .update(|cx| cx.edit(b).expect("writable").insert(0, "hello").expect("empty"))
        .expect("free");
    t.core
        .update(|cx| {
            cx.edit(b)
                .expect("writable")
                .set_span(1..3, read_only())
                .expect("inside");
        })
        .expect("free");
    let version = |t: &TestCore| {
        t.core
            .read(|r| r.editor().buffers.get(b).expect("scratch").version())
            .expect("free")
    };
    let spanned = version(&t);
    assert_eq!(read_only_positions(&t, b), [1, 2]);
    t.core
        .update(|cx| ned_core::edit::commit::undo(cx, window, 1, false))
        .expect("free")
        .expect("the span change to undo");
    assert!(read_only_positions(&t, b).is_empty());
    let undone = version(&t);
    assert!(undone > spanned, "views redraw the removed span");
    t.core
        .update(|cx| ned_core::edit::commit::redo(cx, window, 1))
        .expect("free")
        .expect("the undo to redo");
    assert_eq!(read_only_positions(&t, b), [1, 2]);
    assert!(version(&t) > undone, "views redraw the restored span");
    assert_eq!(t.text(b), "hello");
}

#[test]
fn prepared_changes_apply_only_at_their_base_before_any_edit() {
    let t = TestCore::new();
    let b = t.scratch();
    t.core
        .update(|cx| {
            cx.edit(b)
                .expect("writable")
                .insert(0, "one\ntwo\n")
                .expect("empty")
        })
        .expect("free");
    let (base, version) = t
        .core
        .read(|r| {
            let buf = r.editor().buffers.get(b).expect("scratch");
            (buf.text().clone(), buf.version())
        })
        .expect("free");
    let prepared = PreparedChange::from_text(&base, version, Text::from("one\n2\nthree\n"));
    let stale = PreparedChange::from_text(&base, Version(0), Text::from("x"));
    let applied = t
        .core
        .update(|cx| {
            let mut tx = cx.edit(b).expect("writable");
            let refused = tx.apply_prepared(stale);
            let ok = tx.apply_prepared(prepared.clone());
            let again = tx.apply_prepared(prepared);
            (refused, ok, again)
        })
        .expect("free");
    assert_eq!(applied, (Err(EditError::Stale), Ok(()), Err(EditError::Stale)));
    assert_eq!(t.text(b), "one\n2\nthree\n");
    let mut builder = ChangeSet::builder(0);
    builder.insert(0, "x");
    let late = PreparedChange::from_edits(&Text::new(), Version(0), builder.build());
    let after_edit = t
        .core
        .update(|cx| {
            let mut tx = cx.edit(b).expect("writable");
            tx.insert(0, "!").expect("inside");
            tx.apply_prepared(late)
        })
        .expect("free");
    assert_eq!(
        after_edit,
        Err(EditError::Stale),
        "a transaction with edits refuses prepared changes"
    );
}

#[test]
fn loading_buffers_and_read_only_spans_refuse_edits() {
    let t = TestCore::new();
    let b = t.scratch();
    t.core
        .update(|cx| {
            cx.edit(b)
                .expect("writable")
                .insert(0, "label: input")
                .expect("empty")
        })
        .expect("free");
    let refused = t
        .core
        .update(|cx| {
            let mut tx = cx.edit(b).expect("writable");
            tx.set_span(0..7, read_only()).expect("inside");
            let delete_label = tx.delete(2..4);
            let insert_inside = tx.insert(3, "x");
            let insert_after = tx.insert(7, "y");
            let insert_before = tx.insert(0, "z");
            (delete_label, insert_inside, insert_after, insert_before)
        })
        .expect("free");
    assert!(matches!(refused.0, Err(EditError::ReadOnly(_))));
    assert!(matches!(refused.1, Err(EditError::ReadOnly(_))));
    assert_eq!(refused.2, Ok(()), "the label is not sticky at its end");
    assert_eq!(refused.3, Ok(()), "the label is not front-sticky");
    assert_eq!(t.text(b), "zlabel: yinput");
    let loading = t
        .core
        .update(|cx| {
            if let Some(buf) = cx.editor().buffers.get_mut(b) {
                buf.flags.insert(BufferFlags::LOADING);
            }
            cx.edit(b).expect("the transaction opens").insert(0, "x")
        })
        .expect("free");
    assert!(matches!(loading, Err(EditError::ReadOnly(m)) if m.contains("is loading")));
}

#[test]
fn the_end_refuses_joins_and_rolls_back_a_late_commit() {
    let t = TestCore::new();
    let b = t.scratch();
    t.core
        .update(|cx| {
            let version = cx.editor().buffers.get(b).expect("scratch").version();
            let tx = begin_explicit(cx, b, Caps::WRITABLE).expect("open");
            cx.edit(b)
                .expect("writable")
                .insert(0, "unfinished")
                .expect("insert");
            ned_core::server::decide_end(cx);
            let err = begin_explicit(cx, b, Caps::WRITABLE).expect_err("cannot join");
            assert!(matches!(err, EditError::ReadOnly(_)));
            assert_eq!(end_explicit(cx, tx), Err(err));
            assert_eq!(cx.editor().buffers.get(b).expect("scratch").version(), version);
        })
        .expect("free");
    assert_eq!(t.text(b), "");
}

#[test]
fn explicit_transactions_commit_alone_or_undo_only_their_own_edits() {
    let t = TestCore::new();
    let b = t.scratch();
    let version = |cx: &mut Cx<'_>| cx.editor().buffers.get(b).expect("scratch").version();
    t.core
        .update(|cx| {
            let before = version(cx);
            let opened = begin_explicit(cx, b, Caps::empty()).expect("scratch exists");
            cx.edit(b).expect("writable").insert(0, "one ").expect("empty");
            end_explicit(cx, opened).expect("committed");
            assert_eq!(
                version(cx),
                before.next(),
                "an explicit transaction commits at its end"
            );
            cx.edit(b).expect("writable").insert(4, "two ").expect("inside");
            let joined = begin_explicit(cx, b, Caps::empty()).expect("scratch exists");
            cx.edit(b).expect("writable").insert(8, "three").expect("inside");
            abort_explicit(cx, joined);
        })
        .expect("free");
    assert_eq!(
        t.text(b),
        "one two ",
        "a failed section undoes only its own edits"
    );
    let edits = t
        .core
        .update(|cx| {
            cx.edit(b)
                .expect("writable")
                .set_span(0..3, read_only())
                .expect("inside");
            let writable = begin_explicit(cx, b, Caps::WRITABLE).expect("scratch exists");
            let inside = cx.edit(b).expect("writable").insert(1, "Z");
            end_explicit(cx, writable).expect("committed");
            let after = cx.edit(b).expect("writable").insert(3, "x");
            (inside, after)
        })
        .expect("free");
    assert_eq!(edits.0, Ok(()), "a writable section edits read-only text");
    assert!(
        matches!(edits.1, Err(EditError::ReadOnly(_))),
        "the transaction is not writable after the section"
    );
}
