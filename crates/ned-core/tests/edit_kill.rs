// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;
#[path = "common/edit.rs"]
mod edit;

use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use common::TestCore;
use edit::{command, dispatch, invocation, run_ready, setup};
use ned_base::{BufferId, CommandId, FaceId, Prio, ViewId};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::clipboard::{self, ClipPersist, ClipSelection, WriteOpts};
use ned_core::command::{Args, CmdError, CmdFlags, CmdResult, DelSel, Handler, Invocation, Prefix};
use ned_core::cx::Cx;
use ned_core::kill::{self, KillEntry};
use ned_core::option::store::{self, SetRequest};
use ned_core::option::{OptScope, Source};
use ned_core::runtime::{CoreLoop, PublishedViews, service_lane};
use ned_core::value::Value;
use ned_display::{ClipError, ClipRequest, ClipRequests, UiMsg, clipboard_channel, input_lane};
use ned_text::{RegionState, Selection, SelectionSet, SpanKeys, SpanPatch, SpanProps};
use tokio::task::LocalSet;

struct Commands {
    kill: CommandId,
    other: CommandId,
    yank: CommandId,
}

fn commands(t: &TestCore) -> Commands {
    Commands {
        kill: command(t, "test.kill", CmdFlags::KILL, None),
        other: command(t, "test.other", CmdFlags::empty(), None),
        yank: command(t, "test.yank", CmdFlags::YANK, Some(DelSel::Yank)),
    }
}

fn wrap_command(cx: &mut Cx<'_>, view: ViewId, name: &str, prefix: Prefix) {
    let command = cx.editor().reg.commands.id(name).expect("wrap command");
    let mut inv = invocation(cx, command, view, None);
    inv.prefix = prefix;
    let Handler::Sync(run) = cx.editor().reg.commands.get(command).expect("defined").handler else {
        panic!("expected a synchronous command");
    };
    run(cx, &inv, &Args::default()).expect("runs");
}

#[test]
fn overlapping_visual_kills_cut_the_shared_suffix_once() {
    let t = TestCore::new();
    let c = commands(&t);
    let (b, view) = setup(
        &t,
        "abcdef",
        &[Selection::at(1), Selection::at(4)],
        RegionState::Inactive,
    );
    common::update(&t, |cx| {
        wrap_command(cx, view, "edit.kill_visual_line", Prefix::None);
        ned_core::edit::commit::commit_buffer(cx, b);
    });
    assert_eq!(t.text(b), "a");
    assert_eq!(ring(&t), ["bcdef"]);
    yank(&t, view, c.yank, None).expect("one paste at the merged cursor");
    assert_eq!(t.text(b), "abcdef");
}

#[test]
fn a_read_only_visual_kill_keeps_only_the_successful_cursor() {
    let t = TestCore::new();
    let c = commands(&t);
    let (b, view) = setup(
        &t,
        "abcdef",
        &[Selection::at(1), Selection::at(4)],
        RegionState::Inactive,
    );
    common::update(&t, |cx| {
        let protected = SpanPatch {
            keys: SpanKeys::READ_ONLY,
            props: SpanProps {
                read_only: Some(true),
                ..SpanProps::default()
            },
        };
        cx.edit(b)
            .expect("writable")
            .set_span(2..3, protected)
            .expect("inside");
        ned_core::edit::commit::commit_buffer(cx, b);
        wrap_command(cx, view, "edit.kill_visual_line", Prefix::None);
        ned_core::edit::commit::commit_buffer(cx, b);
    });
    assert_eq!(t.text(b), "abcd");
    assert_eq!(ring(&t), ["ef"]);
    let last = t
        .core
        .read(|r| r.editor().reg.commands.id("edit.kill_visual_line"))
        .expect("free");
    yank(&t, view, c.yank, last).expect("yank at the successful cursor only");
    assert_eq!(t.text(b), "abcdef");
}

#[test]
fn a_visual_kill_keeps_the_accent_with_the_wrapping_space() {
    let t = TestCore::new();
    let row = format!("{} \u{301}", "x".repeat(19));
    let (b, view) = setup(&t, &format!("{row}z"), &[Selection::at(0)], RegionState::Inactive);
    common::update(&t, |cx| {
        cx.editor().views[view]
            .layout
            .set_params(ned_layout::LayoutParams {
                text_cols: 20,
                wrap: ned_layout::WrapMode::Word,
                ..Default::default()
            });
        wrap_command(cx, view, "edit.kill_visual_line", Prefix::None);
        ned_core::edit::commit::commit_buffer(cx, b);
    });
    assert_eq!(t.text(b), "z");
    assert_eq!(ring(&t), [row]);
}

#[test]
fn a_counted_visual_kill_stops_at_the_start_of_a_right_to_left_row() {
    use ned_core::view::view::{pos_at, xy_of};

    let t = TestCore::new();
    let (b, view) = setup(&t, "abc\nשלום abc\n", &[Selection::at(1)], RegionState::Inactive);
    common::update(&t, |cx| {
        let ed = cx.editor();
        let layout = &mut ed.views[view].layout;
        layout.set_params(ned_layout::LayoutParams {
            text_cols: 20,
            ..Default::default()
        });
        layout.set_rows(3);
        assert_eq!(xy_of(ed, view, 4), Some((18, 1)));
        assert_eq!(pos_at(ed, view, 18, 1), Some(4));
        wrap_command(cx, view, "edit.kill_visual_line", Prefix::Number(1));
        ned_core::edit::commit::commit_buffer(cx, b);
    });
    assert_eq!(t.text(b), "aשלום abc\n");
    assert_eq!(ring(&t), ["bc\n"]);
}

