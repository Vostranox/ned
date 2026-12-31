// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::time::Duration;

use ned_base::{BufferId, ViewId};
use ned_layout::{RowSpot, Spot};
use ned_text::Text;

use super::commands::{self, Copy};
use super::model;
use super::session::{self, Layout, Request};
use super::undo::{self, Route, Way};
use super::*;
use crate::buffer::{BufferFlags, BufferKind, BufferSpec};
use crate::server::tests::TestCore;
use crate::view::{ops, rows};

fn buffer(t: &TestCore, name: &str, text: &str) -> BufferId {
    t.update(|cx| {
        cx.editor()
            .create_buffer(BufferSpec::new(name, BufferKind::Scratch).with_text(Text::from(text)))
    })
}

fn showing(t: &TestCore, b: BufferId) -> ViewId {
    t.update(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("a frame");
        let view = ed.focused_view(frame).expect("a window");
        ed.show_buffer(view, b);
        view
    })
}

fn text_of(t: &TestCore, b: BufferId) -> String {
    t.read(|ed| {
        let text = ed.buffers.get(b).expect("the buffer").text();
        text.slice(0..text.len()).to_string()
    })
}

fn compare(t: &TestCore, view: ViewId, a: BufferId, b: BufferId, layout: Layout) -> u64 {
    t.update(|cx| {
        start(
            cx,
            Request {
                b,
                a,
                base: base::Base::Buffer(a),
                owns_a: false,
                owns_b: false,
                owns_view: false,
                view,
                layout,
                auto: false,
            },
        )
        .expect("the comparison starts")
    })
}

