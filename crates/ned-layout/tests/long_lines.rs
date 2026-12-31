// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compare layout from checkpoints with breaking the whole line at once.
//! Lines over 64 KiB get a checkpoint every 64 rows.
//! Truncated views use 64-cell pseudo-rows for checkpointing.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use ned_base::{BufferId, Version};
use ned_layout::breaks::{LineLayout, break_rows};
use ned_layout::elements::{Elem, ElemKind, elements};
use ned_layout::{Doc, LayoutParams, Paint, ScrollPolicy, Top, TopWins, ViewLayout, WrapMode};
use ned_text::{Goal, SelectionSet, Text};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn long_line(bytes: usize, words: &[&str], seed: u64) -> String {
    let mut rng = Rng(seed);
    let mut line = String::new();
    while line.len() < bytes {
        line.push_str(words[rng.below(words.len())]);
        line.push(' ');
    }
    line
}

const PLAIN: &[&str] = &[
    "alpha",
    "beta",
    "gamma",
    "delta",
    "x",
    "yy",
    "a_much_longer_word_here",
];
const MIXED: &[&str] = &[
    "alpha",
    "日本語",
    "\tbeta",
    "e\u{301}x",
    "👍🏽",
    "gamma",
    "\u{1}",
    "zz",
];

fn view(cols: u32, rows: u32, wrap: WrapMode) -> ViewLayout {
    let mut v = ViewLayout::new(LayoutParams {
        text_cols: cols,
        wrap,
        ..LayoutParams::default()
    });
    v.set_rows(rows);
    v
}

fn reference(line: &str, cols: u32, wrap: WrapMode) -> (LineLayout, Vec<Elem>) {
    let mut elems = Vec::new();
    elements(line, &mut elems);
    let params = LayoutParams {
        text_cols: cols,
        wrap,
        ..LayoutParams::default()
    };
    (
        break_rows(&elems, &params, u32::try_from(line.len()).expect("short enough")),
        elems,
    )
}

fn reference_width(elem: &Elem, lx: u32) -> u32 {
    const TAB_WIDTH: u32 = 4;
    if elem.kind == ElemKind::Tab {
        TAB_WIDTH - lx % TAB_WIDTH
    } else {
        u32::from(elem.cells)
    }
}

fn rows_of(v: &mut ViewLayout, doc: &Doc<'_>) -> i64 {
    v.rows_between(doc, Top::at(1), Top::at(2), u32::MAX)
        .expect("line 1 comes before line 2")
}

fn check_wrapped(line: &str, cols: u32, wrap: WrapMode) {
    let text = Text::from(format!("before\n{line}\nafter\n").as_str());
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let start = text.line_range(1).start;
    let (expected, elems) = reference(line, cols, wrap);
    let mut v = view(cols, 30, wrap);
    // Rows found lazily: a row far down first, then the total.
    let far = u32::try_from(expected.rows.len() * 3 / 4).expect("rows");
    assert_eq!(
        v.pos_at(&doc, 1, far, 0),
        start + expected.rows[far as usize].start as usize,
        "row {far} of {cols} {wrap:?}"
    );
    assert_eq!(
        rows_of(&mut v, &doc),
        i64::try_from(expected.rows.len()).expect("rows")
    );
    let mut rng = Rng(u64::from(cols) * 7919);
    for _ in 0..200 {
        let sub = rng.below(expected.rows.len());
        let row = expected.rows[sub];
        let at = v.pos_at(&doc, 1, u32::try_from(sub).expect("rows"), 0);
        assert_eq!(at, start + row.start as usize, "row {sub} starts");
        let end = expected
            .rows
            .get(sub + 1)
            .map_or(elems.len(), |next| next.first_elem as usize);
        if end == row.first_elem as usize {
            continue;
        }
        let k = row.first_elem as usize + rng.below(end - row.first_elem as usize);
        let mut x = row.lead;
        let mut lx = u32::try_from(row.start_lx).expect("short enough") + x;
        for e in &elems[row.first_elem as usize..k] {
            let w = reference_width(e, lx);
            x += w.min(cols - x.min(cols));
            lx += w;
        }
        let pos = start + elems[k].start as usize;
        let (top, cells) = v.locate(&doc, pos);
        assert_eq!(
            (top.block, top.row),
            (1, u32::try_from(sub).expect("rows")),
            "row of {pos}"
        );
        assert_eq!(cells, x, "x of {pos} on row {sub}");
    }
}

#[test]
fn plain_and_mixed_lines_follow_the_general_path() {
    let plain = long_line(200_000, PLAIN, 1);
    let mixed = long_line(150_000, MIXED, 2);
    for (line, cols, wrap) in [
        (&plain, 57, WrapMode::Char),
        (&plain, 57, WrapMode::Word),
        (&plain, 233, WrapMode::Word),
        (&plain, 7, WrapMode::Char),
        (&mixed, 57, WrapMode::Char),
        (&mixed, 57, WrapMode::Word),
        (&mixed, 10, WrapMode::Word),
    ] {
        check_wrapped(line, cols, wrap);
    }
}