#[test]
fn sideways_scroll_keeps_a_visible_tab_and_passes_it_once_its_start_is_hidden() {
    use ned_core::view::view::with_layout;
    use ned_layout::{LayoutParams, ScrollPolicy, WrapMode};

    let t = TestCore::new();
    let line = format!("{}\t{}", "x".repeat(4095), "x".repeat(65_536));
    let (_, view) = setup(&t, &line, &[Selection::at(0)], RegionState::Inactive);
    common::update(&t, |cx| {
        let layout = &mut cx.editor().views[view].layout;
        layout.set_params(LayoutParams {
            text_cols: 80,
            tab_width: 160,
            wrap: WrapMode::None,
            ..LayoutParams::default()
        });
        layout.set_rows(2);
        // Both goals (4096 and 4138) lie inside the TAB at columns 4095..4160.
        for (step, left, expected) in [(4091, 4091, 4095), (42, 4133, 4096)] {
            wrap_command(cx, view, "view.scroll_left", Prefix::Number(step));
            let head = cx.editor().views[view].sels.primary().head;
            assert_eq!(head, expected);
            with_layout(cx.editor(), view, |layout, doc| {
                layout.ensure_visible(doc, head, ScrollPolicy::Recenter, 0);
                assert_eq!(layout.hscroll(), left);
            })
            .expect("open window");
        }
    });
}

#[test]
fn sideways_scroll_respects_pending_edits_and_extreme_counts() {
    let t = TestCore::new();
    let (b, view) = setup(&t, &"a".repeat(240), &[Selection::at(2)], RegionState::Inactive);
    common::update(&t, |cx| {
        cx.editor().views[view]
            .layout
            .set_params(ned_layout::LayoutParams {
                text_cols: 80,
                ..Default::default()
            });
        cx.edit(b)
            .expect("writable")
            .replace(0..0, &"x".repeat(30))
            .expect("insert");
        wrap_command(cx, view, "view.scroll_left", Prefix::Number(10));
        assert_eq!(cx.editor().views[view].sels.primary().head, 32);
        wrap_command(cx, view, "view.scroll_left", Prefix::Number(i64::MAX));
        assert!(cx.editor().views[view].layout.hscroll().checked_add(80).is_some());
    });
}

fn ring(t: &TestCore) -> Vec<String> {
    t.core
        .read(|r| r.editor().kill.iter().map(|e| e.joined().to_string()).collect())
        .expect("free")
}

fn clipboard_text(t: &TestCore) -> Option<String> {
    LocalSet::new()
        .block_on(&t.rt, t.core.services().clipboard.read(ClipSelection::Clipboard))
        .ok()
}

fn kill_forward(t: &TestCore, view: ViewId, n: usize, command: CommandId, last: Option<CommandId>) {
    t.core
        .update(|cx| {
            let inv = invocation(cx, command, view, last);
            kill::kill_each(cx, &inv, false, |s| {
                let head = s.selection().head;
                Ok(Some(head..head + n))
            })
            .expect("kills");
            ned_core::edit::commit::commit_buffer(cx, inv.buffer);
        })
        .expect("free");
}

fn yank(t: &TestCore, view: ViewId, yank: CommandId, last: Option<CommandId>) -> CmdResult {
    yank_with(t, view, yank, last, Prefix::None)
}

fn yank_with(
    t: &TestCore,
    view: ViewId,
    yank: CommandId,
    last: Option<CommandId>,
    prefix: Prefix,
) -> CmdResult {
    let inv = t
        .core
        .update(|cx| Invocation {
            prefix,
            press: None,
            ..invocation(cx, yank, view, last)
        })
        .expect("free");
    let result = LocalSet::new().block_on(&t.rt, kill::yank(&t.core, &inv));
    t.core
        .update(|cx| ned_core::edit::commit::commit_buffer(cx, inv.buffer))
        .expect("free");
    result
}

#[test]
fn empty_kills_leave_the_ring_and_clipboard_alone() {
    let t = TestCore::new();
    let c = commands(&t);
    let (_, view) = setup(&t, "abc", &[Selection::at(0)], RegionState::Inactive);
    kill_forward(&t, view, 1, c.kill, None);
    kill_forward(&t, view, 0, c.kill, Some(c.kill));
    kill_forward(&t, view, 2, c.kill, Some(c.kill));
    common::update(&t, clipboard::flush);
    kill_forward(&t, view, 0, c.kill, None);
    common::update(&t, |cx| kill::kill_new(cx, KillEntry::text("")));
    assert_eq!(ring(&t), ["abc"]);
    assert_eq!(clipboard_text(&t).as_deref(), Some("abc"));
}

#[test]
fn an_empty_kill_after_motion_cannot_start_a_run_with_an_old_copy() {
    let t = TestCore::new();
    let c = commands(&t);
    let copy = Selection {
        mark: Some(0),
        ..Selection::at(1)
    };
    let (b, view) = setup(&t, "A B", &[copy], RegionState::Active);
    common::update(&t, |cx| {
        let inv = invocation(cx, c.other, view, None);
        kill::copy_regions(cx, &inv).expect("copy A");
        cx.editor().views[view].sels = SelectionSet::new(3);
    });
    kill_forward(&t, view, 0, c.kill, Some(c.other));
    assert_eq!(clipboard_text(&t).as_deref(), Some("A"));
    common::update(&t, |cx| {
        let inv = invocation(cx, c.kill, view, Some(c.kill));
        kill::kill_each(cx, &inv, true, |_| Ok(Some(2..3))).expect("kill B");
        ned_core::edit::commit::commit_buffer(cx, b);
    });
    assert_eq!(ring(&t), ["B", "A"]);
    assert_eq!(clipboard_text(&t).as_deref(), Some("B"));
}

