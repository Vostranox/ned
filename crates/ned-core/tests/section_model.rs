// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keyed and streamed renders compared with a full render, including edits during a render.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::ops::Range;
use std::sync::Arc;

use common::{TestCore, special};
use ned_base::{BufferId, FaceId, KeymapId, Pos, ViewId};
use ned_core::AsyncCx;
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::command::dispatch::{ResolvedCall, dispatch};
use ned_core::command::{InvokeOrigin, Prefix};
use ned_core::list::index::{Item, ItemKind, Target};
use ned_core::redisplay::{DisplayUpdate, Redisplay};
use ned_core::section::stream::{apply_batch, split, split_restoring};
use ned_core::section::visibility;
use ned_core::section::{KeyedBlock, SectionDoc, SectionSpec, SectionState, SectionWriter, render_inline};
use ned_core::view::{history, ops};
use ned_display::{InputOrigin, KeySeq, Urgency};
use ned_layout::Top;
use ned_text::{DecorFilter, Goal, Selection};
use proptest::prelude::*;
use smallvec::SmallVec;
use tokio::task::LocalSet;

#[derive(Clone, Debug)]
struct File {
    name: &'static str,
    hidden: bool,
    keymap: bool,
    hunks: Vec<Hunk>,
}

#[derive(Clone, Debug)]
struct Hunk {
    header: &'static str,
    lines: Vec<&'static str>,
}

fn hunk() -> impl Strategy<Value = Hunk> {
    (
        prop::sample::select(vec!["@@ -1 +1 @@", "@@ -5,2 +5,3 @@", "@@ -9 +9,2 @@"]),
        prop::collection::vec(prop::sample::select(vec!["+x", "-y", " z", "+w"]), 0..4),
    )
        .prop_map(|(header, lines)| Hunk { header, lines })
}

fn file() -> impl Strategy<Value = File> {
    (
        prop::sample::select(vec!["a.rs", "b.rs", "c.rs", "d.rs"]),
        any::<bool>(),
        any::<bool>(),
        prop::collection::vec(hunk(), 0..4),
    )
        .prop_map(|(name, hidden, keymap, hunks)| File {
            name,
            hidden,
            keymap,
            hunks,
        })
}

fn files() -> impl Strategy<Value = Vec<File>> {
    prop::collection::vec(file(), 0..6)
}

fn write(w: &mut SectionWriter, files: &[File]) {
    w.line("Head: main", None);
    w.section("unstaged", "", |w| {
        w.heading(&format!("Unstaged changes ({})", files.len()), Some(FaceId(1)));
        for f in files {
            let mut spec = SectionSpec::new("file", f.name).hidden(f.hidden);
            if f.keymap {
                spec = spec.keymap(KeymapId(0));
            }
            w.section_with(spec, |w| {
                w.heading(&format!("modified   {}", f.name), Some(FaceId(2)));
                for h in &f.hunks {
                    w.section("hunk", h.header, |w| {
                        w.heading(h.header, Some(FaceId(3)));
                        for line in &h.lines {
                            w.line(line, None);
                        }
                    });
                }
            });
        }
    });
}

/// Section path, item range, whether the item points back to the section, and fold state.
type Known = (Vec<String>, Option<Range<Pos>>, bool, bool);

#[derive(Debug, PartialEq)]
struct State {
    text: String,
    runs: Vec<(Range<Pos>, Option<FaceId>, Option<KeymapId>)>,
    items: Vec<(Range<Pos>, String, Option<Range<Pos>>)>,
    decorations: Vec<(Range<Pos>, String)>,
    sections: Option<Vec<Known>>,
}

fn render_files(t: &TestCore, buf: BufferId, files: &[File]) {
    t.core
        .update(|cx| render_inline(cx, buf, SectionDoc::build(|w| write(w, files))))
        .expect("free")
        .expect("the buffer is at the patch's version");
}

fn state(core: &AsyncCx, buf: BufferId) -> State {
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buf);
        let b = ed.buffers.get_mut(buf).expect("the buffer");
        let len = b.text().len();
        let text = b.text().slice(0..len).to_string();
        let runs = b
            .spans()
            .runs(0..len)
            .filter(|(_, p)| p.face.is_some() || p.keymap.is_some())
            .map(|(r, p)| (r, p.face, p.keymap))
            .collect();
        let items = b
            .items
            .iter()
            .map(|(_, r, i)| {
                let parent = i.parent.and_then(|p| b.items.range(p));
                (r, format!("{:?} {:?}", i.kind, i.flags), parent)
            })
            .collect();
        let decorations = b
            .derived()
            .decor
            .query(0..len, &DecorFilter::default())
            .map(|(r, _, d)| (r, format!("{:?}", d.kind)))
            .collect();
        let sections = b.ext.get::<SectionState>().map(|s| {
            let table = s.table();
            table
                .iter()
                .skip(1)
                .map(|(n, _)| {
                    let path = table.path(n).iter().map(|(t, v)| format!("{t}:{v}")).collect();
                    let item = s.item_of(n);
                    let back = item.and_then(|k| s.node_of(k)) == Some(n);
                    (path, item.and_then(|k| b.items.range(k)), back, s.hidden(n))
                })
                .collect()
        });
        State {
            text,
            runs,
            items,
            decorations,
            sections,
        }
    })
    .expect("free")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn a_keyed_diff_leaves_what_a_full_render_leaves(old in files(), new in files()) {
        let t = TestCore::new();
        let (keyed, fresh) = (special(&t, "keyed"), special(&t, "fresh"));
        render_files(&t, keyed, &old);
        render_files(&t, keyed, &new);
        render_files(&t, fresh, &new);
        prop_assert_eq!(state(&t.core, keyed), state(&t.core, fresh));
    }
}

