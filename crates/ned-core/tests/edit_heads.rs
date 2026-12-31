// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use common::TestCore;
use ned_base::{BufferId, FaceId, NamespaceId, ViewId};
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::command::dispatch::ResolvedCall;
use ned_core::command::{Args, CmdResult, CommandDef, Handler, Invocation, InvokeOrigin, Prefix};
use ned_core::cx::Cx;
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::{Caps, Origin};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::select::ops;
use ned_core::view;
use ned_display::{InputOrigin, KeySeq};
use ned_text::{
    DecorKind, DecorScope, Decoration, FoldPlaceholder, Gravity, Reveal, Selection, SelectionSet, SpanKeys,
    SpanPatch, SpanProps,
};
use smallvec::SmallVec;

fn scratch(t: &TestCore, text: &str) -> (BufferId, ViewId) {
    let (b, view) = (t.scratch(), t.window());
    t.core
        .update(|cx| {
            cx.edit(b).expect("writable").insert(0, text).expect("empty");
            commit_buffer(cx, b);
        })
        .expect("free");
    (b, view)
}

fn jump(t: &TestCore, b: BufferId, view: ViewId, from: usize, to: usize) -> usize {
    t.core
        .update(|cx| {
            cx.editor().views[view].sels = SelectionSet::new(from);
            let len = cx.editor().buffers.get(b).expect("scratch").text().len();
            cx.edit(b)
                .expect("writable")
                .insert(len, " ")
                .expect("at the end");
            let ed = cx.editor();
            ed.flush(b);
            ed.views[view].sels.set(0, Selection::at(to));
            commit_buffer(cx, b);
            cx.editor().views[view].sels.primary().head
        })
        .expect("free")
}

#[test]
fn heads_inside_hidden_text_move_to_the_side_they_came_from() {
    let t = TestCore::new();
    let (b, view) = scratch(&t, "line 0\nline 1\nline 2\nline 3\nline 4\n");
    t.core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let fold = Decoration {
                range: 7..21,
                kind: DecorKind::Fold {
                    placeholder: FoldPlaceholder::None,
                    reveal: Reveal::Never,
                },
                priority: 0,
                scope: DecorScope::Buffer,
                gravity: (Gravity::Left, Gravity::Right),
                evaporate: false,
                data: None,
            };
            ed.buffers
                .get_mut(b)
                .expect("scratch")
                .derived()
                .decor
                .add(NamespaceId(0), fold);
        })
        .expect("free");
    assert_eq!(
        jump(&t, b, view, 2, 10),
        6,
        "from before: the end of the line before the fold"
    );
    assert_eq!(
        jump(&t, b, view, 30, 10),
        21,
        "from after: the start of the line after it"
    );
    assert_eq!(
        jump(&t, b, view, 2, 7),
        6,
        "the first hidden line's start is hidden too"
    );
    assert_eq!(jump(&t, b, view, 2, 24), 24, "outside the fold nothing moves");
    t.core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let conceal = Decoration {
                range: 21..24,
                kind: DecorKind::Conceal { replacement: None },
                priority: 0,
                scope: DecorScope::Buffer,
                gravity: (Gravity::Left, Gravity::Right),
                evaporate: false,
                data: None,
            };
            ed.buffers
                .get_mut(b)
                .expect("scratch")
                .derived()
                .decor
                .add(NamespaceId(0), conceal);
        })
        .expect("free");
    assert_eq!(
        jump(&t, b, view, 30, 22),
        24,
        "inside a conceal, from after: its end"
    );
    assert_eq!(
        jump(&t, b, view, 2, 22),
        21,
        "inside a conceal, from before: its start"
    );
    assert_eq!(
        jump(&t, b, view, 30, 21),
        21,
        "a conceal's start is not inside it, though a fold ends there"
    );
    t.core
        .update(|cx| {
            let patch = SpanPatch {
                keys: SpanKeys::INTANGIBLE,
                props: SpanProps {
                    intangible: Some(true),
                    ..SpanProps::default()
                },
            };
            cx.edit(b)
                .expect("writable")
                .set_span(28..34, patch)
                .expect("inside");
            commit_buffer(cx, b);
        })
        .expect("free");
    assert_eq!(
        jump(&t, b, view, 35, 30),
        34,
        "heads never rest in intangible text"
    );
}

#[test]
fn fields_bound_motion() {
    let t = TestCore::new();
    let (b, _) = scratch(&t, "Find file: ~/notes");
    t.core
        .update(|cx| {
            let patch = SpanPatch {
                keys: SpanKeys::FIELD | SpanKeys::FACE,
                props: SpanProps {
                    field: Some("prompt".into()),
                    face: Some(FaceId(1)),
                    ..SpanProps::default()
                },
            };
            cx.edit(b)
                .expect("writable")
                .set_span(0..11, patch)
                .expect("inside");
            commit_buffer(cx, b);
            let ed = cx.editor();
            assert_eq!(ops::field_bounds(ed, b, 3), 0..11);
            assert_eq!(
                ops::field_bounds(ed, b, 11),
                11..18,
                "point after the prompt is in the input"
            );
            assert_eq!(
                ops::field_bounds(ed, b, 18),
                11..18,
                "the end of the text belongs to the last field"
            );
            assert_eq!(
                ops::constrain_to_field(ed, b, 0, 15),
                11,
                "C-a stops after the prompt"
            );
            assert_eq!(ops::constrain_to_field(ed, b, 13, 15), 13);
        })
        .expect("free");
}