#[test]
fn copying_several_regions_preserves_plain_and_overridden_parts_for_yank() {
    for override_text in [false, true] {
        let t = TestCore::new();
        let c = commands(&t);
        let at = |head, mark| Selection {
            head,
            mark: Some(mark),
            goal: None,
        };
        let (b, view) = setup(&t, "ab cd", &[at(2, 0), at(3, 5)], RegionState::Active);
        common::update(&t, |cx| {
            if override_text {
                cx.editor()
                    .buffers
                    .get_mut(b)
                    .expect("scratch")
                    .ext
                    .insert(kill::CopyText(|_, _, range| {
                        (range == (3..5)).then(|| "c\td".to_owned())
                    }));
            }
            let inv = invocation(cx, c.other, view, None);
            kill::copy_regions(cx, &inv).expect("copy");
            let sels = &mut cx.editor().views[view].sels;
            *sels = SelectionSet::new(0);
            sels.add(Selection::at(5));
        });
        let second = if override_text { "c\td" } else { "cd" };
        assert_eq!(clipboard_text(&t), Some(format!("ab\n{second}")));
        yank(&t, view, c.yank, None).expect("yank one part at each cursor");
        assert_eq!(t.text(b), format!("abab cd{second}"));
    }
}

#[test]
fn an_immediate_yank_skips_missed_cursors_after_touching_kills_merge() {
    for missing_mark in [true, false] {
        let t = TestCore::new();
        let c = commands(&t);
        let region = |mark, head| Selection {
            mark: Some(mark),
            ..Selection::at(head)
        };
        // The first unmarked cursor merges with the two touching cuts. The
        // middle one survives and should not receive any of their text.
        let sels = [
            Selection::at(0),
            region(0, 2),
            region(2, 3),
            Selection::at(6),
            region(7, 10),
        ];
        let text = "éx α 界!";
        let (b, view) = setup(&t, text, &sels, RegionState::Active);
        common::update(&t, |cx| {
            let inv = invocation(cx, c.kill, view, None);
            if missing_mark {
                kill::kill_regions(cx, &inv).expect("the marked regions");
            } else {
                kill::kill_each(cx, &inv, false, |s| Ok(s.selection().range())).expect("skip bare cursors");
            }
            ned_core::edit::commit::commit_buffer(cx, b);
            let sels = &mut cx.editor().views[view].sels;
            sels.set_region(RegionState::Inactive);
            assert_eq!(sels.len(), 3);
        });
        assert_eq!(t.text(b), " α !");
        assert_eq!(ring(&t), ["éx\n界"]);
        assert_eq!(clipboard_text(&t).as_deref(), Some("éx\n界"));
        yank(&t, view, c.yank, Some(c.kill)).expect("restore both parts");
        assert_eq!(t.text(b), text);
        assert_eq!(ring(&t), ["éx\n界"]);
    }
}

#[test]
fn kills_at_several_cursors_keep_a_part_each_and_yanks_distribute_them() {
    let t = TestCore::new();
    let c = commands(&t);
    let at = |head: usize| Selection {
        head: head + 2,
        mark: Some(head),
        goal: None,
    };
    let (b, view) = setup(&t, "a1 b2 c3", &[at(0), at(3), at(6)], RegionState::Active);
    t.core
        .update(|cx| {
            let inv = invocation(cx, c.kill, view, None);
            kill::kill_regions(cx, &inv).expect("kills");
            ned_core::edit::commit::commit_buffer(cx, b);
        })
        .expect("free");
    assert_eq!(t.text(b), "  ");
    assert_eq!(ring(&t), ["a1\nb2\nc3"]);
    assert_eq!(clipboard_text(&t).as_deref(), Some("a1\nb2\nc3"));
    yank(&t, view, c.yank, None).expect("yanks");
    assert_eq!(
        t.text(b),
        "a1 b2 c3",
        "three parts at three cursors go one to each"
    );
    let sels = t
        .core
        .read(|r| r.editor().views[view].sels.as_slice().to_vec())
        .expect("free");
    assert_eq!(
        sels.iter().map(|s| (s.mark, s.head)).collect::<Vec<_>>(),
        [(Some(0), 2), (Some(3), 5), (Some(6), 8)]
    );
    t.core
        .update(|cx| cx.editor().views[view].sels = SelectionSet::new(8))
        .expect("free");
    yank(&t, view, c.yank, None).expect("yanks");
    assert_eq!(
        t.text(b),
        "a1 b2 c3a1\nb2\nc3",
        "one cursor yanks the parts joined"
    );
}

#[test]
fn the_foreign_clipboard_is_saved_before_a_kill_and_yanked_first() {
    let t = TestCore::new();
    let c = commands(&t);
    let (b, view) = setup(&t, "hello world", &[Selection::at(0)], RegionState::Inactive);
    let clip = t.core.services().clipboard.clone();
    clip.write(ClipSelection::Clipboard, "elsewhere".into(), WriteOpts::default());
    LocalSet::new().block_on(&t.rt, async {
        t.core
            .update(|cx| clipboard::focus_changed(cx, true))
            .expect("free");
        run_ready().await;
    });
    kill_forward(&t, view, 6, c.kill, None);
    assert_eq!(
        ring(&t),
        ["hello ", "elsewhere"],
        "the foreign text is saved first"
    );
    kill_forward(&t, view, 1, c.other, None);
    assert_eq!(
        ring(&t),
        ["w", "hello ", "elsewhere"],
        "once taken it is ned's own"
    );
    clip.write(ClipSelection::Clipboard, "pasted".into(), WriteOpts::default());
    yank(&t, view, c.yank, None).expect("yanks");
    assert_eq!(t.text(b), "pastedorld");
    assert_eq!(
        ring(&t)[0],
        "pasted",
        "a yanked foreign text becomes the newest kill"
    );
    yank(&t, view, c.yank, None).expect("yanks");
    assert_eq!(
        t.text(b),
        "pastedpastedorld",
        "ned's own text is yanked from the ring"
    );
}