fn status(names: &[(&'static str, &[&'static str])]) -> Vec<File> {
    names
        .iter()
        .map(|(name, headers)| File {
            name,
            hidden: false,
            keymap: false,
            hunks: headers
                .iter()
                .map(|header| Hunk {
                    header,
                    lines: vec!["+x"],
                })
                .collect(),
        })
        .collect()
}

fn point_at(t: &TestCore, buf: BufferId, needle: &str) -> ViewId {
    let view = t.window();
    let at = t.text(buf).find(needle).expect("the text is there");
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

fn point(t: &TestCore, view: ViewId) -> Pos {
    t.core
        .read(|r| {
            r.editor()
                .views
                .get(view)
                .expect("the window")
                .sels
                .primary()
                .head
        })
        .expect("free")
}

#[test]
fn unchanged_sections_keep_their_selections_and_vanished_ones_hand_them_on() {
    let t = TestCore::new();
    let buf = special(&t, "status");
    render_files(
        &t,
        buf,
        &status(&[("a.rs", &["@@ -1 +1 @@"]), ("b.rs", &["@@ -5,2 +5,3 @@"])]),
    );
    let view = point_at(&t, buf, "@@ -5,2");
    render_files(
        &t,
        buf,
        &status(&[
            ("a.rs", &["@@ -1 +1 @@", "@@ -9 +9,2 @@"]),
            ("b.rs", &["@@ -5,2 +5,3 @@"]),
        ]),
    );
    let text = t.text(buf);
    assert_eq!(
        point(&t, view),
        text.find("@@ -5,2").expect("b's hunk"),
        "b's hunk kept point"
    );

    let at = text.find("@@ -9").expect("a's second hunk");
    t.core
        .update(|cx| {
            let v = cx.editor().views.get_mut(view).expect("the window");
            let primary = v.sels.primary_index();
            v.sels.set(primary, Selection::at(at + 4));
        })
        .expect("free");
    render_files(
        &t,
        buf,
        &status(&[("a.rs", &["@@ -1 +1 @@"]), ("b.rs", &["@@ -5,2 +5,3 @@"])]),
    );
    let text = t.text(buf);
    assert_eq!(
        point(&t, view),
        text.find("@@ -1 +1 @@").expect("a's first hunk"),
        "the last hunk of a.rs vanished: point goes to its file's last hunk, as magit's successor does"
    );
}

fn top_line(t: &TestCore, view: ViewId) -> u32 {
    t.core
        .read(|r| r.editor().views.get(view).expect("the window").layout.top().block)
        .expect("free")
}

fn start_at(t: &TestCore, view: ViewId, buf: BufferId, needle: &str) {
    let at = t.text(buf).find(needle).expect("the text is there");
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let line = ed.buffers.get(buf).expect("the buffer").text().line_of(at);
            let v = ed.views.get_mut(view).expect("the window");
            v.layout.set_top(Top::at(line));
        })
        .expect("free");
}

fn line_of(t: &TestCore, buf: BufferId, needle: &str) -> u32 {
    let text = t.text(buf);
    let at = text.find(needle).expect("the text is there");
    u32::try_from(text[..at].matches('\n').count()).expect("few lines")
}

#[test]
fn inserting_a_section_before_a_kept_heading_moves_point_and_window_start_with_it() {
    let t = TestCore::new();
    let buf = special(&t, "status");
    let render = |untracked| {
        let doc = SectionDoc::build(|w| {
            w.section("headers", "", |w| {
                w.heading("Head: main", None);
            });
            if untracked {
                w.section("untracked", "", |w| {
                    w.heading("Untracked files", None);
                    w.line("new.txt", None);
                });
            }
            w.section("unstaged", "", |w| {
                w.heading("Unstaged changes", None);
            });
        });
        common::update(&t, |cx| render_inline(cx, buf, doc)).expect("render");
    };
    render(false);
    let heading = "Unstaged changes";
    let view = point_at(&t, buf, heading);
    start_at(&t, view, buf, heading);
    render(true);
    assert_eq!(point(&t, view), t.text(buf).find(heading).expect("heading"));
    assert_eq!(top_line(&t, view), line_of(&t, buf, heading));
}

#[test]
fn a_hunk_renumbered_by_an_edit_above_it_keeps_point_and_the_window_start() {
    let t = TestCore::new();
    let buf = writable(&t, "status");
    let mut files = status(&[("a.rs", &["@@ -1 +1 @@", "@@ -9 +9,2 @@"])]);
    files[0].hunks[0].lines = vec!["+one"];
    files[0].hunks[1].lines = vec!["+two", "+three"];
    render_files(&t, buf, &files);
    let view = point_at(&t, buf, "+three");
    let at = t.text(buf).find("+one").expect("the line") + "+one".len();
    t.core
        .update(|cx| {
            cx.edit(buf)
                .expect("writable")
                .replace(at..at, "\n+new")
                .expect("fits");
            ned_core::edit::commit::commit_buffer(cx, buf);
        })
        .expect("free");
    start_at(&t, view, buf, "+two");
    // Leaving the edit first shows git's state before the save. Saving changes the second
    // hunk's identity because its start line moves.
    render_files(&t, buf, &files);
    files[0].hunks[0].lines = vec!["+one", "+new"];
    files[0].hunks[1].header = "@@ -9 +10,2 @@";
    render_files(&t, buf, &files);
    let text = t.text(buf);
    assert_eq!(
        point(&t, view),
        text.find("+three").expect("the second hunk's last line"),
        "point stays on its line of the renumbered hunk"
    );
    assert_eq!(
        top_line(&t, view),
        line_of(&t, buf, "+two"),
        "the window starts on the renumbered hunk's first body line again"
    );
}