async fn settled(t: &TestCore, id: u64) {
    for _ in 0..800 {
        let fresh = t.read(|ed| session::get(ed, id).is_some_and(|c| c.fresh_model(ed).is_some()));
        if fresh {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the comparison never found its diff");
}

fn to_line(t: &TestCore, view: ViewId, line: u32) {
    t.update(|cx| {
        let ed = cx.editor();
        let b = ed.views.get(view).expect("the window").buffer;
        let at = ed
            .buffers
            .get(b)
            .expect("the buffer")
            .text()
            .line_range(line)
            .start;
        let v = ed.views.get_mut(view).expect("the window");
        let primary = v.sels.primary_index();
        v.sels.set(
            primary,
            ned_text::Selection {
                head: at,
                mark: None,
                goal: None,
            },
        );
    });
}

const A: &str = "one\ntwo\nthree\nfour\nfive\n";
const B: &str = "one\n2\n2b\nthree\nfive\nsix\n";

#[test]
#[expect(clippy::disallowed_methods, reason = "the test reads its private saved file")]
fn a_replaced_raw_snapshot_can_be_saved_as_an_independent_draft() {
    use crate::files::{save, visit};
    use crate::prompt::Asker;

    visit::tests::with_file("snapshot-draft", async |t, b, path, cancel| {
        let view = showing(t, b);
        let copy = path.with_file_name("draft.txt");
        for whole in [false, true] {
            let (a, id) = t.update(|cx| {
                let read = base::decoded(b"caf\xe9\n", Default::default());
                let base = base::Base::head();
                let a = base::git_buffer(cx, path, &base, read).unwrap();
                let id = start(
                    cx,
                    Request {
                        a,
                        b,
                        view,
                        base,
                        owns_a: true,
                        owns_b: false,
                        owns_view: false,
                        layout: Layout::Inline,
                        auto: false,
                    },
                )
                .unwrap();
                let ed = cx.editor();
                ed.flush(a);
                let side = ed.buffers.get_mut(a).unwrap();
                side.set_read_only(false);
                let len = if whole { side.text().len() } else { 3 };
                cx.edit(a).unwrap().replace(0..len, "draft\n").unwrap();
                (a, id)
            });
            t.update(|cx| end(cx, id, None));
            assert!(t.read(|ed| ed.buffers.get(a).unwrap().flags.contains(BufferFlags::UNTITLED)));
            let asker = t.read(|ed| Asker::focused(ed, cancel.clone())).unwrap();
            let dest = save::write_path(&t.core, a, asker, copy.clone()).unwrap();
            let saved = save::save_as(&t.core, a, dest, cancel).await;
            if whole {
                saved.unwrap();
                assert_eq!(std::fs::read(&copy).unwrap(), b"draft\n");
            } else {
                assert!(saved.is_err());
                assert!(!copy.exists());
            }
        }
    });
}

#[test]
fn a_delayed_index_reread_keeps_a_failed_staging_edit() {
    let t = TestCore::new();
    let a = buffer(&t, "index", "A");
    let disk = Text::from("A");
    // A reached Git. A second edit is still dirty when the read of A returns.
    t.update(|cx| cx.edit(a).expect("editable").insert(1, "B").expect("edit"));
    t.update(|cx| {
        let ed = cx.editor();
        ed.flush(a);
        let side = ed.buffers.get(a).expect("index");
        assert!(side.modified());
        let change = base::moved(
            side.text(),
            &disk,
            side.version(),
            &ned_base::CancelToken::never(),
        )
        .expect("not cancelled")
        .expect("index differs");
        base::refill(cx, a, change).expect("stale read ignored");
    });
    assert_eq!(text_of(&t, a), "AB");
    assert!(t.read(|ed| ed.buffers.get(a).expect("index").modified()));
}

fn read_only(t: &TestCore, b: BufferId) {
    t.update(|cx| {
        cx.editor()
            .buffers
            .get_mut(b)
            .expect("the buffer")
            .flags
            .insert(BufferFlags::READ_ONLY);
    });
}

fn a_window(t: &TestCore, id: u64) -> ViewId {
    t.read(|ed| session::get(ed, id).and_then(|c| c.a_view))
        .expect("A's window")
}

fn step(t: &TestCore, view: ViewId, way: Way) -> Result<Route, String> {
    t.update(|cx| {
        let route = undo::route(cx, view, way)?;
        if let Route::Own(Some(from)) = route {
            match way {
                Way::Undo => crate::edit::commit::undo(cx, view, 1, true)?,
                Way::Redo => crate::edit::commit::redo(cx, view, 1)?,
            }
            undo::own_stepped(cx, view, way, from);
        }
        Ok(route)
    })
    .map_err(|err: CmdError| err.to_string())
}

fn point_line(t: &TestCore, view: ViewId) -> u32 {
    t.read(|ed| {
        let v = ed.views.get(view).expect("the window");
        ed.buffers
            .get(v.buffer)
            .expect("its buffer")
            .text()
            .line_of(v.sels.primary().head)
    })
}

fn type_at_start(t: &TestCore, view: ViewId, text: &str) {
    t.update(|cx| {
        let b = cx.editor().views.get(view).expect("the window").buffer;
        cx.edit(b)
            .and_then(|mut tx| tx.replace(0..0, text))
            .expect("typed");
        crate::edit::commit::commit_buffer(cx, b);
    });
}

const HEAD: &str = "one\ntwo\nthree\nfour\nfive\nsix\n";
const FILE: &str = "one\n2\nthree\n";

#[test]
fn undoing_a_copy_into_a_hidden_side_keeps_its_points_on_their_text() {
    let t = TestCore::new();
    let local = tokio::task::LocalSet::new();
    local.block_on(&t.rt, async {
        let (a, b) = (buffer(&t, "a", A), buffer(&t, "b", B));
        let view = showing(&t, a);
        to_line(&t, view, 4);
        t.update(|cx| ops::show(cx.editor(), view, b)).expect("b");
        let id = compare(&t, view, a, b, Layout::Inline);
        settled(&t, id).await;
        to_line(&t, view, 1);
        t.update(|cx| commands::copy_hunk(cx, view, Copy::Over))
            .expect("copied");
        assert_eq!(text_of(&t, a), "one\n2\n2b\nthree\nfour\nfive\n");
        read_only(&t, a);
        assert!(step(&t, view, Way::Undo).is_err());
        assert_eq!(text_of(&t, a), "one\n2\n2b\nthree\nfour\nfive\n");
        t.update(|cx| cx.editor().buffers.get_mut(a).unwrap().set_read_only(false));
        assert_eq!(step(&t, view, Way::Undo), Ok(Route::Copy));
        assert_eq!(text_of(&t, a), A);
        let next = t.read(|ed| {
            let sels = ed.buffers.get(a).expect("a").last_sels.as_ref();
            sels.map(|sels| sels.primary().head)
        });
        assert_eq!(next, A.find("five"), "where the next window starts");
        t.update(|cx| crate::view::history::back(cx.editor(), view))
            .expect("back to a");
        assert_eq!(point_line(&t, view), 4, "the window's own point");
    });
}

#[test]
fn own_edits_and_copies_are_undone_newest_first_and_redone_in_turn() {
    let t = TestCore::new();
    let local = tokio::task::LocalSet::new();
    local.block_on(&t.rt, async {
        let (a, b) = (buffer(&t, "a", A), buffer(&t, "b", B));
        let view = showing(&t, b);
        let id = compare(&t, view, a, b, Layout::Inline);
        settled(&t, id).await;
        to_line(&t, view, 1);
        t.update(|cx| commands::copy_hunk(cx, view, Copy::Over))
            .expect("copied");
        type_at_start(&t, view, "x");
        settled(&t, id).await;
        to_line(&t, view, 5);
        t.update(|cx| commands::copy_hunk(cx, view, Copy::Over))
            .expect("copied");
        let both = |t: &TestCore| (text_of(t, a), text_of(t, b));
        let copied = "one\n2\n2b\nthree\nfour\nfive\nsix\n";
        let after = (copied.to_owned(), format!("x{B}"));
        assert_eq!(both(&t), after);
        let views = t.read(|ed| ed.views.len());
        assert_eq!(step(&t, view, Way::Undo), Ok(Route::Copy));
        assert_eq!(
            both(&t),
            ("one\n2\n2b\nthree\nfour\nfive\n".to_owned(), format!("x{B}"))
        );
        assert_eq!(
            t.read(|ed| ed.views.len()),
            views,
            "the window of the step left no trace"
        );
        assert!(matches!(step(&t, view, Way::Undo), Ok(Route::Own(_))));
        assert_eq!(
            both(&t),
            ("one\n2\n2b\nthree\nfour\nfive\n".to_owned(), B.to_owned())
        );
        assert_eq!(step(&t, view, Way::Undo), Ok(Route::Copy));
        assert_eq!(both(&t), (A.to_owned(), B.to_owned()));
        assert_eq!(step(&t, view, Way::Redo), Ok(Route::Copy));
        assert!(matches!(step(&t, view, Way::Redo), Ok(Route::Own(_))));
        assert_eq!(step(&t, view, Way::Redo), Ok(Route::Copy));
        assert_eq!(both(&t), after);
    });
}

#[test]
fn a_refilled_index_cannot_undo_or_redo_a_new_edit_as_an_old_copy() {
    for way in [Way::Undo, Way::Redo] {
        let t = TestCore::new();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let index = buffer(&t, "index", "old\n");
            let file = buffer(&t, "file", "new\n");
            let view = showing(&t, file);
            let id = compare(&t, view, index, file, Layout::SideBySide);
            settled(&t, id).await;
            let other = a_window(&t, id);
            t.update(|cx| commands::copy_hunk(cx, view, Copy::Over)).unwrap();
            if way == Way::Redo {
                assert_eq!(step(&t, view, Way::Undo), Ok(Route::Copy));
            }

            // Git accepted the last change, then another program staged different text.
            t.update(|cx| {
                let ed = cx.editor();
                ed.flush(index);
                let side = ed.buffers.get_mut(index).unwrap();
                side.set_unmodified();
                let change = base::moved(
                    side.text(),
                    &Text::from("external\n"),
                    side.version(),
                    &ned_base::CancelToken::never(),
                )
                .unwrap()
                .unwrap();
                base::refill(cx, index, change).unwrap();
            });
            type_at_start(&t, other, "manual\n");
            assert_eq!(text_of(&t, index), "manual\nexternal\n");
            if way == Way::Redo {
                t.update(|cx| crate::edit::commit::undo(cx, other, 1, false))
                    .unwrap();
            }
            let before = text_of(&t, index);
            let route = t.update(|cx| undo::route(cx, view, way)).unwrap();
            assert_eq!(text_of(&t, index), before);
            assert!(matches!(route, Route::Own(_)));
        });
    }
}