#[test]
fn yank_pop_replaces_each_of_two_touching_yanks() {
    let large = ned_core::edit::PASTE_ON_POOL;
    for (size, swap) in [(1, false), (large, false), (1, true), (large, true)] {
        let region = |start, end| Selection {
            head: if swap { start } else { end },
            mark: Some(if swap { end } else { start }),
            goal: None,
        };
        let t = TestCore::new();
        let c = commands(&t);
        let (b, view) = setup(&t, "ab", &[region(0, 1), region(1, 2)], RegionState::Active);
        let text = "X".repeat(size);
        common::update(&t, |cx| {
            let ed = cx.editor();
            ed.views[view].sels.set_primary(1);
            ed.kill.push(KillEntry::text("old"));
            ed.kill.push(KillEntry::text(text.as_str()));
        });
        let prefix = if swap { Prefix::Universal(1) } else { Prefix::None };
        yank_with(&t, view, c.yank, None, prefix).expect("yanks");
        assert_eq!(t.text(b), text.repeat(2));
        common::update(&t, |cx| {
            let sels = &mut cx.editor().views[view].sels;
            assert_eq!(sels.as_slice(), [region(0, size), region(size, 2 * size)]);
            assert_eq!(sels.primary_index(), 1);
            sels.set_region(RegionState::Inactive);
            let inv = invocation(cx, c.yank, view, Some(c.yank));
            kill::yank_pop(cx, &inv, 1).expect("cycles both yanks");
            ned_core::edit::commit::commit_buffer(cx, b);
            assert_eq!(
                cx.editor().views[view].sels.as_slice(),
                [region(0, 3), region(3, 6)]
            );
        });
        assert_eq!(t.text(b), "oldold");
    }
}

/// Run `meanwhile` after the pool replies but before the command applies the result.
fn after_pool(
    t: &TestCore,
    task: impl Future<Output = CmdResult>,
    meanwhile: impl FnOnce(&TestCore),
) -> CmdResult {
    let pool = &t.core.services().cpu;
    // Hold the shared permit and the interactive reserve until the task queues its work.
    let budget = pool.budget();
    let held = [(); 2].map(|()| budget.try_acquire(Prio::Interactive).expect("free permit"));
    LocalSet::new().block_on(&t.rt, async {
        let mut task = pin!(task);
        assert!(futures_util::poll!(&mut task).is_pending());
        assert!(!pool.is_idle(), "the command queued its edit");
        drop(held);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !pool.is_idle() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the pool answered");
        meanwhile(t);
        task.await
    })
}

/// Yank the second newest kill to bypass the clipboard.
fn yank_of(t: &TestCore, view: ViewId, entry: KillEntry) -> Invocation {
    let command = commands(t).yank;
    t.core
        .update(|cx| {
            let ring = &mut cx.editor().kill;
            ring.push(entry);
            ring.push(KillEntry::text("newest"));
            Invocation {
                prefix: Prefix::Number(2),
                ..invocation(cx, command, view, None)
            }
        })
        .expect("free")
}

fn show_other(t: &TestCore, view: ViewId, text: &str, sel: Selection) -> BufferId {
    t.core
        .update(|cx| {
            let b = cx
                .editor()
                .create_buffer(BufferSpec::new("other", BufferKind::File));
            cx.edit(b).expect("writable").insert(0, text).expect("fits");
            ned_core::edit::commit::commit_buffer(cx, b);
            let ed = cx.editor();
            assert_eq!(ed.show_buffer(view, b), view);
            ed.views[view].sels.set(0, sel);
            ed.views[view].sels.set_region(RegionState::Active);
            b
        })
        .expect("free")
}

fn selection(t: &TestCore, view: ViewId) -> (Selection, bool) {
    t.core
        .read(|r| {
            let sels = &r.editor().views[view].sels;
            (*sels.primary(), sels.region.is_active())
        })
        .expect("free")
}

#[test]
fn a_rectangle_yank_replaces_each_destination() {
    let t = TestCore::new();
    let sels = [0, 4].map(|start| Selection {
        head: start + 3,
        mark: Some(start),
        goal: None,
    });
    let (b, view) = setup(&t, "foo foo", &sels, RegionState::Active);
    let entry = KillEntry {
        parts: [Arc::from("x"), Arc::from("y")].into_iter().collect(),
        spans: None,
        rect: true,
    };
    let inv = yank_of(&t, view, entry);
    LocalSet::new()
        .block_on(&t.rt, kill::yank(&t.core, &inv))
        .expect("paste");
    assert_eq!(t.text(b), "x y");
}

#[test]
fn a_yank_between_cr_and_lf_preserves_the_break_at_both_sizes() {
    for text in [
        "one\ntwo".to_owned(),
        "x".repeat(ned_core::edit::PASTE_ON_POOL + 1),
    ] {
        let t = TestCore::new();
        let (b, view) = setup(&t, "ab\r\ncd", &[Selection::at(3)], RegionState::Inactive);
        let inv = yank_of(&t, view, KillEntry::text(text.as_str()));
        LocalSet::new()
            .block_on(&t.rt, kill::yank(&t.core, &inv))
            .expect("paste");
        assert_eq!(t.text(b), format!("ab{text}\r\ncd"));
        let (sel, _) = selection(&t, view);
        assert_eq!(sel.mark, Some(2));
        assert_eq!(sel.head, 2 + text.len());
    }
}