#[test]
fn a_streamed_render_applies_viewport_first_and_ends_as_a_full_one() {
    let t = TestCore::new();
    let (streamed, fresh) = (special(&t, "streamed"), special(&t, "fresh"));
    let lines: Vec<String> = (0..12_000)
        .map(|i| format!("+line {i:05} of a long hunk"))
        .collect();
    let big = move |w: &mut SectionWriter| {
        w.section("file", "big.rs", |w| {
            w.heading("modified   big.rs", Some(FaceId(2)));
            w.section("hunk", "@@ -1 +1,12000 @@", |w| {
                w.heading("@@ -1 +1,12000 @@", None);
                for line in &lines {
                    w.line(line, Some(FaceId(4)));
                }
            });
        });
    };
    let doc = SectionDoc::build(&big);
    let len = doc.text().len();
    t.core
        .update(|cx| render_inline(cx, fresh, doc.clone()))
        .expect("free")
        .expect("applies");
    let patch = patch_to(&t, streamed, doc);
    let viewport = len / 2..len / 2 + 2000;
    let batches = split(streamed, patch, viewport.clone());
    assert!(batches.len() > 2, "a large render streams in chunks");
    let first = batches[0].chunks().next().expect("a chunk");
    let first_text = first
        .change()
        .result
        .slice(0..first.change().result.len())
        .to_string();
    let target = doc_text_at(&t, fresh, viewport.start);
    assert!(
        first_text.contains(&target),
        "the first chunk holds the viewport's line"
    );
    for mut batch in batches {
        t.core
            .update(|cx| while apply_batch(cx, &mut batch) == ned_core::Progress::More {})
            .expect("free");
    }
    assert_eq!(state(&t.core, streamed), state(&t.core, fresh));
}

fn doc_text_at(t: &TestCore, buf: BufferId, p: Pos) -> String {
    let text = t.text(buf);
    let start = text[..p].rfind('\n').map_or(0, |i| i + 1);
    let end = text[p..].find('\n').map_or(text.len(), |i| p + i);
    text[start..end].to_owned()
}

fn writable(t: &TestCore, name: &str) -> BufferId {
    t.core
        .update(|cx| {
            cx.editor()
                .create_buffer(BufferSpec::new(name, BufferKind::Special))
        })
        .expect("free")
}

/// Large enough to force a render across several chunks.
fn blocks(w: &mut SectionWriter, fill: char) {
    w.line("Head: top", None);
    let line: String = std::iter::repeat_n(fill, 29).collect();
    for i in 0..6 {
        w.section("block", &i.to_string(), |w| {
            w.heading(&format!("block {i}"), None);
            for _ in 0..1_100 {
                w.line(&line, None);
            }
        });
    }
}

fn patch_to(t: &TestCore, buf: BufferId, doc: SectionDoc) -> ned_core::section::SectionPatch {
    let (prev, base, at) = t
        .core
        .read(|r| {
            let b = r.editor().buffers.get(buf).expect("the buffer");
            (
                ned_core::section::SectionState::table_for(b),
                b.text().clone(),
                b.version(),
            )
        })
        .expect("free");
    SectionDoc::diff(&prev, doc, &base, at)
}

#[test]
fn a_rejected_render_leaves_the_listing_and_pending_edit_alone() {
    let t = TestCore::new();
    for change in [false, true] {
        let buf = writable(&t, if change { "changed" } else { "unchanged" });
        let doc = |title: &str| {
            SectionDoc::build(|w| {
                w.section("file", "a", |w| {
                    w.heading(title, None);
                });
            })
        };
        common::update(&t, |cx| render_inline(cx, buf, doc("first"))).expect("render");
        let patch = patch_to(&t, buf, doc(if change { "next" } else { "first" }));
        let keys = item_keys(&t, buf);
        common::update(&t, |cx| {
            cx.edit(buf).expect("edit").replace(1..2, "!").expect("replace");
            assert!(ned_core::section::apply::apply_sections(cx, buf, patch).is_err());
            cx.rollback(buf);
            assert!(
                cx.editor()
                    .buffers
                    .get(buf)
                    .expect("buffer")
                    .ext
                    .get::<SectionState>()
                    .is_some()
            );
        });
        assert_eq!(t.text(buf), "first\n");
        assert_eq!(item_keys(&t, buf), keys);
    }
}