thread_local! {
    static STEP: std::cell::Cell<Option<ned_core::UndoStep>> = const { std::cell::Cell::new(None) };
}

fn append_command(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    STEP.set(cx.undo_step());
    let len = cx
        .editor()
        .buffers
        .get(inv.buffer)
        .expect("a buffer")
        .text()
        .len();
    cx.edit(inv.buffer)
        .expect("writable")
        .insert(len, "!")
        .expect("at the end");
    Ok(())
}

fn run_append(t: &TestCore, view: ViewId) {
    let (command, frame) = t
        .core
        .update(|cx| {
            assert_eq!(cx.undo_step(), None, "outside an invocation");
            let ed = cx.editor();
            let unit = ed.units.open("test");
            let append = Handler::Sync(append_command);
            let def = CommandDef::anywhere("test.append", "Append a mark.", append);
            let command = Registrar::new(ed, unit, OwnerClass::User).command(def);
            (command.expect("registers"), ed.focused_frame().expect("a frame"))
        })
        .expect("free");
    let call = ResolvedCall {
        command,
        keys: KeySeq::Keys(SmallVec::new()),
        origin: InvokeOrigin::Key,
        input: InputOrigin::Interactive,
        args: Some(Args::default()),
        prefix: Some(Prefix::None),
        shift_translated: false,
        frame,
        view,
        press: None,
    };
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        ned_core::command::dispatch::dispatch(&t.core, call);
    });
}

/// An intervening edit or save forces the late edit into its own undo step.
#[test]
fn an_edit_after_its_command_ended_joins_the_command_s_undo_step() {
    for (between, undone) in [("nothing", "hello"), ("an edit", "hello!?"), ("a save", "hello!")] {
        let t = TestCore::new();
        let (b, view) = scratch(&t, "hello");
        run_append(&t, view);
        assert_eq!(t.text(b), "hello!");
        t.core
            .update(|cx| match between {
                "an edit" => cx.edit(b).expect("writable").insert(6, "?").expect("at the end"),
                "a save" => cx.editor().buffers.get_mut(b).expect("scratch").set_unmodified(),
                _ => {}
            })
            .expect("free");
        t.core
            .update(|cx| {
                cx.edit_in_step(b, Origin::User, Caps::empty(), STEP.get())
                    .expect("writable")
                    .insert(0, "oh, ")
                    .expect("at the start");
            })
            .expect("free");
        assert!(t.text(b).starts_with("oh, hello!"));
        t.core
            .update(|cx| ned_core::edit::commit::undo(cx, view, 1, false))
            .expect("free")
            .expect("one step to undo");
        assert_eq!(t.text(b), undone, "after {between}");
    }
}

/// A late edit has no cursor of its own, even if another window now has focus.
#[test]
fn an_edit_that_finishes_a_command_records_the_command_s_cursors() {
    for (focus, edited) in [
        ("the other window", false),
        ("the other window", true),
        ("another buffer", false),
    ] {
        let t = TestCore::new();
        let (b, view) = scratch(&t, "hello");
        t.core
            .update(|cx| cx.editor().views[view].sels = SelectionSet::new(3))
            .expect("free");
        run_append(&t, view);
        t.core
            .update(|cx| {
                if edited {
                    cx.edit(b).expect("writable").insert(6, "?").expect("at the end");
                    commit_buffer(cx, b);
                }
                if focus == "another buffer" {
                    let other = cx
                        .editor()
                        .create_buffer(BufferSpec::new("other", BufferKind::Special));
                    view::ops::show(cx.editor(), view, other).expect("shown");
                } else {
                    let below =
                        view::ops::split(cx, view, view::Axis::Vertical, true, None).expect("a split");
                    view::ops::select(cx.editor(), below).expect("a window");
                    cx.editor().views[below].sels = SelectionSet::new(1);
                }
                cx.edit_in_step(b, Origin::User, Caps::empty(), STEP.get())
                    .expect("writable")
                    .insert(0, "oh, ")
                    .expect("at the start");
            })
            .expect("free");
        let head = |redo: bool| {
            t.core
                .update(|cx| {
                    let view = view::ops::show(cx.editor(), view, b).expect("shown");
                    if redo {
                        ned_core::edit::commit::redo(cx, view, 1).expect("one step to redo");
                    } else {
                        ned_core::edit::commit::undo(cx, view, 1, false).expect("one step to undo");
                    }
                    cx.editor().views[view].sels.primary().head
                })
                .expect("free")
        };
        assert_eq!(head(false), 3, "undo: {focus}, edited {edited}");
        assert_eq!(head(true), 7, "redo: {focus}, edited {edited}");
    }
}