#[test]
fn a_paste_and_a_yank_pop_refuse_too_many_copies_before_editing() {
    let t = TestCore::new();
    let command = commands(&t).yank;
    let cursors: Vec<_> = (0..65).map(Selection::at).collect();
    let original = "\n".repeat(cursors.len());
    let (b, view) = setup(&t, &original, &cursors, RegionState::Inactive);
    let large = KillEntry::text("x".repeat(1 << 20));
    common::update(&t, |cx| cx.editor().kill.push(large));
    let err = yank(&t, view, command, None).expect_err("65 MiB");
    assert!(err.to_string().contains("64 MiB"));
    assert_eq!(t.text(b), original);

    common::update(&t, |cx| cx.editor().kill.push(KillEntry::text("y")));
    yank(&t, view, command, None).expect("small yank");
    let before = t.text(b);
    common::update(&t, |cx| {
        let inv = invocation(cx, command, view, Some(command));
        let err = kill::yank_pop(cx, &inv, 1).expect_err("65 MiB");
        assert!(err.to_string().contains("64 MiB"));
        assert_eq!(
            cx.editor().kill.current().map(KillEntry::joined).as_deref(),
            Some("y")
        );
    });
    assert_eq!(t.text(b), before);
}

#[test]
fn block_padding_counts_towards_the_paste_limit() {
    let t = TestCore::new();
    let column = 8192;
    let gaps = ned_core::edit::MAX_REPEATED / column;
    let edge = "a".repeat(column);
    let original = format!("{edge}{}{edge}", "\n".repeat(gaps + 1));
    let block = Selection {
        head: original.len(),
        mark: Some(column),
        goal: None,
    };
    let (b, view) = setup(&t, &original, &[block], RegionState::Active);
    common::update(&t, |cx| cx.editor().views[view].sels.set_rect(true));
    let inv = yank_of(&t, view, KillEntry::text("x"));
    let err = LocalSet::new()
        .block_on(&t.rt, kill::yank(&t.core, &inv))
        .expect_err("64 MiB of padding plus the paste");
    assert!(err.to_string().contains("64 MiB"));
    assert_eq!(t.text(b), original);
    assert_eq!(selection(&t, view), (block, true));
}

#[test]
fn a_large_block_paste_pads_short_rows_and_undoes_in_one_step() {
    for middle in ["x", ""] {
        let t = TestCore::new();
        let original = format!("abc\n{middle}\nabc");
        let block = Selection {
            head: original.len(),
            mark: Some(2),
            goal: None,
        };
        let (b, view) = setup(&t, &original, &[block], RegionState::Active);
        common::update(&t, |cx| cx.editor().views[view].sels.set_rect(true));
        let big = "P".repeat(22_000);
        let inv = yank_of(&t, view, KillEntry::text(big.as_str()));
        after_pool(&t, kill::yank(&t.core, &inv), |t| {
            assert_eq!(t.text(b), original, "no padding before the paste");
            assert_eq!(selection(t, view), (block, true));
        })
        .expect("paste");
        assert_eq!(t.text(b), format!("ab{big}\n{middle:2}{big}\nab{big}"));
        let n = big.len();
        common::update(&t, |cx| {
            let ed = cx.editor();
            ed.flush(b);
            let sels = &ed.views[view].sels;
            assert!(!sels.rect && !sels.region.is_active());
            assert_eq!(sels.primary_index(), 2);
            let starts = [2, n + 5, 2 * n + 8];
            let expected = starts.map(|start| Selection {
                mark: Some(start),
                head: start + n,
                goal: None,
            });
            assert_eq!(sels.as_slice(), expected.as_slice());
            ned_core::edit::commit::undo(cx, view, 1, false).expect("one undo");
        });
        assert_eq!(t.text(b), original);
    }
}

#[test]
fn cancelling_a_large_paste_leaves_a_ragged_block_or_its_waiting_cursors_intact() {
    for edge in [false, true] {
        let t = TestCore::new();
        let block = Selection {
            head: 2,
            mark: Some(8),
            goal: None,
        };
        let (b, view) = setup(&t, "abc\n\nabc", &[block], RegionState::Active);
        let before = common::update(&t, |cx| {
            let ed = cx.editor();
            ed.flush(b);
            ed.views[view].sels.set_rect(true);
            if edge {
                assert!(ned_core::select::ops::block_edge(ed, view));
            }
            ed.views[view].sels.clone()
        });
        let big = "P".repeat(22_000);
        let inv = yank_of(&t, view, KillEntry::text(big.as_str()));
        let result = after_pool(&t, kill::yank(&t.core, &inv), |_| inv.cancel.cancel());
        assert!(matches!(result, Err(CmdError::Cancelled)), "{result:?}");
        assert_eq!(t.text(b), "abc\n\nabc");
        t.core
            .read(|r| assert_eq!(r.editor().views[view].sels, before))
            .expect("free");
        if edge {
            yank(&t, view, inv.command, None).expect("paste at the waiting cursors");
            assert_eq!(t.text(b), format!("ab{big}c\n  {big}\nab{big}c"));
        }
    }
}