#[test]
fn a_replacement_restores_every_cursor_before_normalizing() {
    for streamed in [false, true] {
        let t = TestCore::new();
        let buf = special(&t, "status");
        let doc = |body: &str| {
            SectionDoc::build(|w| {
                w.section("file", "a", |w| {
                    w.heading("file", None).line(body, None);
                });
                w.section("file", "b", |w| {
                    w.heading("kept", None);
                });
            })
        };
        common::update(&t, |cx| render_inline(cx, buf, doc("abcdef"))).expect("before");
        let view = point_at(&t, buf, "bcd");
        common::update(&t, |cx| {
            let sels = &mut cx.editor().views[view].sels;
            sels.add(Selection::at(9));
            sels.add(Selection::at(14));
            sels.set_primary(1);
        });
        if streamed {
            let patch = patch_to(&t, buf, doc("abcdefghi"));
            let batches = common::update(&t, |cx| split_restoring(cx.editor(), buf, patch, 0..0));
            for mut batch in batches {
                common::update(&t, |cx| {
                    while apply_batch(cx, &mut batch) == ned_core::Progress::More {}
                });
            }
        } else {
            common::update(&t, |cx| render_inline(cx, buf, doc("abcdefghi"))).expect("after");
        }
        common::update(&t, |cx| {
            let sels = &cx.editor().views[view].sels;
            assert_eq!(
                sels.as_slice().iter().map(|s| s.head).collect::<Vec<_>>(),
                [6, 9, 17]
            );
            assert_eq!(sels.primary().head, 9);
        });
    }
}

#[test]
fn moving_and_scrolling_while_a_render_is_paused_win_over_its_old_plan() {
    let t = TestCore::new();
    let buf = special(&t, "status");
    common::update(&t, |cx| {
        render_inline(cx, buf, SectionDoc::build(|w| blocks(w, 'a')))
    })
    .expect("before");
    let view = point_at(&t, buf, "aaaa");
    let patch = patch_to(&t, buf, SectionDoc::build(|w| blocks(w, 'b')));
    let batches = common::update(&t, |cx| {
        let ed = cx.editor();
        ed.views[view].layout.set_top(Top::at(2));
        split_restoring(ed, buf, patch, 0..10)
    });
    assert!(batches.len() > 1);
    for (i, mut batch) in batches.into_iter().enumerate() {
        common::update(&t, |cx| {
            while apply_batch(cx, &mut batch) == ned_core::Progress::More {}
            if i == 0 {
                let v = &mut cx.editor().views[view];
                v.sels.set(0, Selection::at(3));
                v.layout.set_top(Top::at(5));
            }
        });
    }
    assert_eq!(point(&t, view), 3);
    assert_eq!(top_line(&t, view), 5);
}

#[test]
fn a_stream_stops_at_its_first_stale_chunk() {
    let t = TestCore::new();
    let buf = writable(&t, "diff");
    t.core
        .update(|cx| render_inline(cx, buf, SectionDoc::build(|w| blocks(w, 'a'))))
        .expect("free")
        .expect("applies");
    let patch = patch_to(&t, buf, SectionDoc::build(|w| blocks(w, 'b')));
    let mut batches = split(buf, patch, 0..10).into_iter();
    let mut first = batches.next().expect("a first batch");
    t.core
        .update(|cx| while apply_batch(cx, &mut first) == ned_core::Progress::More {})
        .expect("free");
    t.core
        .update(|cx| {
            cx.edit(buf)
                .expect("writable")
                .replace(6..9, "TOP")
                .expect("the head");
        })
        .expect("free");
    for mut batch in batches {
        t.core
            .update(|cx| while apply_batch(cx, &mut batch) == ned_core::Progress::More {})
            .expect("free");
    }
    assert!(
        t.text(buf).starts_with("Head: TOP\n"),
        "no chunk after the stale one applies over the edit"
    );
}

#[test]
fn a_stream_of_wide_characters_is_cut_between_characters() {
    let t = TestCore::new();
    let (streamed, fresh) = (special(&t, "streamed"), special(&t, "fresh"));
    let wide = |w: &mut SectionWriter| {
        w.section("file", "wide.txt", |w| {
            w.heading("modified   wide.txt", None);
            let line = "é".repeat(40);
            for _ in 0..3_000 {
                w.line(&line, None);
            }
        });
    };
    t.core
        .update(|cx| render_inline(cx, fresh, SectionDoc::build(wide)))
        .expect("free")
        .expect("applies");
    let patch = patch_to(&t, streamed, SectionDoc::build(wide));
    let batches = split(streamed, patch, 0..0);
    assert!(batches.len() > 2, "the insertion is cut into pieces");
    for mut batch in batches {
        t.core
            .update(|cx| while apply_batch(cx, &mut batch) == ned_core::Progress::More {})
            .expect("free");
    }
    assert_eq!(state(&t.core, streamed), state(&t.core, fresh));
}

fn run(t: &TestCore, view: ViewId, command: &str) {
    let (id, frame) = t
        .core
        .read(|r| {
            let ed = r.editor();
            (
                ed.reg.commands.id(command).expect("the command"),
                ed.focused_frame().expect("a frame"),
            )
        })
        .expect("free");
    let call = ResolvedCall {
        command: id,
        keys: KeySeq::Keys(SmallVec::new()),
        origin: InvokeOrigin::Key,
        input: InputOrigin::Interactive,
        args: None,
        prefix: Some(Prefix::None),
        shift_translated: false,
        frame,
        view,
        press: None,
    };
    LocalSet::new().block_on(&t.rt, async {
        dispatch(&t.core, call);
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
    });
}