#[test]
fn restarting_the_source_history_gives_a_new_edit_its_own_undo() {
    let t = TestCore::new();
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        let (a, b) = (buffer(&t, "a", "old\n"), buffer(&t, "b", "new\n"));
        let view = showing(&t, b);
        type_at_start(&t, view, "first ");
        let id = compare(&t, view, a, b, Layout::Inline);
        settled(&t, id).await;
        t.update(|cx| commands::copy_hunk(cx, view, Copy::Over)).unwrap();
        t.update(|cx| cx.editor().buffers.get_mut(b).unwrap().restart_history());
        type_at_start(&t, view, "second ");
        assert!(matches!(step(&t, view, Way::Undo), Ok(Route::Own(_))));
        assert_eq!(text_of(&t, a), "first new\n");
        assert_eq!(text_of(&t, b), "first new\n");
    });
}

#[test]
fn undo_and_redo_skip_a_copy_the_other_side_already_reversed() {
    for way in [Way::Undo, Way::Redo] {
        let t = TestCore::new();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let (a, b) = (buffer(&t, "a", A), buffer(&t, "b", B));
            let view = showing(&t, b);
            let id = compare(&t, view, a, b, Layout::SideBySide);
            settled(&t, id).await;
            let a_view = a_window(&t, id);
            to_line(&t, view, 1);
            t.update(|cx| commands::copy_hunk(cx, view, Copy::Over))
                .expect("copied");
            let expected = match way {
                Way::Undo => A.to_owned(),
                Way::Redo => {
                    let copied = text_of(&t, a);
                    assert_eq!(step(&t, view, Way::Undo), Ok(Route::Copy));
                    copied
                }
            };
            // In the redo case, A undoes the jump that took the copy back.
            t.update(|cx| crate::edit::commit::undo(cx, a_view, 1, false))
                .expect("A's undo");
            assert_eq!(text_of(&t, a), expected);
            let route = t.update(|cx| undo::route(cx, view, way));
            assert!(matches!(route, Ok(Route::Own(_))), "{way:?}");
            assert_eq!(text_of(&t, a), expected);
        });
    }
}

