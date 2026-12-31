// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Live edits share the invocation's undo merge key. Sessions started outside a command
//! get their own invocation id.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use ned_base::BufferId;
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::CmdError;
use ned_core::cx::{AsyncCx, ReadCx};
use ned_core::list::editable::{self, CommitReport, EditPolicy, EditTarget, FieldEdit, FieldSpec};
use ned_core::list::index::{Item, ItemKind};
use ned_core::mode::{self as modes, activate};
use ned_text::Text;

use crate::common::{Editable, TestCore};

struct Lines {
    source: BufferId,
}

impl EditTarget for Lines {
    fn fields(&self, cx: &ReadCx<'_>, buf: BufferId) -> Vec<FieldSpec> {
        let b = cx.editor().buffers.get(buf).expect("the list");
        let text = b.text();
        (0..text.line_count())
            .filter_map(|line| {
                let range = text.line_range(line);
                let shown = text.get_slice(range.clone())?.to_string();
                let at = shown.find(": ")? + 2;
                Some(FieldSpec::new(
                    range.start + at..range.end,
                    b.items.at(range.start),
                ))
            })
            .collect()
    }

    fn policy(&self) -> EditPolicy {
        EditPolicy::Live
    }

    fn commit(&self, _: AsyncCx, edits: Vec<FieldEdit>) -> LocalBoxFuture<'static, CommitReport> {
        let applied = edits.len();
        Box::pin(async move {
            CommitReport {
                applied,
                rejected: Vec::new(),
                unsaved: Vec::new(),
            }
        })
    }

    fn live(&self, cx: AsyncCx, e: FieldEdit) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        let source = self.source;
        Box::pin(async move {
            cx.update(|cx| {
                let line = u32::try_from(e.field).expect("a line");
                let range = cx
                    .editor()
                    .buffers
                    .get(source)
                    .expect("the source")
                    .text()
                    .line_range(line);
                cx.edit(source)
                    .and_then(|mut tx| tx.replace(range, &e.new))
                    .map_err(|err| CmdError::user(err.to_string()))
            })?
        })
    }
}

fn setup(t: &TestCore) -> (BufferId, BufferId) {
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let source = ed.create_buffer(
                BufferSpec::new("notes.txt", BufferKind::Scratch).with_text(Text::from("one\ntwo\nthree\n")),
            );
            let list = ed.create_buffer(
                BufferSpec::new("Occur", BufferKind::Special)
                    .with_text(Text::from("0: one\n1: two\n2: three\n"))
                    .with_flags(BufferFlags::READ_ONLY),
            );
            let mode = modes::named(ed, "list").expect("the list mode");
            activate::set_major(cx, list, mode).expect("a list");
            let b = cx.editor().buffers.get_mut(list).expect("the list");
            for (start, end) in [(0, 7), (7, 14), (14, 23)] {
                b.items.insert(start..end, Item::new(ItemKind::Match));
            }
            b.items.behavior = Some(Rc::new(Editable(Rc::new(Lines { source }))));
            (source, list)
        })
        .expect("free")
}

fn type_at_end(core: &AsyncCx, list: BufferId, line: u32, text: &str) {
    core.update(|cx| {
        let end = cx
            .editor()
            .buffers
            .get(list)
            .expect("the list")
            .text()
            .line_range(line)
            .end;
        cx.edit(list)
            .expect("writable")
            .insert(end, text)
            .expect("inside the field");
    })
    .expect("free");
}

fn nodes(core: &AsyncCx, b: BufferId) -> usize {
    core.read(|r| {
        r.editor()
            .buffers
            .get(b)
            .expect("a buffer")
            .history()
            .node_count()
    })
    .expect("free")
}

async fn run_ready() {
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

fn with_session(test: impl AsyncFnOnce(&AsyncCx, BufferId, BufferId)) {
    let t = TestCore::new();
    let (source, list) = setup(&t);
    common::with_loop(t, async |core| {
        editable::start(core, list).await.expect("editing");
        test(core, source, list).await;
    });
}

#[test]
fn a_sessions_deliveries_make_one_undo_node_in_their_source() {
    with_session(async |core, source, list| {
        let before = nodes(core, source);
        for (k, c) in "abcdefghijkl".chars().enumerate() {
            type_at_end(core, list, u32::from(k % 2 == 1), &c.to_string());
            // Yield so queued edits to the same field reach the source separately.
            run_ready().await;
        }
        let text = core
            .read(|r| {
                let text = r.editor().buffers.get(source).expect("the source").text();
                text.slice(0..text.len()).to_string()
            })
            .expect("free");
        assert_eq!(text, "oneacegik\ntwobdfhjl\nthree\n");
        assert_eq!(nodes(core, source), before + 1, "twelve deliveries, one node");
    });
}

#[test]
fn an_edit_typed_in_the_source_between_deliveries_splits_the_node() {
    with_session(async |core, source, list| {
        let before = nodes(core, source);
        type_at_end(core, list, 0, "a");
        run_ready().await;
        type_at_end(core, list, 0, "b");
        run_ready().await;
        assert_eq!(nodes(core, source), before + 1);
        core.update(|cx| {
            cx.edit(source)
                .expect("writable")
                .insert("oneab\ntwo\n".len(), "x")
                .expect("an edit of the third line");
        })
        .expect("free");
        assert_eq!(
            nodes(core, source),
            before + 2,
            "the typed edit is a node of its own"
        );
        type_at_end(core, list, 1, "c");
        run_ready().await;
        assert_eq!(
            nodes(core, source),
            before + 3,
            "the delivery after it no longer joins the session's node"
        );
    });
}