#[test]
fn an_offscreen_snapshot_leaves_commands_refused_until_the_window_shows_the_replacement() {
    for drop_hold_before_snapshot in [false, true] {
        let t = TestCore::new();
        let buf = special(&t, "status");
        render_files(&t, buf, &status(&[("a.rs", &["@@ -1 @@", "@@ -9 @@"])]));
        let view = point_at(&t, buf, "@@ -1");
        t.core
            .update(|cx| Redisplay::new().run(cx, Urgency::Background))
            .expect("free")
            .expect("a visible change");
        let hold = DisplayUpdate::default();
        t.core
            .update(|cx| hold.begin(cx.editor().buffers.get_mut(buf).expect("the buffer")))
            .expect("free");
        render_files(
            &t,
            buf,
            &status(&[("a.rs", &["@@ -1 @@", "@@ -5 @@"]), ("b.rs", &["@@ -3 @@"])]),
        );
        // Without the hold the replacement is complete, but no window has shown it yet.
        let hold = (!drop_hold_before_snapshot).then_some(hold);
        let before = point(&t, view);
        t.core
            .update(|cx| ned_core::redisplay::shot::snapshot_now(cx).is_some())
            .expect("free");
        run(&t, view, "section.forward_sibling");
        assert_eq!(point(&t, view), before, "the old rows are still on screen");
        drop(hold);
        if drop_hold_before_snapshot {
            t.core
                .update(|cx| Redisplay::new().run(cx, Urgency::Background))
                .expect("free")
                .expect("the replacement shows");
            run(&t, view, "section.forward_sibling");
            assert_ne!(point(&t, view), before, "the rows on screen are the new ones");
        }
    }
}

fn item_keys(t: &TestCore, buf: BufferId) -> Vec<ned_base::ItemKey> {
    t.core
        .read(|r| {
            let b = r.editor().buffers.get(buf).expect("the buffer");
            b.items.iter().map(|(k, _, _)| k).collect()
        })
        .expect("free")
}

/// Replacing the list must span enough batches to switch buffers and return mid-stream.
fn long_list(ty: &'static str, heading: &'static str, other: &'static str) -> impl Fn(&mut SectionWriter) {
    move |w: &mut SectionWriter| {
        w.section("head", "", |w| {
            w.heading("Head: main", None);
        });
        w.section_with(SectionSpec::new(ty, "").related(other), |w| {
            w.heading(heading, None);
            for i in 0..12_000 {
                w.line(&format!("modified f{i:05}"), None);
            }
        });
        w.section("recent", "", |w| {
            w.heading("Recent commits", None);
        });
    }
}

/// The cursors coincide until the replacement finishes. Walking back clears only the primary
/// cursor's mark and goal.
#[test]
fn a_walk_back_during_a_stream_keeps_every_cursor_on_its_line() {
    for primary in [0, 1] {
        for with_marks in [true, false] {
            let t = TestCore::new();
            let (buf, other) = (special(&t, "status"), special(&t, "other"));
            let listing = |heading| SectionDoc::build(long_list("unstaged", heading, "staged"));
            common::update(&t, |cx| render_inline(cx, buf, listing("Unstaged changes"))).expect("before");
            let at = |line: &str| t.text(buf).find(line).expect("a line of the list");
            let cursor = |line, mark| Selection {
                head: at(line),
                mark: with_marks.then(|| at(mark)),
                goal: Some(Goal::Column(4)),
            };
            let cursors = [
                cursor("modified f03003", "modified f03010"),
                cursor("modified f07007", "modified f07010"),
            ];
            let view = point_at(&t, buf, "modified f03003");
            common::update(&t, |cx| {
                let sels = &mut cx.editor().views[view].sels;
                sels.set(0, cursors[0]);
                sels.add(cursors[1]);
                sels.set_primary(primary);
            });
            let patch = patch_to(&t, buf, listing("Unstaged changes (12000)"));
            let batches = common::update(&t, |cx| split_restoring(cx.editor(), buf, patch, 0..0));
            assert!(batches.len() > 4, "{} batches", batches.len());
            for (i, mut batch) in batches.into_iter().enumerate() {
                if i == 1 {
                    common::update(&t, |cx| ops::show(cx.editor(), view, other)).expect("the other buffer");
                }
                if i == 3 {
                    let shown = common::update(&t, |cx| history::back(cx.editor(), view));
                    assert_eq!(shown, Ok(buf));
                }
                common::update(&t, |cx| {
                    while apply_batch(cx, &mut batch) == ned_core::Progress::More {}
                });
            }
            let line = |p: Pos| {
                let text = t.text(buf);
                text[p..].lines().next().unwrap_or_default().to_owned()
            };
            let (now, kept) = common::update(&t, |cx| {
                let sels = &cx.editor().views[view].sels;
                (sels.as_slice().to_vec(), sels.primary_index())
            });
            let case = format!("primary {primary}, marks {with_marks}");
            assert_eq!(
                now.iter().map(|sel| line(sel.head)).collect::<Vec<_>>(),
                ["modified f03003", "modified f07007"],
                "{case}"
            );
            assert_eq!(kept, primary, "{case}");
            assert_eq!((now[primary].mark, now[primary].goal), (None, None), "{case}");
            assert_eq!(
                now[1 - primary].mark.map(line),
                with_marks.then(|| ["modified f03010", "modified f07010"][1 - primary].to_owned()),
                "{case}"
            );
        }
    }
}

#[derive(Clone, Debug)]
struct Owned {
    name: String,
    hidden: bool,
    keymap: bool,
    hunks: Vec<(String, Vec<String>)>,
}

struct Numbers(u64);