#[test]
fn a_held_comparison_copies_nothing_until_its_side_is_made_again() {
    let t = TestCore::new();
    let local = tokio::task::LocalSet::new();
    local.block_on(&t.rt, async {
        let (a, b) = (buffer(&t, "a", "1\n2\n3\n4\n"), buffer(&t, "b", "1\nTWO\n3\n4\n"));
        let view = showing(&t, b);
        let id = compare(&t, view, a, b, Layout::SideBySide);
        settled(&t, id).await;
        let shown = held(&t, id);
        let fill = |buffer: BufferId, text: &str| {
            t.update(|cx| {
                let len = cx.editor().buffers.get(buffer).expect("the buffer").text().len();
                cx.edit(buffer)
                    .expect("editable")
                    .replace(0..len, text)
                    .expect("in range");
                crate::edit::commit::commit_buffer(cx, buffer);
            });
        };
        fill(b, "1\r\nTWO\r\n3\r\n4\r\n");
        t.update(|cx| session::hold(cx.editor(), a));
        to_line(&t, view, 1);
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_millis(200) {
            let refused = t.update(|cx| commands::copy_hunk(cx, view, Copy::Back)).is_err();
            assert!(refused, "nothing is copied from the side of before");
            assert_eq!(held(&t, id), shown, "nor is its diff drawn");
            tokio::task::yield_now().await;
        }
        fill(a, "1\r\n2\r\n3\r\n4\r\n");
        t.update(|cx| session::release(cx, a));
        settled(&t, id).await;
        t.update(|cx| commands::copy_hunk(cx, view, Copy::Back))
            .expect("reverted");
        assert_eq!(text_of(&t, b), "1\r\n2\r\n3\r\n4\r\n", "line 2 alone");
    });
}

fn held(t: &TestCore, id: u64) -> Option<Vec<model::Hunk>> {
    t.read(|ed| {
        session::get(ed, id)
            .and_then(|c| c.model.as_ref())
            .map(|(model, _)| model.hunks().to_vec())
    })
}

async fn holds_on(t: &TestCore, id: u64, hunks: &[model::Hunk]) {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_millis(200) {
        assert_eq!(held(t, id).as_deref(), Some(hunks), "no older model landed");
        tokio::task::yield_now().await;
    }
    settled(t, id).await;
    assert_eq!(held(t, id).as_deref(), Some(hunks));
}

