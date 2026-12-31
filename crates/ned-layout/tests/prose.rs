// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, NamespaceId, Pos, Version};
use ned_display::metrics::ProseMetrics;
use ned_display::{DisplayRow, HitTarget, RunFlags};
use ned_layout::{Doc, LayoutParams, Paint, SizeTable, StoreDecor, TopWins, ViewLayout, ViewRows, WrapMode};
use ned_text::{DecorKind, DecorScope, DecorStore, Decoration, Gravity, ProseStyle, SelectionSet, Text};

fn prose() -> Arc<ProseMetrics> {
    let advance = |style, c| {
        let base = match c {
            'i' | ' ' => 4.0,
            'm' => 12.0,
            _ => 7.0,
        };
        Some(if style == ProseStyle::Bold {
            base + 1.0
        } else {
            base
        })
    };
    Arc::new(ProseMetrics::measure(advance, []))
}

fn view(cols: u32, wrap: WrapMode) -> ViewLayout {
    let mut v = ViewLayout::new(LayoutParams {
        text_cols: cols,
        wrap,
        sizes: Arc::new(SizeTable {
            prose: Some(prose()),
            ..SizeTable::default()
        }),
        ..LayoutParams::default()
    });
    v.set_rows(6);
    v
}

fn store(decorations: Vec<(Range<Pos>, DecorKind)>) -> DecorStore {
    let mut store = DecorStore::new();
    for (range, kind) in decorations {
        store.add(
            NamespaceId(1),
            Decoration {
                range,
                kind,
                priority: 0,
                scope: DecorScope::Buffer,
                gravity: (Gravity::Left, Gravity::Right),
                evaporate: false,
                data: None,
            },
        );
    }
    store
}

fn prose_over(range: Range<Pos>, style: ProseStyle) -> (Range<Pos>, DecorKind) {
    let kind = DecorKind::Sized {
        face: FaceId(9),
        height_pct: 100,
        prose: Some(style),
    };
    (range, kind)
}

fn build(v: &mut ViewLayout, doc: &Doc<'_>, point: Pos) -> ViewRows {
    let sels = SelectionSet::new(point);
    let mut merge = TopWins;
    v.build(doc, &mut Paint::new(&sels, &mut merge))
}

fn runs(row: &DisplayRow) -> Vec<(&str, u32, u32, bool)> {
    row.runs
        .iter()
        .map(|run| {
            (
                row.run_text(run),
                run.x,
                run.w,
                run.flags.contains(RunFlags::PROSE),
            )
        })
        .collect()
}

#[test]
fn prose_runs_take_the_faces_advances_and_the_grid_keeps_its_columns() {
    let text = Text::from("mim im ab\n");
    let decorations = store(vec![prose_over(0..7, ProseStyle::Regular)]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(20, WrapMode::Char);
    let built = build(&mut v, &doc, 2);
    let row = &built.rows[0];
    // The final blank absorbs the gap from 52 to 56 px so `ab` starts on the grid.
    assert_eq!(runs(row), [("mim im ", 0, 56, true), ("ab", 56, 16, false)]);
    let cursor = built.cursors[0];
    assert_eq!((cursor.x, cursor.w), (16, 12), "the cursor covers the second `m`");
    let at = |x| row.map.target_at(x);
    assert_eq!(at(11), HitTarget::Pos(0), "the first `m` holds 0..12");
    assert_eq!(at(12), HitTarget::Pos(1), "the `i` holds 12..16");
    assert_eq!(at(15), HitTarget::Pos(1));
    assert_eq!(at(16), HitTarget::Pos(2));
    assert_eq!(at(52), HitTarget::Pos(6), "the last blank, to the column's edge");
    assert_eq!(at(56), HitTarget::Pos(7), "`a` on the grid after the prose");
    assert_eq!(at(64), HitTarget::Pos(8));
}

#[test]
fn a_prose_line_wraps_at_the_pixel_width_of_the_text_area() {
    use ProseStyle::{Bold, Regular};
    use WrapMode::{Char, Word};

    let cases = [
        (("mi\n", 2, Bold, 20, Char), vec![vec![("mi", 0, 18, true)]]),
        (
            ("mim im\n", 6, Regular, 4, Word),
            vec![vec![("mim ", 0, 32, true)], vec![("im", 0, 16, true)]],
        ),
        (
            ("mm m\n", 4, Regular, 4, Word),
            vec![vec![("mm ", 0, 28, true)], vec![("m", 0, 12, true)]],
        ),
        // On the second row the 20 px of `mi ` round up to the next grid column at 24 px.
        (
            ("maa mi ab\n", 7, Regular, 5, Word),
            vec![
                vec![("maa ", 0, 30, true)],
                vec![("mi ", 0, 24, true), ("ab", 24, 16, false)],
            ],
        ),
    ];
    for ((line, end, style, cols, wrap), expected) in cases {
        let text = Text::from(line);
        let decorations = store(vec![prose_over(0..end, style)]);
        let source = StoreDecor::doc(&decorations, None);
        let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
        let built = build(&mut view(cols, wrap), &doc, 0);
        let shown: Vec<_> = built
            .rows
            .iter()
            .take(expected.len())
            .map(|row| runs(row))
            .collect();
        assert_eq!(shown, expected, "{line:?}");
    }
}