impl Numbers {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

fn owned(numbers: &mut Numbers, n: u64) -> Owned {
    let hunks = (0..numbers.below(4))
        .map(|h| {
            let lines = (0..numbers.below(4)).map(|l| format!("+{n} {h} {l}")).collect();
            (format!("@@ -{h} +{h} @@"), lines)
        })
        .collect();
    Owned {
        name: format!("f{n:05}.rs"),
        hidden: numbers.below(5) == 0,
        keymap: numbers.below(3) == 0,
        hunks,
    }
}

fn churn(files: &mut Vec<Owned>, numbers: &mut Numbers, next: &mut u64) {
    let mut out = Vec::with_capacity(files.len());
    for mut f in std::mem::take(files) {
        match numbers.below(30) {
            0..=2 => continue,
            3..=4 => f.hidden = !f.hidden,
            5..=7 => {
                if let Some((_, lines)) = f.hunks.first_mut() {
                    lines.push(format!("+changed {next}"));
                }
            }
            8 => f.hunks.clear(),
            9..=10 => {
                *next += 1;
                out.push(owned(numbers, *next));
            }
            _ => {}
        }
        out.push(f);
    }
    *files = out;
}

fn write_owned(w: &mut SectionWriter, files: &[Owned]) {
    w.line("Head: main", None);
    w.section("unstaged", "", |w| {
        w.heading(&format!("Unstaged changes ({})", files.len()), Some(FaceId(1)));
        for f in files {
            let mut spec = SectionSpec::new("file", &f.name).hidden(f.hidden);
            if f.keymap {
                spec = spec.keymap(KeymapId(0));
            }
            w.section_with(spec, |w| {
                w.heading(&format!("modified   {}", f.name), Some(FaceId(2)));
                for (header, lines) in &f.hunks {
                    w.section("hunk", header, |w| {
                        w.heading(header, Some(FaceId(3)));
                        for line in lines {
                            w.line(line, None);
                        }
                    });
                }
            });
        }
    });
}

fn stream_into(t: &TestCore, buf: BufferId, doc: SectionDoc) -> usize {
    let patch = patch_to(t, buf, doc);
    let mut calls = 0;
    for mut batch in split(buf, patch, 0..0) {
        t.core
            .update(|cx| {
                calls += 1;
                while apply_batch(cx, &mut batch) == ned_core::Progress::More {
                    calls += 1;
                }
            })
            .expect("free");
    }
    calls
}

fn fold_file(t: &TestCore, buf: BufferId, name: &str) {
    let Some(at) = t.text(buf).find(&format!("modified   {name}\n")) else {
        return;
    };
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let Some((item, section)) = ned_core::section::section_at(ed, buf, at) else {
                return;
            };
            visibility::set_hidden(ed, buf, item, !section.hidden).expect("a section");
        })
        .expect("free");
}

#[test]
fn large_keyed_renders_in_steps_leave_what_full_renders_leave() {
    let t = TestCore::new();
    let (streamed, inline) = (special(&t, "streamed"), special(&t, "inline"));
    let mut numbers = Numbers(7);
    let mut next = 1_200;
    let mut files: Vec<Owned> = (0..next).map(|n| owned(&mut numbers, n)).collect();
    for round in 0..4 {
        if round > 0 {
            churn(&mut files, &mut numbers, &mut next);
            for _ in 0..3 {
                let name = files[numbers.below(files.len() as u64) as usize].name.clone();
                fold_file(&t, streamed, &name);
                fold_file(&t, inline, &name);
            }
        }
        let doc = SectionDoc::build(|w| write_owned(w, &files));
        let calls = stream_into(&t, streamed, doc.clone());
        if round == 0 {
            assert!(calls > 4, "the first install takes steps: {calls} calls");
        }
        t.core
            .update(|cx| render_inline(cx, inline, doc.clone()))
            .expect("free")
            .expect("applies");
        let fresh = special(&t, &format!("fresh {round}"));
        t.core
            .update(|cx| render_inline(cx, fresh, doc))
            .expect("free")
            .expect("applies");
        let expected = state(&t.core, fresh);
        assert_eq!(state(&t.core, streamed), expected, "streamed, round {round}");
        assert_eq!(state(&t.core, inline), expected, "in one batch, round {round}");
    }
}