#[test]
fn a_diff_begun_before_a_swap_lands_no_more() {
    let t = TestCore::new();
    let local = tokio::task::LocalSet::new();
    local.block_on(&t.rt, async {
        let (a, b) = (buffer(&t, "a", A), buffer(&t, "b", B));
        let view = showing(&t, b);
        let id = compare(&t, view, a, b, Layout::SideBySide);
        settled(&t, id).await;
        // A swap invalidates a pending diff even if both buffers have the same version.
        t.update(|cx| session::schedule(cx, id));
        tokio::task::yield_now().await;
        t.update(|cx| session::swap(cx, id)).expect("swapped");
        holds_on(
            &t,
            id,
            &[
                model::Hunk { a: 1..3, b: 1..2 },
                model::Hunk { a: 4..4, b: 3..4 },
                model::Hunk { a: 5..6, b: 5..5 },
            ],
        )
        .await;
    });
}

fn spot(t: &TestCore, view: ViewId) -> Spot {
    t.update(|cx| {
        let ed = cx.editor();
        match rows::head(ed, view) {
            Some(row) => Spot::Row(row),
            None => Spot::Pos(ed.views.get(view).expect("the window").sels.primary().head),
        }
    })
}

fn row(line: u32, row: u32, col: u32) -> Spot {
    Spot::Row(RowSpot { line, row, col })
}

fn down(t: &TestCore, view: ViewId, n: i32) -> Option<i32> {
    t.update(|cx| rows::vertical(cx.editor(), view, n))
}

fn bar(t: &TestCore, view: ViewId) -> Option<(String, (u32, u32))> {
    t.update(|cx| rows::position(cx.editor(), view).map(|(label, at)| (label.to_string(), at)))
}

fn line_start(t: &TestCore, b: BufferId, line: u32) -> usize {
    t.read(|ed| {
        ed.buffers
            .get(b)
            .expect("the buffer")
            .text()
            .line_range(line)
            .start
    })
}

fn dragged(t: &TestCore, view: ViewId, anchor: Spot, target: ned_display::HitTarget) -> Option<String> {
    t.update(|cx| {
        let ed = cx.editor();
        assert!(
            rows::drag(ed, view, anchor, target),
            "a drag reaching an old line"
        );
        rows::selected_text(ed, view)
    })
}

#[test]
fn old_lines_at_the_start_the_end_and_a_huge_hunk_take_the_cursor() {
    let t = TestCore::new();
    let local = tokio::task::LocalSet::new();
    local.block_on(&t.rt, async {
        let a = buffer(&t, "a", "gone\nkeep\nend\ntail\n");
        let b = buffer(&t, "b", "keep\nend\n");
        let view = showing(&t, b);
        let id = compare(&t, view, a, b, Layout::Inline);
        settled(&t, id).await;
        to_line(&t, view, 0);
        assert_eq!(down(&t, view, -1), Some(-1));
        assert_eq!(spot(&t, view), row(0, 0, 0), "`gone`, above the first line");
        assert_eq!(down(&t, view, -1), Some(0), "the text's start");
        assert_eq!(spot(&t, view), row(0, 0, 0));
        assert_eq!(down(&t, view, 3), Some(3));
        assert_eq!(spot(&t, view), row(1, 1, 0), "`tail`, below the last line");
        assert_eq!(
            t.read(|ed| ed.views[view].sels.primary().head),
            9,
            "its anchor the text's end"
        );
        assert_eq!(down(&t, view, 1), Some(1), "onto the empty line after the last");
        t.update(|cx| end(cx, id, None));
        let deleted: String = (0..3_000).map(|n| format!("line {n}\n")).collect();
        let a = buffer(&t, "huge", &format!("keep\n{deleted}end\n"));
        let id = compare(&t, view, a, b, Layout::Inline);
        settled(&t, id).await;
        to_line(&t, view, 0);
        assert_eq!(down(&t, view, 401), Some(401));
        assert_eq!(
            spot(&t, view),
            row(1, 400, 0),
            "the row saying how many more follow"
        );
        assert_eq!(
            bar(&t, view),
            Some(("old".to_owned(), (401, 0))),
            "the first line it stands for"
        );
        assert_eq!(down(&t, view, 1), Some(1));
        assert_eq!(spot(&t, view), Spot::Pos(line_start(&t, b, 1)));
        // The count row copies every line it stands for.
        let copied = dragged(
            &t,
            view,
            row(1, 399, 0),
            ned_display::HitTarget::Pos(line_start(&t, b, 1)),
        );
        let copied = copied.expect("a copy");
        assert!(
            copied.starts_with("line 399\nline 400\nline 401\n"),
            "{}",
            &copied[..40]
        );
        assert!(copied.ends_with("line 2999\n"));
        assert_eq!(copied.lines().count(), 2_601);
    });
}