#[test]
fn a_large_paste_leaves_a_cursor_moved_meanwhile_and_cannot_be_cycled() {
    let big = "x".repeat(65 * 1024);
    for rect in [false, true] {
        let t = TestCore::new();
        let replaced = Selection {
            head: 2,
            mark: Some(1),
            goal: None,
        };
        let (b, view) = setup(&t, "abc", &[replaced], RegionState::Active);
        let entry = KillEntry {
            rect,
            ..KillEntry::text(big.as_str())
        };
        let mut inv = yank_of(&t, view, entry);
        let follows = |inv: &Invocation| {
            t.core
                .read(|r| kill::follows_yank(r.editor(), inv))
                .expect("free")
        };
        let moved = Selection::at(0);
        after_pool(&t, kill::yank(&t.core, &inv), |t| {
            t.core
                .update(|cx| {
                    let sels = &mut cx.editor().views[view].sels;
                    sels.set_region(RegionState::Inactive);
                    sels.set(0, moved);
                })
                .expect("free");
        })
        .expect("pastes");
        assert_eq!(t.text(b), format!("a{big}c"), "rect: {rect}");
        assert_eq!(selection(&t, view).0, moved, "rect: {rect}");
        inv.last = Some(inv.command);
        assert!(
            !follows(&inv),
            "no paste around the cursor to replace, rect: {rect}"
        );
        yank(&t, view, inv.command, None).expect("yanks again");
        assert!(follows(&inv), "rect: {rect}");
    }
}

#[test]
fn quit_after_backgrounding_stops_prepared_cuts_and_pastes() {
    use ned_core::command::dispatch::Dispatcher;
    use ned_core::keymap::Binding;
    use ned_core::registry::{OwnerClass, Registrar};

    let t = TestCore::new();
    let c = commands(&t);
    common::update(&t, |cx| {
        let ed = cx.editor();
        let unit = ed.units.open("test");
        let mut reg = Registrar::new(ed, unit, OwnerClass::User);
        for keys in ["C-c C-g", "C-x a"] {
            reg.bind("global", keys, Binding::command("test.other"))
                .expect("binding");
        }
    });
    let seq = std::cell::Cell::new(0);
    let text = "x".repeat(ned_core::edit::PASTE_ON_POOL + 1);
    let all = Selection {
        head: text.len(),
        mark: Some(0),
        goal: None,
    };
    let (b, view) = setup(&t, &text, &[all], RegionState::Active);
    for command in [c.kill, c.yank] {
        let mut inv = common::update(&t, |cx| invocation(cx, command, view, None));
        inv.cancel = ned_base::CancelToken::quit_scoped(&t.core.services().interrupt.quit);
        let interrupt = |t: &TestCore| {
            inv.cancel.detach();
            let mut dispatcher = Dispatcher::new();
            let mut keys = |spec| {
                for event in common::key_events(&seq, spec) {
                    dispatcher.input(&t.core, event);
                }
            };
            keys("C-c C-g");
            assert_eq!(
                common::update(t, |cx| cx.editor().cmdloop.outside.last_command),
                Some(c.other)
            );
            assert!(!inv.cancel.is_cancelled(), "the binding kept the key");
            keys("C-x C-g");
            assert!(inv.cancel.is_cancelled(), "an unbound quit reaches the worker");
        };
        let result = if command == c.kill {
            after_pool(&t, kill::kill(&t.core, &inv), interrupt)
        } else {
            let paste = kill::insert_entry(&t.core, &inv, KillEntry::text("y".repeat(text.len())), false);
            after_pool(&t, paste, interrupt)
        };
        assert!(matches!(result, Err(CmdError::Cancelled)), "{result:?}");
        assert_eq!(t.text(b), text);
        assert!(ring(&t).is_empty());
    }
}

#[test]
fn a_large_kill_yanks_back_with_its_spans() {
    let t = TestCore::new();
    let c = commands(&t);
    let big = "y".repeat(80 * 1024);
    let (b, view) = setup(&t, &big, &[Selection::at(0)], RegionState::Inactive);
    let face = SpanPatch {
        keys: SpanKeys::FACE,
        props: SpanProps {
            face: Some(FaceId(7)),
            ..SpanProps::default()
        },
    };
    t.core
        .update(|cx| {
            cx.edit(b)
                .expect("writable")
                .set_span(10..20, face)
                .expect("inside");
            ned_core::edit::commit::commit_buffer(cx, b);
        })
        .expect("free");
    kill_forward(&t, view, big.len(), c.kill, None);
    assert_eq!(t.text(b), "");
    yank(&t, view, c.yank, None).expect("yanks");
    assert_eq!(t.text(b), big, "the paste went through the pool");
    let faces: Vec<usize> = t
        .core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let spans = ed.buffers.get_mut(b).expect("scratch").derived().spans;
            (0..40)
                .filter(|&p| spans.at(p).is_some_and(|s| s.face == Some(FaceId(7))))
                .collect()
        })
        .expect("free");
    assert_eq!(faces, (10..20).collect::<Vec<_>>());
    t.core
        .update(|cx| ned_core::edit::commit::undo(cx, view, 1, false))
        .expect("free")
        .expect("one step");
    assert_eq!(t.text(b), "", "the paste and its spans undo as one step");
    t.core
        .update(|cx| ned_core::edit::commit::redo(cx, view, 1))
        .expect("free")
        .expect("one step");
    assert_eq!(t.text(b), big, "redo brings the paste back");
    let faces: Vec<usize> = t
        .core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let spans = ed.buffers.get_mut(b).expect("scratch").derived().spans;
            (0..40)
                .filter(|&p| spans.at(p).is_some_and(|s| s.face == Some(FaceId(7))))
                .collect()
        })
        .expect("free");
    assert_eq!(faces, (10..20).collect::<Vec<_>>(), "with its spans (span redo)");
}

fn late_clipboard() -> (TestCore, LocalSet, ClipRequests) {
    let mut t = TestCore::new();
    let (client, requests) = clipboard_channel();
    let lane = std::mem::replace(&mut t.lane, service_lane().1);
    let (ui, input) = input_lane();
    let local = LocalSet::new();
    let run = CoreLoop::new(t.core.clone(), input, lane, PublishedViews::default()).run();
    // End the loop after installing the clipboard so the test can drive the yank.
    ui.send(UiMsg::Clipboard(client));
    drop(ui);
    local.block_on(&t.rt, run);
    (t, local, requests)
}

