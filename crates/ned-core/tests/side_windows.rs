// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

mod view {
    use ned_base::{BufferId, ViewId};
    use ned_core::buffer::{BufferKind, BufferSpec};
    use ned_core::cx::Cx;
    use ned_core::editor::Editor;
    use ned_core::view::display_rule::{self, DisplayAction, DisplayParams, Fit, display_buffer};
    use ned_core::view::ops;
    use ned_core::view::side::{self as sides, Side};
    use ned_core::view::{Axis, tab};
    use ned_display::MetricsTable;
    use ned_text::Text;

    use super::common::{TestCore, frame, selected, update};

    fn metrics() -> MetricsTable {
        MetricsTable::fixed(8, 20, 15)
    }

    fn buffer(cx: &mut Cx<'_>, name: &str, lines: usize) -> BufferId {
        let text: String = (0..lines).map(|i| format!("line {i}\n")).collect();
        cx.editor()
            .create_buffer(BufferSpec::new(name, BufferKind::Special).with_text(Text::from(text.as_str())))
    }

    /// For left and right panels, `MaxRows` measures columns.
    fn panel(cx: &mut Cx<'_>, buf: BufferId, side: Side, cols: u16) -> ViewId {
        let action = DisplayAction::Side {
            side,
            slot: 0,
            size: Some(Fit::MaxRows(cols)),
        };
        let params = DisplayParams {
            no_other_window: true,
            ..DisplayParams::PLAIN
        };
        display_buffer(cx, buf, action, params).expect("a side window")
    }

    /// Measure the tree directly so the measurement itself never refits the panel.
    fn tree_cols(ed: &Editor, view: ViewId) -> u32 {
        let f = &ed.frames[frame(ed)];
        let area = f.areas(&metrics()).windows;
        f.tab()
            .expect("a tab")
            .root
            .layout(area)
            .into_iter()
            .find(|(v, _)| *v == view)
            .map_or(0, |(_, c)| c.cols)
    }

    mod side {
        use super::*;

        /// The tree's columns after `refits` fits, as `(left or right panel, main, right of main)`.
        fn after_refits(
            ed: &mut Editor,
            side: ViewId,
            a: ViewId,
            b: ViewId,
            refits: usize,
        ) -> Vec<(u32, u32, u32)> {
            let f = frame(ed);
            (0..refits)
                .map(|_| {
                    display_rule::refit_side(ed, f, &metrics());
                    (tree_cols(ed, side), tree_cols(ed, a), tree_cols(ed, b))
                })
                .collect()
        }

        #[test]
        fn main_windows_side_by_side_keep_their_shares_beside_a_side_window() {
            for (side, cols, halves) in [(Side::Left, 30, (25, 25)), (Side::Right, 20, (30, 30))] {
                let t = TestCore::new();
                update(&t, |cx| {
                    let main = selected(cx.editor());
                    let tree = buffer(cx, "tree", 5);
                    let view = panel(cx, tree, side, cols);
                    let right = ops::split(cx, main, Axis::Horizontal, true, None).expect("C-x 3");
                    let ed = cx.editor();
                    let seen = after_refits(ed, view, main, right, 6);
                    assert!(
                        seen.iter().all(|s| *s == (u32::from(cols), halves.0, halves.1)),
                        "C-x 3 beside a {side:?} panel halves the main area and redisplay keeps it: {seen:?}"
                    );
                    let other = ops::split(cx, right, Axis::Horizontal, true, None).expect("C-x 3");
                    let ed = cx.editor();
                    ops::balance(ed, frame(ed));
                    let seen = after_refits(ed, view, main, right, 4);
                    let third = (80 - u32::from(cols)) / 3;
                    assert!(
                        seen.iter().all(|s| s.0 == u32::from(cols)
                            && s.1.abs_diff(third) <= 1
                            && s.2.abs_diff(third) <= 1),
                        "balanced thirds stay: {seen:?}"
                    );
                    let ed = cx.editor();
                    ops::delete(ed, other).expect("C-x 0");
                    let seen = after_refits(ed, view, main, right, 4);
                    let first = (u32::from(cols), third, 80 - u32::from(cols) - third);
                    assert!(
                        seen.iter().all(|s| s.0 == first.0
                            && s.1.abs_diff(first.1) <= 1
                            && s.1 + s.2 == 80 - first.0),
                        "the deleted window's columns go to its neighbour and stay: {seen:?}"
                    );
                    assert!(seen.windows(2).all(|w| w[0] == w[1]), "no drift: {seen:?}");
                });
            }
        }

        #[test]
        fn moving_the_panel_column_is_one_undo_step_in_every_tab() {
            update(&TestCore::new(), |cx| {
                let tree = buffer(cx, "tree", 3);
                cx.editor()
                    .buffers
                    .get_mut(tree)
                    .expect("tree")
                    .ext
                    .insert(sides::Section::Files);
                panel(cx, tree, Side::Left, 24);
                let f = frame(cx.editor());
                let shown = selected(cx.editor());
                let b = cx.editor().views[shown].buffer;
                tab::new_tab(cx.editor(), f, None, b).expect("new tab");
                panel(cx, tree, Side::Left, 24);
                let ed = cx.editor();
                for index in [1, 0] {
                    tab::select_tab(ed, f, index).expect("a tab");
                    tab::history_back(ed, f).expect("undo");
                    tab::history_forward(ed, f).expect("redo");
                }
                sides::reposition(ed, sides::Position::Right, 24);
                for index in [0, 1] {
                    tab::select_tab(ed, f, index).expect("a tab");
                    let moved = sides::Section::Files.window(ed).expect("the panel");
                    assert_eq!(sides::side_of(ed, moved).expect("side window").side, Side::Right);
                    tab::history_back(ed, f).expect("undo the move");
                    let back = sides::Section::Files.window(ed).expect("still open");
                    assert_eq!(
                        sides::side_of(ed, back).expect("side window").side,
                        Side::Left,
                        "tab {index} undoes the move alone"
                    );
                }
            });
        }
    }

    mod quit {
        use super::*;

        fn opened_for(cx: &mut Cx<'_>, name: &str, kind: BufferKind) -> (BufferId, ViewId) {
            let b = cx
                .editor()
                .create_buffer(BufferSpec::new(name, kind).with_text(Text::from("a\nb\n")));
            let view = display_buffer(cx, b, DisplayAction::Below, DisplayParams::PLAIN).expect("shown");
            (b, view)
        }

        #[test]
        fn q_buries_a_hidden_buffer_with_unsaved_file_text() {
            let t = TestCore::new();
            let (draft, view) = update(&t, |cx| {
                let (draft, view) = opened_for(cx, "draft", BufferKind::File);
                let ed = cx.editor();
                ed.buffers.get_mut(draft).expect("the draft").file = Some(ned_core::files::FileBinding {
                    path: std::path::PathBuf::from("/tmp/draft.txt"),
                    ..ned_core::files::FileBinding::default()
                });
                (draft, view)
            });
            update(&t, |cx| {
                cx.edit(draft).expect("writable").insert(0, "x").expect("inside")
            });
            update(&t, |cx| {
                let ed = cx.editor();
                assert!(ed.buffers.get(draft).is_some_and(|b| b.modified()), "edited");
                ops::quit_window(cx, view, false).expect("q");
                assert!(
                    cx.editor().buffers.get(draft).is_some(),
                    "its unsaved text keeps it"
                );
            });
        }
    }
}