/// A section without a heading can be empty or start where its first child does.
#[derive(Clone, Debug)]
enum Part {
    Section {
        ty: &'static str,
        value: &'static str,
        hidden: bool,
        heading: Option<&'static str>,
        tag: Option<&'static str>,
        body: Vec<Part>,
    },
    Line(&'static str),
    Item(&'static str, &'static str),
}

fn part() -> impl Strategy<Value = Part> {
    let leaf = prop_oneof![
        prop::sample::select(vec!["x", "y", "z"]).prop_map(Part::Line),
        (
            prop::sample::select(vec!["x", "y", "i"]),
            prop::sample::select(vec!["t1", "t2"]),
        )
            .prop_map(|(text, tag)| Part::Item(text, tag)),
    ];
    leaf.prop_recursive(3, 24, 4, |inner| {
        (
            prop::sample::select(vec!["a", "b"]),
            prop::sample::select(vec!["1", "2", "3"]),
            any::<bool>(),
            prop::option::weighted(0.6, prop::sample::select(vec!["h", "k"])),
            prop::option::weighted(0.3, prop::sample::select(vec!["p", "q"])),
            prop::collection::vec(inner, 0..4),
        )
            .prop_map(|(ty, value, hidden, heading, tag, body)| Part::Section {
                ty,
                value,
                hidden,
                heading,
                tag,
                body,
            })
    })
}

fn parts() -> impl Strategy<Value = Vec<Part>> {
    prop::collection::vec(part(), 0..5)
}

/// Each pair gives the first section and how many to toggle together, wrapping at the end.
/// A batch models commands such as `\[git.section_level_1]`.
fn toggles() -> impl Strategy<Value = Vec<(usize, usize)>> {
    prop::collection::vec((0_usize..64, 1_usize..4), 0..4)
}

fn write_parts(w: &mut SectionWriter, parts: &[Part]) {
    for part in parts {
        match part {
            Part::Section {
                ty,
                value,
                hidden,
                heading,
                tag,
                body,
            } => {
                let mut spec = SectionSpec::new(ty, value).hidden(*hidden);
                if let Some(tag) = tag {
                    let target = Target::Url(Arc::from(format!("section {tag}")));
                    spec = spec.item(Item::new(ItemKind::Entry).with_target(target));
                }
                w.section_with(spec, |w| {
                    if let Some(heading) = heading {
                        w.heading(&format!("{ty}{value} {heading}"), Some(FaceId(1)));
                    }
                    write_parts(w, body);
                });
            }
            Part::Line(text) => {
                w.line(text, None);
            }
            Part::Item(text, tag) => {
                let item = Item::new(ItemKind::Entry).with_target(Target::Url(Arc::from(*tag)));
                w.item(text, Some(FaceId(2)), item);
            }
        }
    }
}

fn parts_doc(t: &TestCore, buf: BufferId, parts: &[Part]) -> SectionDoc {
    let vis = t
        .core
        .read(|r| visibility::snapshot(r.editor(), buf))
        .expect("free");
    SectionDoc::build_with(vis, |w| write_parts(w, parts))
}

fn apply_doc(t: &TestCore, buf: BufferId, doc: SectionDoc, streamed: bool) {
    if streamed {
        stream_into(t, buf, doc);
    } else {
        t.core
            .update(|cx| render_inline(cx, buf, doc))
            .expect("free")
            .expect("applies");
    }
}

fn toggle(t: &TestCore, buf: BufferId, toggles: &[(usize, usize)]) {
    for &(which, count) in toggles {
        t.core
            .update(|cx| {
                let ed = cx.editor();
                let Some(state) = ed.buffers.get(buf).and_then(|b| b.ext.get::<SectionState>()) else {
                    return;
                };
                let sections = state.table().len().saturating_sub(1);
                if sections == 0 {
                    return;
                }
                let changes: Vec<_> = (0..count)
                    .filter_map(|k| {
                        let n = 1 + u32::try_from((which + k) % sections).expect("few sections");
                        Some((state.item_of(n)?, !state.hidden(n)))
                    })
                    .collect();
                if let [(item, hidden)] = changes[..] {
                    visibility::set_hidden(ed, buf, item, hidden).expect("a section");
                } else {
                    visibility::set_hidden_many(ed, buf, &changes).expect("sections");
                }
            })
            .expect("free");
    }
}

/// An item as [`Shown`] compares it: its range, its kind, flags and target, and its parent's range.
type ShownItem = (Pos, Pos, String, Option<(Pos, Pos)>);

/// Sort items and decorations for comparison because equal ranges can arrive in either order.
#[derive(Debug, PartialEq)]
struct Shown {
    text: String,
    runs: Vec<(Range<Pos>, Option<FaceId>, Option<KeymapId>)>,
    items: Vec<ShownItem>,
    decorations: Vec<(Pos, Pos, String)>,
    sections: Option<Vec<Known>>,
    at_lines: Vec<Option<String>>,
    shared: usize,
}

fn shown(t: &TestCore, buf: BufferId) -> Shown {
    let State {
        text, runs, sections, ..
    } = state(&t.core, buf);
    t.core
        .read(|r| {
            let ed = r.editor();
            let b = ed.buffers.get(buf).expect("the buffer");
            let mut items: Vec<_> = b
                .items
                .iter()
                .map(|(_, r, i)| {
                    let parent = i.parent.and_then(|p| b.items.range(p)).map(|p| (p.start, p.end));
                    let target = match &i.target {
                        Some(Target::Url(url)) => url.to_string(),
                        _ => String::new(),
                    };
                    (
                        r.start,
                        r.end,
                        format!("{:?} {:?} {target}", i.kind, i.flags),
                        parent,
                    )
                })
                .collect();
            items.sort();
            let mut decorations: Vec<_> = b
                .decor()
                .query(0..text.len(), &DecorFilter::default())
                .map(|(r, _, d)| (r.start, r.end, format!("{:?}", d.kind)))
                .collect();
            decorations.sort();
            let starts = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1));
            let at_lines = starts
                .filter(|&p| p < text.len())
                .map(|p| {
                    ned_core::section::section_at(ed, buf, p)
                        .map(|(_, s)| format!("{} {:?} {}", s.ty, s.value, s.hidden))
                })
                .collect();
            let shared = b.ext.get::<SectionState>().map_or(0, |s| {
                let mut keys: Vec<_> = s
                    .table()
                    .iter()
                    .skip(1)
                    .filter_map(|(n, _)| s.item_of(n))
                    .collect();
                let all = keys.len();
                keys.sort();
                keys.dedup();
                all - keys.len()
            });
            Shown {
                text,
                runs,
                items,
                decorations,
                sections,
                at_lines,
                shared,
            }
        })
        .expect("free")
}

