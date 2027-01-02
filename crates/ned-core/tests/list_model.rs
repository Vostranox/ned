// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

mod list {
    use std::borrow::Cow;
    use std::cell::{Cell, RefCell};
    use std::ops::Range;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    use futures_util::future::LocalBoxFuture;
    use ned_base::{BufferId, ColumnUnit, FaceId, ItemKey, ViewId};
    use ned_core::buffer::{BufferFlags, BufferKind, BufferProvider, BufferSpec, Refresh};
    use ned_core::command::{CmdError, CmdResult};
    use ned_core::cx::AsyncCx;
    use ned_core::diagnostics::store::Severity;
    use ned_core::edit::open_tx::{Caps, Origin};
    use ned_core::list::editable::{self, CommitReport, EditPolicy, EditTarget, FieldEdit, FieldSpec};
    use ned_core::list::index::{FileRef, Item, ItemKind, LocPos, Target, Visit};
    use ned_core::list::locus as service;
    use ned_core::list::{provider, target};
    use ned_core::mode::{self as modes, activate};
    use ned_core::runtime::{CoreLoop, PublishedViews};
    use ned_core::section::keyed::keyed_doc;
    use ned_core::section::{KeyedBlock, render_doc, render_inline};
    use ned_core::view::{Axis, WindowTree};
    use ned_display::input_lane;
    use ned_text::{Selection, SpanKeys, SpanPatch, SpanProps, Text};
    use tokio::task::LocalSet;

    use crate::common::{Editable, TestCore, with_loop};

    fn list(t: &TestCore, name: &str, lines: &[(&str, Item)]) -> (BufferId, Vec<ItemKey>) {
        let text: String = lines.iter().map(|(l, _)| format!("{l}\n")).collect();
        t.core
            .update(|cx| {
                let ed = cx.editor();
                let buf = ed.create_buffer(
                    BufferSpec::new(name, BufferKind::Special)
                        .with_text(Text::from(text.as_str()))
                        .with_flags(BufferFlags::READ_ONLY),
                );
                let mode = modes::named(ed, "list").expect("the list mode");
                activate::set_major(cx, buf, mode).expect("a list");
                let ed = cx.editor();
                let b = ed.buffers.get_mut(buf).expect("the list");
                let mut at = 0;
                let keys = lines
                    .iter()
                    .map(|(line, item)| {
                        let end = at + line.len() + 1;
                        let key = b.items.insert(at..end, item.clone());
                        at = end;
                        key
                    })
                    .collect();
                (buf, keys)
            })
            .expect("free")
    }

    fn set_target(t: &TestCore, buf: BufferId, target: Rc<dyn EditTarget>) {
        crate::common::update(t, |cx| {
            cx.editor().buffers.get_mut(buf).expect("the list").items.behavior =
                Some(Rc::new(Editable(target)));
        });
    }

    fn show(t: &TestCore, buf: BufferId, at: usize) -> ViewId {
        let view = t.window();
        t.core
            .update(|cx| {
                let ed = cx.editor();
                ed.show_buffer(view, buf);
                let v = ed.views.get_mut(view).expect("the window");
                let primary = v.sels.primary_index();
                v.sels.set(primary, Selection::at(at));
            })
            .expect("free");
        view
    }

    async fn run_ready() {
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
    }

    #[derive(Default)]
    struct Fields {
        commits: RefCell<Vec<Vec<FieldEdit>>>,
    }

    fn colon_fields(cx: &ned_core::cx::ReadCx<'_>, buf: BufferId) -> Vec<FieldSpec> {
        let b = cx.editor().buffers.get(buf).expect("the list");
        let text = b.text().slice(0..b.text().len()).to_string();
        let mut at = 0;
        text.lines()
            .filter_map(|line| {
                let start = at;
                at += line.len() + 1;
                line.find(": ")
                    .map(|i| FieldSpec::new(start + i + 2..start + line.len(), b.items.at(start)))
            })
            .collect()
    }

    impl EditTarget for Fields {
        fn fields(&self, cx: &ned_core::cx::ReadCx<'_>, buf: BufferId) -> Vec<FieldSpec> {
            colon_fields(cx, buf)
        }

        fn policy(&self) -> EditPolicy {
            EditPolicy::OnCommit
        }