#[test]
fn a_new_focus_read_retires_the_previous_clipboard_even_on_failure() {
    for error in [ClipError::Empty, ClipError::Timeout, ClipError::Unavailable] {
        let (t, local, requests) = late_clipboard();
        local.block_on(&t.rt, async {
            for answer in [Ok("old".to_owned()), Err(error.clone())] {
                common::update(&t, |cx| clipboard::focus_changed(cx, true));
                run_ready().await;
                let Some(ClipRequest::Read { reply, .. }) = requests.try_recv() else {
                    panic!("missing focus read");
                };
                reply.send(answer).expect("focus read");
                run_ready().await;
            }
            common::update(&t, |cx| kill::kill_new(cx, KillEntry::text("new")));
        });
        assert_eq!(ring(&t), ["new"]);
    }
}

async fn answer_yank(
    t: &TestCore,
    inv: &Invocation,
    requests: &ClipRequests,
    meanwhile: impl FnOnce(),
) -> CmdResult {
    let mut paste = pin!(kill::yank(&t.core, inv));
    assert!(futures_util::poll!(&mut paste).is_pending());
    let Some(ClipRequest::Read { reply, .. }) = requests.try_recv() else {
        panic!("the yank did not ask for the clipboard");
    };
    meanwhile();
    reply.send(Ok("foreign".into())).expect("still waiting");
    paste.await
}

#[test]
fn a_prefix_update_during_the_clipboard_read_keeps_the_waiting_block_aligned() {
    let (t, local, requests) = late_clipboard();
    let block = Selection {
        head: 4,
        mark: Some(10),
        goal: None,
    };
    let (b, view) = setup(&t, "> abc\n\nabc", &[block], RegionState::Active);
    let command = commands(&t).yank;
    let inv = common::update(&t, |cx| {
        let ed = cx.editor();
        ed.views[view].sels.set_rect(true);
        assert!(ned_core::select::ops::block_edge(ed, view));
        invocation(cx, command, view, None)
    });
    let paste = answer_yank(&t, &inv, &requests, || {
        common::update(&t, |cx| {
            let before = cx.editor().buffers.get(b).expect("draft").version();
            cx.edit(b).expect("edit").insert(0, "reply\n").expect("prefix");
            ned_core::edit::commit::commit_buffer(cx, b).expect("committed");
            kill::prefix_changed(
                cx.editor().buffers.get_mut(b).expect("draft"),
                before,
                "reply\n> ".len(),
            );
        });
    });
    local.block_on(&t.rt, paste).expect("paste");
    assert_eq!(t.text(b), "reply\n> aforeignbc\n   foreign\nabcforeign");
}

#[test]
fn a_secret_paste_leaves_no_fallback_even_if_the_focus_read_answers_later() {
    let (t, local, requests) = late_clipboard();
    let (b, view) = setup(&t, "", &[Selection::at(0)], RegionState::Inactive);
    let command = commands(&t).yank;
    let inv = common::update(&t, |cx| {
        let buffer = cx.editor().buffers.get_mut(b).expect("scratch");
        buffer.flags.insert(BufferFlags::SECRET);
        invocation(cx, command, view, None)
    });
    local.block_on(&t.rt, async {
        common::update(&t, |cx| clipboard::focus_changed(cx, true));
        run_ready().await;
        let Some(ClipRequest::Read { reply, .. }) = requests.try_recv() else {
            panic!("missing focus read");
        };
        answer_yank(&t, &inv, &requests, || {}).await.expect("paste");
        assert_eq!(t.text(b), "foreign");
        assert!(ring(&t).is_empty());
        reply.send(Ok("foreign".into())).expect("focus read");
        run_ready().await;
        let mut fallback = pin!(clipboard::read_text(&t.core, ClipSelection::Clipboard));
        assert!(futures_util::poll!(&mut fallback).is_pending());
        let Some(ClipRequest::Read { reply, .. }) = requests.try_recv() else {
            panic!("missing clipboard read");
        };
        reply.send(Err(ClipError::Timeout)).expect("timeout");
        assert_eq!(fallback.await.expect("read"), None);
    });
    common::update(&t, |cx| kill::kill_new(cx, KillEntry::text("ordinary")));
    assert_eq!(ring(&t), ["ordinary"]);
}

#[test]
fn a_yank_whose_window_shows_another_buffer_when_the_clipboard_answers_is_dropped() {
    let (t, local, requests) = late_clipboard();
    let (a, view) = setup(&t, "ab", &[Selection::at(1)], RegionState::Inactive);
    let command = commands(&t).yank;
    let inv = t
        .core
        .update(|cx| invocation(cx, command, view, None))
        .expect("free");
    let mut other = None;
    let dropped = local.block_on(
        &t.rt,
        answer_yank(&t, &inv, &requests, || {
            other = Some(show_other(&t, view, "other", Selection::at(0)));
        }),
    );
    let b = other.expect("shown");
    assert!(matches!(dropped, Err(CmdError::Cancelled)), "{dropped:?}");
    assert_eq!((t.text(a).as_str(), t.text(b).as_str()), ("ab", "other"));
    assert_eq!(ring(&t), Vec::<String>::new());
    // The text still counts as foreign, so the next yank inserts it.
    let inv = t
        .core
        .update(|cx| invocation(cx, command, view, None))
        .expect("free");
    local
        .block_on(&t.rt, answer_yank(&t, &inv, &requests, || {}))
        .expect("yanks");
    assert_eq!(t.text(b), "foreignother");
}

