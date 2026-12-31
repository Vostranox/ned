// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, NamespaceId, Payload, Pos, Version};
use ned_display::{HitTarget, RowKind, StyleId};
use ned_layout::{
    Doc, LayoutParams, Paint, PaintStyles, RowPaint, RowSpot, Spot, StoreDecor, StyleMerge, Top, TopWins,
    ViewLayout, ViewRows,
};
use ned_text::{
    CursorRows, DecorKind, DecorScope, DecorStore, Decoration, Goal, Gravity, Placement, RegionState,
    Selection, SelectionSet, StyledText, Text, VRow,
};

fn payload(lines: Range<u32>) -> Payload {
    Arc::new(CursorRows {
        source: BufferId::default(),
        lines,
        tab: 4,
        refusal: Arc::from("read-only"),
        label: Arc::from("old"),
    })
}

fn rows_at(at: Pos, placement: Placement, texts: &[&str], data: Option<Payload>) -> Decoration {
    let rows: Vec<VRow> = texts
        .iter()
        .map(|t| VRow {
            indent: 0,
            text: StyledText::plain(t, None),
            face: Some(FaceId(5)),
            extend: true,
        })
        .collect();
    Decoration {
        range: at..at,
        kind: DecorKind::VirtualLines {
            placement,
            rows: Arc::from(rows),
            wrap: false,
            embed: None,
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data,
    }
}

fn store(decorations: Vec<Decoration>) -> DecorStore {
    let mut store = DecorStore::new();
    for d in decorations {
        store.add(NamespaceId(1), d);
    }
    store
}

fn view(rows: u32) -> ViewLayout {
    let mut v = ViewLayout::new(LayoutParams {
        text_cols: 20,
        ..LayoutParams::default()
    });
    v.set_rows(rows);
    v
}

fn row(line: u32, row: u32, col: u32) -> Spot {
    Spot::Row(RowSpot { line, row, col })
}

fn moved(v: &mut ViewLayout, doc: &Doc<'_>, from: Spot, n: i32) -> Option<(Spot, i32)> {
    v.move_rows(doc, from, None, n).map(|m| (m.spot, m.moved))
}

const TEXT: &str = "one\ntwo\nthree\n";

#[test]
fn vertical_motion_steps_through_cursor_rows_in_display_order() {
    let text = Text::from(TEXT);
    let two = text.line_range(1).start;
    let decorations = store(vec![rows_at(
        two,
        Placement::Above,
        &["old a", "old b"],
        Some(payload(1..3)),
    )]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(10);
    assert_eq!(
        moved(&mut v, &doc, Spot::Pos(2), 1),
        Some((row(1, 0, 2), 1)),
        "into the first, column kept"
    );
    assert_eq!(moved(&mut v, &doc, row(1, 0, 2), 1), Some((row(1, 1, 2), 1)));
    assert_eq!(
        moved(&mut v, &doc, row(1, 1, 2), 1),
        Some((Spot::Pos(two + 2), 1)),
        "out to the new line"
    );
    assert_eq!(
        moved(&mut v, &doc, Spot::Pos(two + 2), -1),
        Some((row(1, 1, 2), -1)),
        "back in from below"
    );
    assert_eq!(
        moved(&mut v, &doc, row(1, 0, 4), -1),
        Some((Spot::Pos(3), -1)),
        "out above, at the end"
    );
    assert_eq!(
        moved(&mut v, &doc, Spot::Pos(0), 3),
        Some((Spot::Pos(two), 3)),
        "a count goes through"
    );
    assert_eq!(
        moved(&mut v, &doc, Spot::Pos(two), 1),
        None,
        "no cursor row on the way: ordinary motion"
    );
    let wide = v.move_rows(&doc, Spot::Pos(two + 3), Some(Goal::Visual { x_cells: 9 }), -1);
    assert_eq!(
        wide.map(|m| m.spot),
        Some(row(1, 1, 5)),
        "a goal past the row's text: its end"
    );
    assert_eq!(
        v.cursor_row(&doc, 1, 1)
            .map(|r| (r.index, r.count, r.above, r.text.to_string())),
        Some((1, 2, true, "old b".to_owned()))
    );
    assert!(v.cursor_row(&doc, 1, 2).is_none(), "the line's own row");
    assert_eq!(v.first_cursor_row(&doc, 1), Some(0));
}

#[test]
fn a_click_on_a_cursor_row_names_the_cell_under_the_pointer() {
    let text = Text::from(TEXT);
    let two = text.line_range(1).start;
    let decorations = store(vec![rows_at(
        two,
        Placement::Above,
        &["old a"],
        Some(payload(1..2)),
    )]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(10);
    let sels = SelectionSet::new(0);
    let shown = v.build(&doc, &mut Paint::new(&sels, &mut TopWins));
    let cell_w = LayoutParams::default().cell_w;
    let cell_h = LayoutParams::default().cell_h;
    let at = |v: &mut ViewLayout, x| v.hit(&doc, x, cell_h + 1);
    assert!(matches!(
        at(&mut v, 3 * cell_w + 1),
        HitTarget::Virtual { idx: 0, col: 3, .. }
    ));
    assert!(
        matches!(at(&mut v, 15 * cell_w), HitTarget::Virtual { col: 15, .. }),
        "past the text"
    );
    assert!(matches!(
        shown.rows[1].map.target_at(2 * cell_w),
        HitTarget::Virtual { col: 2, .. }
    ));
}

#[test]
fn a_click_below_many_wraps_keeps_the_full_block_row_with_or_without_a_region() {
    let text = Text::from("x".repeat(20 * 65_535).as_str());
    let decorations = store(vec![rows_at(
        0,
        Placement::Below,
        &["first", "second"],
        Some(payload(1..3)),
    )]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(1);
    let second = RowSpot {
        line: 0,
        row: 65_536,
        col: 3,
    };
    v.set_top(second.top());
    let hit = v.hit(&doc, 0, 0);
    assert!(matches!(hit, HitTarget::Virtual { idx: 65_536, .. }));

    let mut sels = SelectionSet::new(text.len());
    sels.set_region(RegionState::Active);
    let rows = RowPaint {
        cursor: Some(second),
        region: Some((row(0, 65_535, 0), Spot::Row(second))),
    };
    let styles = PaintStyles {
        region: Some(StyleId(9)),
        ..PaintStyles::default()
    };
    let shown = v.build(
        &doc,
        &mut Paint::new(&sels, &mut TopWins).styles(styles).rows(rows),
    );
    assert_eq!(cell_styles(&shown, 0)[0], StyleId(9));
    assert_eq!(shown.rows[0].map.target_at(0), hit);
}

struct Tagged;

impl StyleMerge for Tagged {
    fn merge(&mut self, under: StyleId, over: StyleId) -> StyleId {
        StyleId(under.0 * 100 + over.0)
    }
}

fn cell_styles(shown: &ViewRows, index: usize) -> Vec<StyleId> {
    let row = &shown.rows[index];
    row.runs
        .iter()
        .flat_map(|r| std::iter::repeat_n(r.style, usize::from(r.cells)))
        .collect()
}

#[test]
fn the_cursor_and_the_region_draw_on_cursor_rows() {
    let text = Text::from(TEXT);
    let two = text.line_range(1).start;
    let decorations = store(vec![rows_at(
        two,
        Placement::Above,
        &["old a", "old b"],
        Some(payload(1..3)),
    )]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(10);
    let mut sels = SelectionSet::new(two);
    sels.set(
        0,
        Selection {
            head: two,
            mark: Some(1),
            goal: None,
        },
    );
    sels.set_region(RegionState::Active);
    let spot = RowSpot {
        line: 1,
        row: 1,
        col: 3,
    };
    let styles = PaintStyles {
        region: Some(StyleId(9)),
        cursor: StyleId(8),
        ..PaintStyles::default()
    };
    let rows = RowPaint {
        cursor: Some(spot),
        region: Some((Spot::Pos(1), Spot::Row(spot))),
    };
    let mut merge = Tagged;
    let shown = v.build(&doc, &mut Paint::new(&sels, &mut merge).styles(styles).rows(rows));
    let cell_w = LayoutParams::default().cell_w;
    let kinds: Vec<_> = shown.rows.iter().take(4).map(|r| r.kind).collect();
    assert_eq!(
        kinds,
        [
            RowKind::Text { line: 0, sub: 0 },
            RowKind::Virtual {
                line: 1,
                idx: 0,
                decor_row: 0,
            },
            RowKind::Virtual {
                line: 1,
                idx: 1,
                decor_row: 1,
            },
            RowKind::Text { line: 1, sub: 0 },
        ]
    );
    let primary: Vec<_> = shown.cursors.iter().map(|c| (c.row, c.x, c.primary)).collect();
    assert_eq!(
        primary,
        [(2, 3 * cell_w, true)],
        "on the old row, not at the head"
    );
    let row_face = StyleId(5);
    let region = StyleId(row_face.0 * 100 + 9);
    assert_eq!(cell_styles(&shown, 1), vec![region; 5], "the first old row whole");
    assert_eq!(shown.rows[1].extend, Some(region), "and past its end");
    assert_eq!(
        cell_styles(&shown, 2),
        [region, region, region, row_face, row_face],
        "up to the cursor"
    );
    assert_eq!(shown.rows[2].extend, Some(row_face));
    assert_eq!(v.top(), Top::at(0));
}