#[test]
fn a_counted_move_up_skips_intermediate_windows_of_plain_text() {
    let text = Text::from("x".repeat(80 * 6401).as_str());
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let mut v = view(80, 10, WrapMode::Char);
    // With both ends cached and the goal known, no row needs a read from the rope.
    v.pos_at(&doc, 0, 0, 0);
    let from = v.pos_at(&doc, 0, 6400, 0);
    let before = ned_text::bytes_read();
    let moved = v.move_visual(&doc, from, Some(Goal::Column(0)), -6400);
    assert_eq!((moved.pos, moved.moved), (0, -6400));
    assert_eq!(ned_text::bytes_read(), before);
}

#[test]
fn a_goal_inside_a_tab_across_a_checkpoint_finds_the_tab() {
    // The tab straddles the checkpoint at 64 × 64 = 4096 cells.
    let line = format!("{}\t{}", "x".repeat(4095), "x".repeat(65_536));
    let text = Text::from(line.as_str());
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let mut v = ViewLayout::new(LayoutParams {
        tab_width: 3,
        wrap: WrapMode::None,
        ..LayoutParams::default()
    });
    assert_eq!(v.pos_at(&doc, 0, 0, 4096), 4095);
    assert_eq!(v.pos_at(&doc, 0, 0, 4098), 4096);
}

#[test]
fn a_cursor_deep_in_a_truncated_long_line_is_drawn() {
    let line = long_line(100_000, MIXED, 7);
    let text = Text::from(format!("ab\n{line}\nend\n").as_str());
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let start = text.line_range(1).start;
    let (_, elems) = reference(&line, 40, WrapMode::None);
    let mut v = view(40, 3, WrapMode::None);
    let sels_at = |pos| SelectionSet::new(pos);
    let mut merge = TopWins;
    for k in [100, 5_000, 50_000, elems.len() - 3] {
        let e = elems[k];
        let pos = start + e.start as usize;
        let lx = elems[..k].iter().fold(0, |lx, e| lx + reference_width(e, lx));
        let (top, x) = v.locate(&doc, pos);
        assert_eq!((top, x), (Top::at(1), lx), "element {k}");
        assert_eq!(
            v.visual_bounds(&doc, pos),
            (start, start + line.len()),
            "element {k}"
        );
        v.ensure_visible(&doc, pos, ScrollPolicy::Recenter, 0);
        let hscroll = v.hscroll();
        let rows = v.build(&doc, &mut Paint::new(&sels_at(pos), &mut merge));
        let cursors: Vec<_> = rows.cursors.iter().map(|c| (c.row, c.x / 8)).collect();
        assert_eq!(cursors, [(1, lx - hscroll)], "element {k} drawn");
        v.ensure_visible(&doc, pos, ScrollPolicy::Recenter, 0);
        assert_eq!(v.hscroll(), hscroll, "element {k}: the view stays");
    }
}

#[test]
fn truncated_views_of_long_lines_cost_what_they_show() {
    let line = long_line(40_000, MIXED, 8);
    let s: String = (0..60).map(|i| format!("{i:02}{line}\n")).collect();
    let text = Text::from(s.as_str());
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let mut v = view(80, 56, WrapMode::None);
    let mut merge = TopWins;
    v.build(&doc, &mut Paint::new(&SelectionSet::new(0), &mut merge));
    let laid = v.lines_laid_out();
    assert!(v.cache_bytes() < 2 << 20, "{} bytes held", v.cache_bytes());
    let moved = text.line_range(3).start + 5;
    v.build(&doc, &mut Paint::new(&SelectionSet::new(moved), &mut merge));
    assert_eq!(v.lines_laid_out(), laid, "a warm build lays nothing out");
}

#[test]
fn shown_bytes_are_the_screen_of_a_long_line() {
    for words in [PLAIN, MIXED] {
        let line = long_line(4 << 20, words, 7);
        let text = Text::from(format!("before\n{line}\nafter\n").as_str());
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let start = text.line_range(1).start;
        let middle = text.floor_char_boundary(start + line.len() / 2);

        let mut v = view(80, 10, WrapMode::Char);
        v.ensure_visible(&doc, middle, ScrollPolicy::Recenter, 0);
        let top = v.top();
        let from = v.pos_at(&doc, 1, top.row, 0);
        let to = v.pos_at(&doc, 1, top.row + 10, 0);
        assert_eq!(v.shown_bytes(&doc), vec![from..to], "ten wrapped rows");
        assert!(to - from < 10 * 80 * 4, "{} bytes", to - from);

        let mut v = view(80, 3, WrapMode::None);
        let after = text.line_range(2).start;
        assert_eq!(
            v.shown_bytes(&doc),
            vec![0..v.pos_at(&doc, 1, 0, 80), after..text.len()],
            "the short lines whole, the long one's first columns"
        );
        v.set_hscroll(1000);
        assert_eq!(
            v.shown_bytes(&doc)[1],
            v.pos_at(&doc, 1, 0, 1000)..v.pos_at(&doc, 1, 0, 1080),
            "scrolled, the columns between the edges"
        );
    }
}