#[test]
fn a_window_that_keeps_a_journal_outside_a_comparison_undoes_its_copies_where_they_went() {
    let t = TestCore::new();
    let local = tokio::task::LocalSet::new();
    local.block_on(&t.rt, async {
        let (pane, file) = (buffer(&t, "pane", HEAD), buffer(&t, "file", FILE));
        read_only(&t, pane);
        let view = showing(&t, file);
        let pane_view = t
            .update(|cx| ops::split_showing(cx, view, crate::view::window::Axis::Vertical, false, None, pane))
            .expect("the pane's window");
        t.update(|cx| undo::keep_journal(cx.editor(), pane_view, view));
        let copy = |t: &TestCore| {
            t.update(|cx| {
                let before = undo::node(cx, file).expect("the file's node");
                cx.edit(file)
                    .and_then(|mut tx| tx.replace(4..6, "two\n"))
                    .expect("copied");
                undo::window_copied(cx, pane_view, file, before);
            });
        };
        copy(&t);
        assert_eq!(text_of(&t, file), "one\ntwo\nthree\n");
        assert_eq!(step(&t, pane_view, Way::Undo), Ok(Route::Copy));
        assert_eq!(text_of(&t, file), FILE, "taken back in the file, from the pane");
        assert_eq!(step(&t, pane_view, Way::Redo), Ok(Route::Copy));
        assert_eq!(text_of(&t, file), "one\ntwo\nthree\n");
        type_at_start(&t, view, "x");
        assert_eq!(
            step(&t, pane_view, Way::Undo),
            Err("file changed since; undo it there".to_owned())
        );
        t.update(|cx| crate::edit::commit::undo(cx, view, 1, false))
            .expect("the typing undone");
        t.update(|cx| undo::drop_journal(cx.editor(), pane_view));
        assert!(matches!(step(&t, pane_view, Way::Undo), Ok(Route::Own(_))));
        assert_eq!(
            text_of(&t, file),
            "one\ntwo\nthree\n",
            "nothing of the file's undone"
        );
    });
}

#[test]
fn a_tail_deletion_is_reached_once_and_can_be_reverted() {
    let t = TestCore::new();
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        let (a, b) = (buffer(&t, "a", "keep\ngone\n"), buffer(&t, "b", "keep\n"));
        let view = showing(&t, b);
        let id = compare(&t, view, a, b, Layout::SideBySide);
        settled(&t, id).await;
        t.update(|cx| commands::hunk_motion(cx, view, true)).unwrap();
        assert_eq!(point_line(&t, view), 1);
        assert!(t.update(|cx| commands::hunk_motion(cx, view, true)).is_err());
        t.update(|cx| commands::copy_hunk(cx, view, Copy::Back)).unwrap();
        assert_eq!(text_of(&t, b), "keep\ngone\n");
    });
}

#[test]
fn a_nested_copy_or_undo_cannot_overwrite_a_pending_edit() {
    let t = TestCore::new();
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        let (a, b) = (buffer(&t, "a", HEAD), buffer(&t, "b", FILE));
        let view = showing(&t, b);
        let id = compare(&t, view, a, b, Layout::SideBySide);
        settled(&t, id).await;
        let src = a_window(&t, id);
        to_line(&t, src, 1);
        for side in [a, b] {
            t.update(|cx| {
                cx.edit(side).unwrap().insert(0, "first\n").unwrap();
                assert!(commands::copy_hunk(cx, src, Copy::Over).is_err());
                crate::edit::commit::rollback(cx.editor(), side);
            });
        }
        t.update(|cx| commands::copy_hunk(cx, src, Copy::Over)).unwrap();
        t.update(|cx| {
            cx.edit(b).unwrap().replace(4..7, "new").unwrap();
            assert!(undo::route(cx, src, Way::Undo).is_err());
        });
        assert_eq!(text_of(&t, b), "one\nnew\nthree\n");
    });
}