        fn commit(&self, _: AsyncCx, edits: Vec<FieldEdit>) -> LocalBoxFuture<'static, CommitReport> {
            let applied = edits.len();
            self.commits.borrow_mut().push(edits);
            Box::pin(async move {
                CommitReport {
                    applied,
                    rejected: Vec::new(),
                    unsaved: Vec::new(),
                }
            })
        }
    }

    mod editing {
        use super::*;

        fn grep_list(t: &TestCore) -> BufferId {
            let lines = [
                ("a.rs:1: alpha", Item::new(ItemKind::Match)),
                ("a.rs:2: beta", Item::new(ItemKind::Match)),
            ];
            let (buf, _) = list(t, "grep", &lines);
            show(t, buf, 0);
            buf
        }

        fn insert(t: &TestCore, buf: BufferId, at: usize, text: &str) -> Result<(), String> {
            t.core
                .update(|cx| {
                    let inserted = cx
                        .edit(buf)
                        .map_err(|e| e.to_string())
                        .and_then(|mut tx| tx.insert(at, text).map_err(|e| e.to_string()));
                    if inserted.is_err() {
                        cx.rollback(buf);
                    }
                    inserted
                })
                .expect("free")
        }

        /// A face splits the read-only run. Only field boundaries determine where edits are allowed.
        /// Read-only spans alone cannot prevent insertions at the ends of the buffer.
        #[test]
        fn a_session_takes_text_at_its_fields_only() {
            let t = TestCore::new();
            let buf = grep_list(&t);
            let second = "a.rs:1: alpha\n".len();
            t.core
                .update(|cx| {
                    let mut tx = cx
                        .edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
                        .expect("writable");
                    let patch = SpanPatch {
                        keys: SpanKeys::FACE,
                        props: SpanProps {
                            face: Some(FaceId(1)),
                            ..SpanProps::default()
                        },
                    };
                    tx.set_span(second..second + 4, patch)
                        .expect("a styled file name");
                })
                .expect("free");
            let target = Rc::new(Fields::default());
            set_target(&t, buf, target.clone());
            let local = LocalSet::new();
            local
                .block_on(&t.rt, editable::start(&t.core, buf))
                .expect("editing");
            let field = second + "a.rs:2: ".len();
            let end = field + "beta\n".len();
            let taken: Vec<usize> = [end, field - 1, second + 4, second, 0]
                .into_iter()
                .filter(|&at| insert(&t, buf, at, "x").is_ok())
                .collect();
            assert!(
                taken.is_empty(),
                "text was taken outside the fields, at {taken:?}"
            );
            insert(&t, buf, end - 1, "!").expect("a field's end takes text");
            insert(&t, buf, field, ">").expect("a field's start takes text");
            t.core
                .update(|cx| cx.edit(buf).expect("writable").delete(field..end + 1).map(drop))
                .expect("free")
                .expect("a field can be emptied");
            insert(&t, buf, field, "gamma").expect("an empty field takes text");
            local
                .block_on(&t.rt, editable::commit(&t.core, buf))
                .expect("committed");
            let commits = target.commits.borrow();
            let edits: Vec<_> = commits.iter().flatten().map(|e| (e.field, &*e.new)).collect();
            assert_eq!(edits, [(1, "gamma")]);
        }

        #[test]
        fn edits_keep_their_original_text_after_many_changes_shift_later_fields() {
            let t = TestCore::new();
            let long = "猫".repeat(1000);
            let first = format!("a: {long}");
            let lines = [
                (first.as_str(), Item::new(ItemKind::Match)),
                ("b: unchanged", Item::new(ItemKind::Match)),
                ("c: ", Item::new(ItemKind::Match)),
            ];
            let (buf, _) = list(&t, "grep", &lines);
            let target = Rc::new(Fields::default());
            set_target(&t, buf, target.clone());
            let local = LocalSet::new();
            local
                .block_on(&t.rt, editable::start(&t.core, buf))
                .expect("editing");
            insert(&t, buf, t.text(buf).len() - 1, "last").expect("empty field");
            for _ in 0..16 {
                insert(&t, buf, first.len(), "!").expect("first field");
            }
            local
                .block_on(&t.rt, editable::commit(&t.core, buf))
                .expect("committed");
            let commits = target.commits.borrow();
            let edits = &commits[0];
            assert_eq!(edits.len(), 2);
            assert_eq!(edits[0].field, 0);
            assert_eq!(&*edits[0].old, long);
            assert_eq!(&*edits[0].new, format!("{long}{}", "!".repeat(16)));
            assert_eq!(edits[1].field, 2);
            assert_eq!((&*edits[1].old, &*edits[1].new), ("", "last"));
        }

        #[derive(Default)]
        struct Counted(Cell<u32>);

        impl BufferProvider for Counted {
            fn refresh(&self, _: AsyncCx, _: BufferId, _: Refresh) -> LocalBoxFuture<'static, CmdResult> {
                self.0.set(self.0.get() + 1);
                Box::pin(async { Ok(()) })
            }

            fn describe(&self) -> Cow<'static, str> {
                Cow::Borrowed("counted")
            }
        }

        fn listing(size: &str) -> Vec<KeyedBlock> {
            ["a.txt", "b.txt"]
                .iter()
                .map(|name| KeyedBlock::new(name, &format!("{name}: {size}")))
                .collect()
        }

        #[test]
        fn renders_and_refreshes_leave_an_edited_list_alone() {
            let t = TestCore::new();
            let (buf, _) = list(&t, "dir", &[]);
            t.core
                .update(|cx| render_inline(cx, buf, keyed_doc(&listing("10"))))
                .expect("free")
                .expect("rendered");
            let target = Rc::new(Fields::default());
            set_target(&t, buf, target.clone());
            let counted = Rc::new(Counted::default());
            let provider_of: Rc<dyn BufferProvider> = Rc::clone(&counted) as Rc<dyn BufferProvider>;
            t.core
                .update(|cx| cx.editor().buffers.get_mut(buf).expect("the list").provider = Some(provider_of))
                .expect("free");
            let local = LocalSet::new();
            local.block_on(&t.rt, async {
                editable::start(&t.core, buf).await.expect("editing");
                let inline = t
                    .core
                    .update(|cx| render_inline(cx, buf, keyed_doc(&listing("20"))))
                    .expect("free");
                assert!(inline.is_err(), "a render into an edited list is refused");
                let pooled = render_doc(&t.core, buf, None, |_| keyed_doc(&listing("30"))).await;
                assert!(pooled.is_err(), "so is one from the CPU pool");
                assert!(
                    provider::refresh(&t.core, buf, Refresh::Watch).await.is_ok(),
                    "a watcher's refresh waits for the session"
                );
                assert!(
                    provider::refresh(&t.core, buf, Refresh::User).await.is_err(),
                    "`g` is refused"
                );
                assert_eq!(counted.0.get(), 0);
                let report = editable::commit(&t.core, buf).await.expect("committed");
                assert_eq!(report.applied, 0, "nothing was typed, so nothing is edited");
                assert!(report.rejected.is_empty());
                run_ready().await;
            });
            assert_eq!(t.text(buf), "a.txt: 10\nb.txt: 10\n");
            assert!(target.commits.borrow()[0].is_empty());
            assert_eq!(
                counted.0.get(),
                1,
                "the deferred refresh ran once the session ended"
            );
        }

        struct Fixed(Vec<Range<usize>>);

        impl EditTarget for Fixed {
            fn fields(&self, _: &ned_core::cx::ReadCx<'_>, _: BufferId) -> Vec<FieldSpec> {
                self.0
                    .iter()
                    .map(|range| FieldSpec::new(range.clone(), None))
                    .collect()
            }

            fn policy(&self) -> EditPolicy {
                EditPolicy::OnCommit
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
        }

        #[test]
        fn two_fields_cannot_own_the_same_insertion_point() {
            let t = TestCore::new();
            let (buf, _) = list(&t, "fields", &[("ab", Item::new(ItemKind::File))]);
            let local = LocalSet::new();
            for fields in [
                vec![0..1, 1..2],
                vec![0..1, 1..1],
                vec![1..2, 1..1],
                vec![1..1, 1..1],
            ] {
                set_target(&t, buf, Rc::new(Fixed(fields)));
                let err = local.block_on(&t.rt, editable::start(&t.core, buf)).unwrap_err();
                assert_eq!(err.to_string(), "Editable fields must be separated by text");
                assert!(insert(&t, buf, 1, "X").is_err(), "the list stays read-only");
                assert_eq!(t.text(buf), "ab\n");
            }
        }

        #[test]
        fn separated_fields_keep_both_edges_and_abort_independently() {
            let t = TestCore::new();
            let (buf, _) = list(&t, "fields", &[("a|b|", Item::new(ItemKind::File))]);
            set_target(&t, buf, Rc::new(Fixed(vec![0..1, 2..3, 4..4])));
            let local = LocalSet::new();
            local.block_on(&t.rt, editable::start(&t.core, buf)).unwrap();
            insert(&t, buf, 4, "end").unwrap();
            insert(&t, buf, 2, "Y").unwrap();
            insert(&t, buf, 1, "X").unwrap();
            assert_eq!(t.text(buf), "aX|Yb|end\n");
            t.core
                .update(|cx| {
                    let mut tx = cx.edit(buf).unwrap();
                    tx.replace(3..5, "next").unwrap();
                    tx.replace(0..2, "first").unwrap();
                    tx.delete(0..5).unwrap();
                })
                .unwrap();
            assert_eq!(t.text(buf), "|next|end\n");
            local.block_on(&t.rt, editable::abort(&t.core, buf)).unwrap();
            assert_eq!(t.text(buf), "a|b|\n");
        }

        #[test]
        fn abort_refuses_overlapping_fields_after_a_provider_replaces_the_gap() {
            let t = TestCore::new();
            let (buf, _) = list(&t, "fields", &[("a|b", Item::new(ItemKind::File))]);
            set_target(&t, buf, Rc::new(Fixed(vec![0..1, 2..3])));
            let local = LocalSet::new();
            local.block_on(&t.rt, editable::start(&t.core, buf)).unwrap();
            t.core
                .update(|cx| {
                    cx.edit_with(buf, Origin::Provider, Caps::WRITABLE)
                        .unwrap()
                        .replace(0..3, "X")
                        .unwrap();
                })
                .unwrap();
            let err = local.block_on(&t.rt, editable::abort(&t.core, buf)).unwrap_err();
            assert_eq!(
                err.to_string(),
                "Cannot restore overlapping or invalid list fields"
            );
            assert_eq!(t.text(buf), "X\n");
        }

        #[test]
        fn fields_inside_a_character_are_left_out() {
            let t = TestCore::new();
            let (buf, _) = list(&t, "wdired", &[("é: x", Item::new(ItemKind::File))]);
            set_target(&t, buf, Rc::new(Fixed(vec![1..3, 4..5])));
            let local = LocalSet::new();
            local
                .block_on(&t.rt, editable::start(&t.core, buf))
                .expect("editing the field that fits");
            let ranges = t
                .core
                .update(|cx| editable::field_ranges(cx.editor(), buf))
                .expect("free");
            assert_eq!(ranges, vec![4..5]);
            local
                .block_on(&t.rt, editable::abort(&t.core, buf))
                .expect("aborted");
            let inside = Range { start: 1, end: 3 };
            set_target(&t, buf, Rc::new(Fixed(vec![inside])));
            let refused = local.block_on(&t.rt, editable::start(&t.core, buf));
            assert_eq!(
                refused.err().map(|e| e.to_string()).as_deref(),
                Some("This list has nothing to edit")
            );
        }

        fn type_at(core: &AsyncCx, buf: BufferId, at: usize, text: &str) {
            core.update(|cx| {
                cx.edit(buf)
                    .expect("writable")
                    .insert(at, text)
                    .expect("inside a field");
            })
            .expect("free");
        }

        #[derive(Default)]
        struct Picky {
            heard: Rc<RefCell<Vec<(usize, String, String)>>>,
            refuse: Cell<bool>,
            pause: RefCell<Option<Rc<tokio::sync::Notify>>>,
        }

        impl EditTarget for Picky {
            fn fields(&self, cx: &ned_core::cx::ReadCx<'_>, buf: BufferId) -> Vec<FieldSpec> {
                colon_fields(cx, buf)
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

            fn live(&self, _: AsyncCx, e: FieldEdit) -> LocalBoxFuture<'static, Result<(), CmdError>> {
                let refused = self.refuse.get() && e.field == 1;
                let pause = self.pause.take();
                let heard = Rc::clone(&self.heard);
                Box::pin(async move {
                    heard
                        .borrow_mut()
                        .push((e.field, e.old.to_string(), e.new.to_string()));
                    if let Some(gate) = pause {
                        gate.notified().await;
                    }
                    if refused {
                        Err(CmdError::user("a source changed elsewhere"))
                    } else {
                        Ok(())
                    }
                })
            }
        }

        fn heard(target: &Picky) -> Vec<(usize, String, String)> {
            target.heard.borrow().clone()
        }

        fn edit(field: usize, old: &str, new: &str) -> (usize, String, String) {
            (field, old.to_owned(), new.to_owned())
        }

        #[test]
        fn a_second_live_commit_retries_only_the_refused_fields() {
            let t = TestCore::new();
            let buf = grep_list(&t);
            let target = Rc::new(Picky::default());
            set_target(&t, buf, target.clone());
            with_loop(t, async |core| {
                editable::start(core, buf).await.expect("editing");
                target.refuse.set(true);
                type_at(core, buf, "a.rs:1: alpha\na.rs:2: ".len(), "y");
                type_at(core, buf, "a.rs:1: ".len(), "x");
                let report = editable::commit(core, buf).await.expect("partial commit");
                assert_eq!(report.rejected.len(), 1);
                assert_eq!(report.rejected[0].0, 1);
                assert_eq!(
                    heard(&target),
                    [edit(0, "alpha", "xalpha"), edit(1, "beta", "ybeta")]
                );

                target.refuse.set(false);
                target.heard.borrow_mut().clear();
                let report = editable::commit(core, buf).await.expect("retry without typing");
                assert!(report.rejected.is_empty());
                assert_eq!(report.applied, 2);
                assert_eq!(heard(&target), [edit(1, "beta", "ybeta")]);
            });
        }

        #[test]
        fn restoring_the_last_accepted_value_clears_a_live_refusal() {
            let t = TestCore::new();
            let buf = grep_list(&t);
            let target = Rc::new(Picky::default());
            set_target(&t, buf, target.clone());
            with_loop(t, async |core| {
                editable::start(core, buf).await.expect("editing");
                let at = "a.rs:1: alpha\na.rs:2: ".len();
                type_at(core, buf, at, "y");
                run_ready().await;
                target.refuse.set(true);
                type_at(core, buf, at, "z");
                let report = editable::commit(core, buf).await.expect("refusal");
                assert_eq!(report.rejected.len(), 1);
                assert_eq!(
                    heard(&target),
                    [edit(1, "beta", "ybeta"), edit(1, "ybeta", "zybeta")]
                );

                target.heard.borrow_mut().clear();
                core.update(|cx| {
                    cx.edit(buf)
                        .expect("writable")
                        .delete(at..at + 1)
                        .expect("remove z");
                })
                .expect("free");
                let report = editable::commit(core, buf).await.expect("accepted value");
                assert!(report.rejected.is_empty());
                assert_eq!(report.applied, 1);
                assert!(heard(&target).is_empty());
            });
        }

        /// Don't yield before commit or abort, or the loop will deliver the last edit first.
        #[test]
        fn a_live_commit_and_abort_send_the_edits_not_heard_of_yet() {
            let t = TestCore::new();
            let buf = grep_list(&t);
            let target = Rc::new(Picky::default());
            set_target(&t, buf, target.clone());
            with_loop(t, async |core| {
                editable::start(core, buf).await.expect("editing");
                type_at(core, buf, "a.rs:1: alpha\na.rs:2: ".len(), "y");
                run_ready().await;
                type_at(core, buf, "a.rs:1: ".len(), "x");
                target.refuse.set(true);
                assert!(editable::abort(core, buf).await.is_err(), "the target refuses");
                assert_eq!(
                    heard(&target),
                    vec![
                        edit(1, "beta", "ybeta"),
                        edit(0, "alpha", "xalpha"),
                        edit(0, "xalpha", "alpha"),
                        edit(1, "ybeta", "beta"),
                        edit(0, "alpha", "xalpha"),
                    ],
                    "the target ends with what the list shows"
                );
                target.refuse.set(false);
                run_ready().await;
                target.heard.borrow_mut().clear();
                // The target still needs the reversal of the first field.
                core.update(|cx| {
                    let at = "a.rs:1: ".len();
                    cx.edit(buf)
                        .expect("writable")
                        .delete(at..at + 1)
                        .expect("in the field");
                })
                .expect("free");
                type_at(core, buf, "a.rs:1: alpha\na.rs:2: ybeta".len(), "z");
                let report = editable::commit(core, buf).await.expect("committed");
                assert_eq!(
                    heard(&target),
                    vec![edit(0, "xalpha", "alpha"), edit(1, "ybeta", "ybetaz")]
                );
                assert_eq!(report.applied, 1, "one field differs from its original");
            });
        }

        /// The reversal reached the target but it has not replied yet.
        #[test]
        fn dropping_the_wait_for_a_live_abort_takes_the_edits_back() {
            let t = TestCore::new();
            let buf = grep_list(&t);
            let text = t.text(buf);
            let target = Rc::new(Picky::default());
            set_target(&t, buf, target.clone());
            with_loop(t, async |core| {
                editable::start(core, buf).await.expect("editing");
                type_at(core, buf, "a.rs:1: ".len(), "long ");
                run_ready().await;
                let gate = Rc::new(tokio::sync::Notify::new());
                target.pause.replace(Some(Rc::clone(&gate)));
                let mut wait = Box::pin(editable::abort(core, buf));
                assert!(futures_util::poll!(wait.as_mut()).is_pending());
                run_ready().await;
                assert_eq!(
                    heard(&target),
                    [edit(0, "alpha", "long alpha"), edit(0, "long alpha", "alpha")]
                );
                drop(wait);
                let mut commit = Box::pin(editable::commit(core, buf));
                assert!(matches!(
                    futures_util::poll!(commit.as_mut()),
                    std::task::Poll::Ready(Err(_))
                ));
                assert!(editable::abort(core, buf).await.is_err());
                assert!(core.update(|cx| cx.edit(buf).is_err()).expect("free"));
                gate.notify_one();
                run_ready().await;
                let shown = core
                    .read(|r| {
                        let b = r.editor().buffers.get(buf).expect("the list");
                        assert!(!editable::is_editing(r.editor(), buf));
                        b.text().slice(0..b.text().len()).to_string()
                    })
                    .expect("free");
                assert_eq!(shown, text);
                assert_eq!(heard(&target).len(), 2);
            });
        }

        struct Failing {
            take: Cell<usize>,
            panics: bool,
            heard: RefCell<Vec<(usize, String, String)>>,
        }

        impl EditTarget for Failing {
            fn fields(&self, cx: &ned_core::cx::ReadCx<'_>, buf: BufferId) -> Vec<FieldSpec> {
                colon_fields(cx, buf)
            }

            fn policy(&self) -> EditPolicy {
                EditPolicy::Live
            }

            fn commit(&self, _: AsyncCx, _: Vec<FieldEdit>) -> LocalBoxFuture<'static, CommitReport> {
                Box::pin(async { panic!("a commit that breaks") })
            }

            fn live(&self, _: AsyncCx, e: FieldEdit) -> LocalBoxFuture<'static, Result<(), CmdError>> {
                let left = self.take.get();
                let panics = self.panics;
                if left > 0 {
                    self.take.set(left - 1);
                    self.heard.borrow_mut().push(edit(e.field, &e.old, &e.new));
                }
                Box::pin(async move {
                    match left {
                        0 if panics => panic!("a delivery that breaks"),
                        0 => Err(CmdError::user("a source changed elsewhere")),
                        _ => Ok(()),
                    }
                })
            }
        }

        fn failing(take: usize, panics: bool) -> Rc<Failing> {
            Rc::new(Failing {
                take: Cell::new(take),
                panics,
                heard: RefCell::default(),
            })
        }

        #[test]
        fn a_refused_abort_reopens_with_the_text_the_target_kept() {
            let t = TestCore::new();
            let buf = grep_list(&t);
            let target = failing(3, false);
            set_target(&t, buf, target.clone());
            with_loop(t, async |core| {
                editable::start(core, buf).await.expect("editing");
                type_at(core, buf, "a.rs:1: ".len(), "x");
                run_ready().await;
                type_at(core, buf, "a.rs:1: xalpha\na.rs:2: ".len(), "y");
                run_ready().await;
                let mut abort = Box::pin(editable::abort(core, buf));
                assert!(futures_util::poll!(abort.as_mut()).is_pending());
                drop(abort);
                assert!(core.update(|cx| cx.edit(buf).is_err()).expect("free"));
                run_ready().await;
                let shown = core
                    .read(|r| {
                        let b = r.editor().buffers.get(buf).expect("the list");
                        b.text().slice(0..b.text().len()).to_string()
                    })
                    .expect("free");
                assert_eq!(shown, "a.rs:1: alpha\na.rs:2: ybeta\n");
                target.take.set(1);
                type_at(core, buf, "a.rs:1: alpha".len(), "z");
                run_ready().await;
                assert_eq!(
                    *target.heard.borrow(),
                    [
                        edit(0, "alpha", "xalpha"),
                        edit(1, "beta", "ybeta"),
                        edit(0, "xalpha", "alpha"),
                        edit(0, "alpha", "alphaz"),
                    ]
                );
            });
        }

        /// After a panic the target's state is unknown, so it cannot be retried.
        #[test]
        fn a_target_that_panics_does_not_keep_the_list_closed() {
            for take in [1, 0] {
                let t = TestCore::new();
                let buf = grep_list(&t);
                set_target(&t, buf, failing(take, true));
                with_loop(t, async |core| {
                    editable::start(core, buf).await.expect("editing");
                    type_at(core, buf, "a.rs:1: ".len(), "x");
                    assert!(editable::commit(core, buf).await.is_err());
                    assert!(editable::commit(core, buf).await.is_err());
                    let still = core
                        .read(|r| editable::is_editing(r.editor(), buf))
                        .expect("free");
                    assert!(!still);
                });
            }
        }
    }

    mod locus {
        use super::*;

        fn message(severity: Severity, file: BufferId, line: u32) -> Item {
            Item::new(ItemKind::Message { severity }).with_target(Target::Location {
                file: FileRef::Buffer(file),
                at: LocPos::LineCol {
                    line,
                    col: 2,
                    unit: ColumnUnit::Byte,
                },
                end: None,
            })
        }

        fn compile(t: &TestCore) -> (BufferId, BufferId, ViewId, ViewId) {
            let source = t
                .core
                .update(|cx| {
                    let text = (1..=9).map(|i| format!("line {i}\n")).collect::<String>();
                    cx.editor()
                        .create_buffer(BufferSpec::scratch("main.c").with_text(Text::from(text.as_str())))
                })
                .expect("free");
            let lines = [
                ("main.c:2: error", message(Severity::Error, source, 2)),
                ("main.c:3: note", message(Severity::Info, source, 3)),
                ("main.c:5: warning", message(Severity::Warning, source, 5)),
                ("main.c:5: error", message(Severity::Error, source, 5)),
                ("main.c:8: error", message(Severity::Error, source, 8)),
            ];
            let (list_buf, _) = list(t, "compile", &lines);
            let window = t.window();
            let below = t
                .core
                .update(|cx| {
                    let ed = cx.editor();
                    ed.flush(list_buf);
                    ed.buffers
                        .get_mut(list_buf)
                        .expect("the list")
                        .items
                        .set_locus(true);
                    ed.show_buffer(window, source);
                    let below = ed.create_view(list_buf, ned_core::view::ViewRole::Window, 0);
                    let frame = ed.focused_frame().expect("a frame");
                    let tab = &mut ed.frames.get_mut(frame).expect("the frame").tabs[0];
                    tab.root = WindowTree::Split {
                        axis: Axis::Vertical,
                        children: vec![(WindowTree::Leaf(window), 0.5), (WindowTree::Leaf(below), 0.5)],
                    };
                    below
                })
                .expect("free");
            (source, list_buf, window, below)
        }

        fn walk(t: &TestCore, view: ViewId, n: i64, reset: bool) -> Result<(), CmdError> {
            LocalSet::new().block_on(&t.rt, service::walk(&t.core, view, n, reset, true))
        }

        fn line_of_point(t: &TestCore, view: ViewId) -> u32 {
            t.core
                .read(|r| {
                    let ed = r.editor();
                    let v = ed.views.get(view).expect("the window");
                    ed.buffers
                        .get(v.buffer)
                        .expect("its buffer")
                        .text()
                        .line_of(v.sels.primary().head)
                        + 1
                })
                .expect("free")
        }

        fn anchors(t: &TestCore, buf: BufferId) -> usize {
            t.core
                .update(|cx| {
                    cx.editor()
                        .buffers
                        .get_mut(buf)
                        .expect("a buffer")
                        .derived()
                        .anchors
                        .len()
                })
                .expect("free")
        }

        fn rerender(t: &TestCore, list_buf: BufferId, keep: usize) {
            t.core
                .update(|cx| {
                    let ed = cx.editor();
                    ed.flush(list_buf);
                    let b = ed.buffers.get_mut(list_buf).expect("the list");
                    let items: Vec<_> = b
                        .items
                        .iter()
                        .take(keep)
                        .map(|(_, r, i)| (r, i.clone()))
                        .collect();
                    b.items.replace_all(items);
                })
                .expect("free");
        }

        #[test]
        fn a_direct_preview_can_revisit_an_earlier_row_without_moving_the_arrow() {
            let t = TestCore::new();
            let (_, list, source, below) = compile(&t);
            LocalSet::new().block_on(&t.rt, async {
                let (first, last) = crate::common::update(&t, |cx| {
                    let ed = cx.editor();
                    ned_core::view::ops::select(ed, below).expect("select the list");
                    ed.flush(list);
                    let items = &ed.buffers.get(list).expect("list").items;
                    let first = items.first(|_, _| true).expect("first");
                    let last = items.last(|_, _| true).expect("last");
                    service::select(cx, below, list, first);
                    (first, last)
                });
                service::show_item(&t.core, below, list, last, Visit::Preview)
                    .await
                    .expect("new preview");
                assert_eq!(line_of_point(&t, source), 8);
                target::visit_target(&t.core, list, first, Visit::Preview)
                    .await
                    .expect("direct preview");
                assert_eq!(line_of_point(&t, source), 2);
                assert_eq!(
                    crate::common::update(&t, |cx| service::current(cx.editor(), list)),
                    Some(last)
                );
            });
        }

        #[test]
        fn refreshed_lists_reuse_the_anchors_of_their_locations() {
            let t = TestCore::new();
            let (source, list_buf, window, _) = compile(&t);
            let base = anchors(&t, source);
            walk(&t, window, 1, false).expect("the first error");
            assert_eq!(
                anchors(&t, source),
                base + 4,
                "lines 2, 3, 5 and 8: the two items at line 5 share theirs"
            );
            for _ in 0..10 {
                rerender(&t, list_buf, usize::MAX);
                walk(&t, window, 1, true).expect("the first error again");
            }
            assert_eq!(
                anchors(&t, source),
                base + 4,
                "the same locations keep their anchors"
            );
            rerender(&t, list_buf, 1);
            walk(&t, window, 1, true).expect("the one error left");
            assert_eq!(
                anchors(&t, source),
                base + 1,
                "the anchors of locations gone are released"
            );
            // `buffer.killed` reaches its subscribers from the loop's event drain.
            let TestCore { core, rt, lane } = t;
            let (_ui, input) = input_lane();
            let local = LocalSet::new();
            local.spawn_local(CoreLoop::new(core.clone(), input, lane, PublishedViews::default()).run());
            local.block_on(&rt, async {
                core.update(|cx| cx.editor().kill_buffer(list_buf)).expect("free");
                run_ready().await;
            });
            let left = core
                .update(|cx| {
                    let ed = cx.editor();
                    ed.flush(source);
                    ed.buffers
                        .get_mut(source)
                        .expect("the source")
                        .derived()
                        .anchors
                        .len()
                })
                .expect("free");
            // The extra anchor tracks the source window's point.
            assert_eq!(left, base + 1, "a killed list releases its anchors");
        }

        /// The manual clock never advances, so polling for the load would stall.
        #[test]
        #[expect(
            clippy::disallowed_methods,
            reason = "the test thread writes the file the visits load before the core runs"
        )]
        fn a_visit_into_a_file_find_file_is_loading_wakes_when_the_load_ends() {
            let dir =
                Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("list-find-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("a directory");
            let text: String = (1..=20).map(|i| format!("source line {i}\n")).collect();
            std::fs::write(dir.join("g.txt"), text).expect("a file");
            let t = TestCore::new();
            let item = Item::new(ItemKind::Message {
                severity: Severity::Error,
            })
            .with_target(Target::Location {
                file: FileRef::Path(PathBuf::from("g.txt")),
                at: LocPos::LineCol {
                    line: 7,
                    col: 0,
                    unit: ColumnUnit::Byte,
                },
                end: None,
            });
            let (buf, keys) = list(&t, "compile", &[("g.txt:7: e", item)]);
            t.core
                .update(|cx| cx.editor().buffers.get_mut(buf).expect("the list").dir = dir.clone())
                .expect("free");
            let window = t.window();
            let (file, created) = t
                .core
                .update(|cx| ned_core::files::visit::visit(cx, &dir.join("g.txt")))
                .expect("free");
            assert!(created, "C-x C-f made the buffer, which is loading");
            let cancel = ned_base::CancelToken::detached();
            LocalSet::new().block_on(&t.rt, async {
                let both = futures_util::future::join(
                    target::visit_target(&t.core, buf, keys[0], Visit::Here),
                    ned_core::files::visit::load(&t.core, file, &cancel),
                );
                let (visited, loaded) = tokio::time::timeout(std::time::Duration::from_secs(20), both)
                    .await
                    .expect("the waiting visit woke when the load ended");
                loaded.expect("the load");
                visited.expect("the visit");
            });
            assert_eq!(line_of_point(&t, window), 7, "anchored in the loaded text");
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    mod refresh {
        use super::*;

        #[test]
        fn a_newer_refresh_supersedes_the_running_one() {
            let t = TestCore::new();
            let (buf, _) = list(&t, "things", &[("entry 0", Item::new(ItemKind::Entry))]);
            let core = t.core.clone();
            let local = LocalSet::new();
            let (first, second) = local.block_on(&t.rt, async {
                let (tx, rx) = tokio::sync::oneshot::channel::<()>();
                let slow = provider::run(&core, buf, |_| async move {
                    rx.await.ok();
                    Err(CmdError::user("the old refresh finished"))
                });
                let newer = async {
                    run_ready().await;
                    let result = provider::run(&core, buf, |g| {
                        let current = core
                            .read(|r| provider::is_current(r.editor(), buf, g))
                            .expect("free");
                        async move {
                            if current {
                                Ok(())
                            } else {
                                Err(CmdError::user("stale"))
                            }
                        }
                    })
                    .await;
                    tx.send(()).ok();
                    result
                };
                tokio::join!(slow, newer)
            });
            assert!(first.is_ok(), "the superseded refresh ends quietly: {first:?}");
            assert!(
                second.is_ok(),
                "the newer one runs as the current generation: {second:?}"
            );
        }
    }
}