fn from_scratch(t: &TestCore, doc: SectionDoc) -> Shown {
    let fresh = special(t, "from scratch");
    apply_doc(t, fresh, doc, false);
    let shown = shown(t, fresh);
    t.core.update(|cx| cx.editor().kill_buffer(fresh)).expect("free");
    shown
}

#[test]
fn opening_a_loaded_section_and_a_deferred_one_removes_both_folds() {
    let t = TestCore::new();
    let buf = special(&t, "files");
    let files = || {
        let vis = t
            .core
            .read(|r| visibility::snapshot(r.editor(), buf))
            .expect("free");
        SectionDoc::build_with(vis, |w| {
            for path in ["a.txt", "b.txt"] {
                w.section_with(SectionSpec::new("file", path).hidden(true), |w| {
                    w.heading(path, None);
                    w.deferred(Arc::new(|w| {
                        w.line("+added", None);
                    }));
                });
            }
        })
    };
    apply_doc(&t, buf, files(), false);
    toggle(&t, buf, &[(0, 1)]);
    apply_doc(&t, buf, files(), false);
    // Closing the first section keeps its body in the buffer.
    toggle(&t, buf, &[(0, 1), (0, 2)]);
    let doc = files();
    apply_doc(&t, buf, doc.clone(), false);
    assert_eq!(shown(&t, buf), from_scratch(&t, doc));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// The third render takes its visibility snapshot between the two sets of folds.
    #[test]
    fn loosely_shaped_documents_render_keyed_as_from_scratch(
        a in parts(),
        b in parts(),
        c in parts(),
        again in any::<bool>(),
        seen in toggles(),
        unseen in toggles(),
        streamed in any::<bool>(),
    ) {
        let t = TestCore::new();
        let keyed = special(&t, "keyed");
        apply_doc(&t, keyed, parts_doc(&t, keyed, &a), false);
        let doc = parts_doc(&t, keyed, &b);
        apply_doc(&t, keyed, doc.clone(), streamed);
        prop_assert_eq!(shown(&t, keyed), from_scratch(&t, doc), "the second render");
        toggle(&t, keyed, &seen);
        let doc = parts_doc(&t, keyed, if again { &b } else { &c });
        toggle(&t, keyed, &unseen);
        apply_doc(&t, keyed, doc.clone(), !streamed);
        prop_assert_eq!(shown(&t, keyed), from_scratch(&t, doc), "the third render, after folds");
    }
}

fn sec(ty: &'static str, value: &'static str, heading: Option<&'static str>, body: Vec<Part>) -> Part {
    Part::Section {
        ty,
        value,
        hidden: false,
        heading,
        tag: None,
        body,
    }
}

#[test]
fn a_filter_that_empties_a_group_and_fills_it_again_keeps_one_item_per_section() {
    let group = |value: &'static str, entries: &[&'static str]| {
        let body = entries.iter().map(|&e| Part::Item(e, e)).collect();
        sec("group", value, None, body)
    };
    let all = [group("g1", &["x"]), group("g2", &["y"]), group("g3", &["z"])];
    let narrowed = [group("g1", &["x"]), group("g2", &[]), group("g3", &["z"])];
    let t = TestCore::new();
    let keyed = special(&t, "keyed");
    apply_doc(&t, keyed, parts_doc(&t, keyed, &all), false);
    let first = item_keys(&t, keyed);
    for parts in [&narrowed, &all] {
        let doc = parts_doc(&t, keyed, parts);
        apply_doc(&t, keyed, doc.clone(), false);
        assert_eq!(shown(&t, keyed), from_scratch(&t, doc));
    }
    let last = item_keys(&t, keyed);
    assert_eq!(
        (first[0], first[1], first[4], first[5]),
        (last[0], last[1], last[4], last[5]),
        "the kept groups keep their items and their entries'"
    );
}

/// The long deletion must split across chunks. Scattered deletions batch up to `CHUNK_EDITS`.
/// The stream must remove affected items before changing their text.
#[test]
fn a_render_that_removes_much_streams_in_pieces_and_ends_as_a_full_one() {
    let listing = |keep: &dyn Fn(usize) -> bool| -> Vec<KeyedBlock> {
        (0..4_000)
            .filter(|&i| keep(i))
            .map(|i| {
                let name = format!("file_{i:05}.txt");
                let mut block = KeyedBlock::new(&name, &format!("  -rw-r--r-- 1 me me  4096 Oct 19 {name}"));
                let start = block.text.len() - name.len();
                block.runs.push((
                    start..block.text.len(),
                    ned_text::SpanProps {
                        face: Some(FaceId(5)),
                        ..ned_text::SpanProps::default()
                    },
                ));
                block
            })
            .collect()
    };
    let t = TestCore::new();
    let (streamed, fresh) = (special(&t, "streamed"), special(&t, "fresh"));
    let doc = |keep: &dyn Fn(usize) -> bool| ned_core::section::keyed::keyed_doc(&listing(keep));
    stream_into(&t, streamed, doc(&|_| true));
    let keep = |i: usize| !(1_000..2_500).contains(&i) && !i.is_multiple_of(7);
    let patch = patch_to(&t, streamed, doc(&keep));
    assert!(patch.streams(), "{patch:?}");
    let calls = stream_into(&t, streamed, doc(&keep));
    assert!(calls > 10, "the removals take chunks of their own: {calls} calls");
    t.core
        .update(|cx| render_inline(cx, fresh, doc(&keep)))
        .expect("free")
        .expect("applies");
    assert_eq!(state(&t.core, streamed), state(&t.core, fresh));
}