#[test]
fn a_late_clipboard_reply_cannot_replace_a_new_selection() {
    for replace_set in [false, true] {
        let (t, local, requests) = late_clipboard();
        let sel = Selection {
            head: 2,
            mark: Some(0),
            goal: None,
        };
        let (b, view) = setup(&t, "abc", &[sel], RegionState::Inactive);
        let command = commands(&t).yank;
        let inv = t
            .core
            .update(|cx| invocation(cx, command, view, None))
            .expect("free");
        let paste = answer_yank(&t, &inv, &requests, || {
            t.core
                .update(|cx| {
                    let sels = &mut cx.editor().views[view].sels;
                    if replace_set {
                        // A replacement can have the old version, even at a different position.
                        let mut other = SelectionSet::new(0);
                        other.set(0, Selection::at(1));
                        assert_eq!(other.version(), sels.version());
                        *sels = other;
                    } else {
                        // Activating the region alone changes what the paste would delete.
                        sels.set_region(RegionState::Active);
                    }
                })
                .expect("free");
        });
        let result = local.block_on(&t.rt, paste);
        assert!(matches!(result, Err(CmdError::Cancelled)), "{result:?}");
        assert_eq!(t.text(b), "abc");
        assert!(ring(&t).is_empty(), "the foreign text stays untaken");
    }
}

#[test]
fn quitting_a_yank_stops_its_wait_for_the_clipboard() {
    let (t, local, requests) = late_clipboard();
    let (b, view) = setup(&t, "ab", &[Selection::at(1)], RegionState::Inactive);
    let command = commands(&t).yank;
    let inv = t
        .core
        .update(|cx| invocation(cx, command, view, None))
        .expect("free");
    local.block_on(&t.rt, async {
        let mut paste = pin!(kill::yank(&t.core, &inv));
        assert!(futures_util::poll!(&mut paste).is_pending());
        let request = requests.try_recv().expect("a clipboard request");
        inv.cancel.cancel();
        assert!(matches!(
            futures_util::poll!(&mut paste),
            Poll::Ready(Err(CmdError::Cancelled))
        ));
        assert!(request.is_abandoned());
    });
    let inv = t
        .core
        .update(|cx| invocation(cx, command, view, None))
        .expect("free");
    let ready = answer_yank(&t, &inv, &requests, || inv.cancel.cancel());
    let result = local.block_on(&t.rt, ready);
    assert!(matches!(result, Err(CmdError::Cancelled)), "{result:?}");
    assert!(ring(&t).is_empty(), "a simultaneous reply stays untaken");
    assert_eq!(t.text(b), "ab");
}

/// Change focus without notifying the clipboard.
fn set_focus(t: &TestCore, focused: bool) {
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let frame = ed.focused_frame().expect("a frame");
            ed.frames[frame].focused = focused;
        })
        .expect("free");
}

#[test]
fn a_secret_paste_after_an_unreported_focus_in_prevents_another_read() {
    let t = TestCore::new();
    let c = commands(&t);
    let (b, view) = setup(&t, "", &[Selection::at(0)], RegionState::Inactive);
    set_focus(&t, false);
    dispatch(&t, c.other, view);
    common::update(&t, |cx| {
        let buffer = cx.editor().buffers.get_mut(b).expect("scratch");
        buffer.flags.insert(BufferFlags::SECRET);
    });
    let clip = &t.core.services().clipboard;
    clip.write(ClipSelection::Clipboard, "foreign".into(), WriteOpts::default());
    set_focus(&t, true);
    yank(&t, view, c.yank, None).expect("paste");
    assert_eq!(t.text(b), "foreign");
    assert!(ring(&t).is_empty());
    dispatch(&t, c.other, view);
    common::update(&t, |cx| kill::kill_new(cx, KillEntry::text("ordinary")));
    assert_eq!(ring(&t), ["ordinary"]);
}

#[test]
fn every_write_carries_what_keeps_it_past_the_exit() {
    let TestCore { core, rt, lane } = TestCore::new();
    let (client, requests) = clipboard_channel();
    let (ui, input) = input_lane();
    let local = LocalSet::new();
    local.spawn_local(CoreLoop::new(core.clone(), input, lane, PublishedViews::default()).run());
    local.block_on(&rt, async {
        ui.send(UiMsg::Clipboard(client));
        run_ready().await;
    });
    core.update(|cx| kill::kill_new(cx, KillEntry::text("kept at exit")))
        .expect("free");
    core.update(|cx| {
        let option = cx
            .editor()
            .reg
            .options
            .id("clipboard.persist")
            .expect("the option");
        let request = SetRequest {
            option,
            scope: OptScope::Global,
            value: Some(Value::Str(ClipPersist::Never.name().into())),
            source: Source::Session,
        };
        store::set_now(cx, request).expect("an allowed value");
        let masked = WriteOpts {
            exclude_from_history: true,
            ..WriteOpts::default()
        };
        clipboard::write_selection(cx, ClipSelection::Primary, Arc::from("let go"), masked);
    })
    .expect("free");
    let writes: Vec<_> = std::iter::from_fn(|| requests.try_recv())
        .filter_map(|request| match request {
            ClipRequest::Write {
                selection,
                text,
                opts,
                ..
            } => Some((
                selection,
                text.to_string(),
                opts.persist,
                opts.exclude_from_history,
            )),
            ClipRequest::Read { .. } | ClipRequest::ReadImage { .. } => None,
        })
        .collect();
    assert_eq!(
        writes,
        [
            (
                ClipSelection::Clipboard,
                "kept at exit".to_owned(),
                ClipPersist::Exit,
                false
            ),
            (
                ClipSelection::Primary,
                "let go".to_owned(),
                ClipPersist::Never,
                true
            ),
        ],
        "clipboard.persist (default exit) rides on every write"
    );
}
