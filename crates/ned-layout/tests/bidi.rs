// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use ned_base::{BufferId, Version};
use ned_display::{Advance, HitTarget};
use ned_layout::{Doc, LayoutParams, Paint, TopWins, ViewLayout, WrapMode};
use ned_text::{Goal, SelectionSet, Text};

fn built(text: &Text, point: usize) -> ned_layout::ViewRows {
    let doc = Doc::new(BufferId::default(), text, Version(1));
    let mut v = ViewLayout::new(LayoutParams {
        text_cols: 20,
        ..LayoutParams::default()
    });
    v.set_rows(4);
    let sels = SelectionSet::new(point);
    let mut merge = TopWins;
    v.build(&doc, &mut Paint::new(&sels, &mut merge))
}

#[test]
fn a_right_to_left_row_shows_its_characters_in_visual_order() {
    let text = Text::from("שלום abc\n");
    let rows = built(&text, 0);
    let row = &rows.rows[0];
    assert!(row.rtl);
    let shown: String = row.runs.iter().map(|run| row.run_text(run)).collect();
    assert_eq!(shown, "abc םולש", "visual order, left to right");
    // Eight cells end a cell short of the right edge (column 19 starts at 152 px): from 88 px on.
    let first = row.runs.first().map(|r| r.x);
    assert_eq!(first, Some(88));
    let cursor = rows.cursors[0];
    assert_eq!(cursor.x, 144, "point on ש, the rightmost cell");
    assert_eq!(row.map.target_at(90), HitTarget::Pos(9), "`a`");
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let mut v = ViewLayout::new(LayoutParams {
        text_cols: 20,
        ..LayoutParams::default()
    });
    for x in 0..160 {
        assert_eq!(v.hit(&doc, x, 0), row.map.target_at(x));
    }
    assert_eq!(row.map.target_at(145), HitTarget::Pos(0), "ש");
    assert_eq!(row.map.target_at(137), HitTarget::Pos(2), "ל, left of ש");
}

#[test]
fn the_rtl_end_cursor_and_the_hit_map_agree() {
    let text = Text::from("אבג");
    let rows = built(&text, text.len());
    let cursor = rows.cursors[0];
    let map = &rows.rows[0].map;
    for x in cursor.x..cursor.x + cursor.w {
        assert_eq!(map.target_at(x), HitTarget::Pos(text.len()));
    }
    assert_eq!(map.target_at(cursor.x + cursor.w), HitTarget::Pos(4));
    assert_eq!(map.target_at(159), HitTarget::Pos(0));
}

#[test]
fn the_only_spare_cell_is_on_the_left_of_an_rtl_row() {
    let text = Text::from("א".repeat(19).as_str());
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let mut v = ViewLayout::new(LayoutParams {
        text_cols: 20,
        ..LayoutParams::default()
    });
    let rows = built(&text, text.len());
    let cursor = rows.cursors[0];
    assert_eq!((cursor.x, cursor.w), (0, 8));
    assert_eq!(v.locate(&doc, text.len()).1, 0);
    assert_eq!(v.pos_at(&doc, 0, 0, 0), text.len());
    for (x, pos) in [(0, 38), (7, 38), (8, 36), (159, 0)] {
        assert_eq!(rows.rows[0].map.target_at(x), HitTarget::Pos(pos));
        assert_eq!(v.hit(&doc, x, 0), HitTarget::Pos(pos));
    }
}

#[test]
fn vertical_motion_keeps_the_drawn_column_in_both_directions() {
    let text = Text::from("שלום abc\nabcdefghijklmnopqrs\n");
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    for advance in [None, Advance::new(8.4)] {
        let mut v = ViewLayout::new(LayoutParams {
            text_cols: 20,
            advance,
            ..LayoutParams::default()
        });
        v.set_rows(3);
        // Motion must resolve visual columns before the first redisplay.
        for (pos, col) in [(0, 18), (2, 17), (6, 15), (8, 14), (9, 11), (11, 13), (12, 10)] {
            assert_eq!(v.locate(&doc, pos).1, col);
            assert_eq!(v.pos_at(&doc, 0, 0, col), pos);
            let down = v.move_visual(&doc, pos, None, 1);
            assert_eq!(down.goal, Goal::Visual { x_cells: col });
            assert_eq!(down.pos, text.line_range(1).start + col as usize);
            assert_eq!(v.move_visual(&doc, down.pos, Some(down.goal), -1).pos, pos);
        }
        assert_eq!(v.locate_logical(&doc, 0).1, 0);
        assert_eq!(v.move_visual(&doc, 13, Some(Goal::Column(0)), -1).pos, 0);
        assert_eq!(v.move_visual(&doc, 13, Some(Goal::Eol), -1).pos, 12);
        assert_eq!(v.visual_bounds(&doc, 0), (0, 12));
    }
}

#[test]
fn an_edit_that_changes_a_lines_direction_turns_its_row() {
    use ned_text::ChangeSet;
    let mut text = Text::from("abc\nxyz\n");
    let mut v = ViewLayout::new(LayoutParams {
        text_cols: 20,
        ..LayoutParams::default()
    });
    v.set_rows(4);
    let sels = SelectionSet::new(0);
    let mut merge = TopWins;
    for (version, edit, rtl) in [(1, None, false), (2, Some("שלום "), true)] {
        if let Some(s) = edit {
            let mut b = ChangeSet::builder(text.len());
            b.insert(0, s);
            b.build().apply(&mut text);
        }
        let doc = Doc::new(BufferId::default(), &text, Version(version));
        let rows = v.build(&doc, &mut Paint::new(&sels, &mut merge));
        assert_eq!(rows.rows[0].rtl, rtl, "version {version}");
        assert!(!rows.rows[1].rtl, "the other line keeps its direction");
    }
}

#[test]
fn a_long_lines_first_window_reads_its_direction_past_the_text_it_holds() {
    // The first strong character must fall beyond the cached window but within the 512-byte scan.
    let line = format!("{}שלום{}\n", "1".repeat(300), "x".repeat(70_000));
    let text = Text::from(line.as_str());
    let sels = SelectionSet::new(0);
    let mut merge = TopWins;
    for wrap in [WrapMode::Char, WrapMode::Word] {
        for cols in [3, 4] {
            let mut v = ViewLayout::new(LayoutParams {
                text_cols: cols,
                wrap,
                ..LayoutParams::default()
            });
            v.set_rows(4);
            let doc = Doc::new(BufferId::default(), &text, Version(1));
            let rows = v.build(&doc, &mut Paint::new(&sels, &mut merge));
            assert!(rows.rows[0].rtl, "{wrap:?} in {cols} columns");
        }
    }
}
