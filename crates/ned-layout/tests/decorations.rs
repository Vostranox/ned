// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, NamespaceId, Pos, Version};
use ned_display::{FringeBitmap, HitTarget, RowKind, SizeMetrics, StyleId};
use ned_layout::{
    Chunk, Doc, Fillers, LayoutParams, LineNumbers, Paint, ScrollPolicy, SizeTable, StoreDecor, StyleMerge,
    Top, TopWins, ViewLayout, ViewRows, Whitespace, WhitespaceStyles, align,
};
use ned_text::{
    CursorRel, DecorKind, DecorScope, DecorStore, Decoration, EolStyle, FoldPlaceholder, FringeItem,
    FringeSide, Gravity, Placement, Reveal, SelectionSet, Side, StyledText, Text, VRow,
};

fn store(decorations: Vec<(Range<Pos>, DecorKind)>) -> DecorStore {
    let mut store = DecorStore::new();
    for (i, (range, kind)) in decorations.into_iter().enumerate() {
        store.add(
            NamespaceId(1),
            Decoration {
                range,
                kind,
                priority: i32::try_from(i).unwrap_or(0),
                scope: DecorScope::Buffer,
                gravity: (Gravity::Left, Gravity::Right),
                evaporate: false,
                data: None,
            },
        );
    }
    store
}

fn view(cols: u32, rows: u32) -> ViewLayout {
    let mut v = ViewLayout::new(LayoutParams {
        text_cols: cols,
        ..LayoutParams::default()
    });
    v.set_rows(rows);
    v
}

fn build(v: &mut ViewLayout, doc: &Doc<'_>, point: Pos) -> ViewRows {
    let sels = SelectionSet::new(point);
    let mut merge = TopWins;
    v.build(doc, &mut Paint::new(&sels, &mut merge))
}

fn inline(text: &str, side: Side, cursor: CursorRel) -> DecorKind {
    DecorKind::Inline {
        text: StyledText::plain(text, Some(FaceId(7))),
        side,
        cursor,
    }
}

#[test]
fn a_preedit_wraps_between_a_parameter_hint_and_ghost_text() {
    let text = Text::from("f()");
    let decorations = store(vec![
        (2..2, inline("x: ", Side::After, CursorRel::AfterText)),
        (2..2, inline("...", Side::After, CursorRel::BeforeText)),
        (2..2, inline("日本", Side::Before, CursorRel::Inside(3))),
    ]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(7, 2);
    let drawn = build(&mut v, &doc, 2);
    assert_eq!(screen(&v), ["f(x: 日", "本...)"]);
    assert_eq!(cursor_cells(&drawn), [(1, 0)]);
}

#[test]
fn a_long_inline_hint_ends_before_a_cluster_crossing_the_byte_limit() {
    let text = Text::from("!");
    let hint = format!("{}e\u{301}x", "a".repeat(65_534));
    let decorations = store(vec![(0..0, inline(&hint, Side::After, CursorRel::AfterText))]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(64, 2);
    let (last, x) = v.locate(&doc, 0);
    assert_eq!((last.row, x), (1023, 62));
    v.set_top(last);
    let drawn = build(&mut v, &doc, 0);
    assert_eq!(screen(&v)[0], format!("{}!", "a".repeat(62)));
    assert_eq!(cursor_cells(&drawn), [(0, 62)]);
}

#[test]
fn conceals_hide_bytes_and_heads_leave_them() {
    let text = Text::from("see [link](https://example.org) here\n");
    let url = 10..31;
    let decorations = store(vec![(
        url.clone(),
        DecorKind::Conceal {
            replacement: Some(StyledText::plain("↗", None)),
        },
    )]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(40, 2);
    build(&mut v, &doc, 0);
    assert_eq!(v.screen_text().lines().next(), Some("see [link]↗ here"));
    assert_eq!(
        v.locate(&doc, url.start + 5).1,
        10,
        "inside: drawn on the replacement"
    );
    assert_eq!(v.locate(&doc, url.end).1, 11);
    assert_eq!(v.hit(&doc, 10 * 8 + 2, 5), HitTarget::Pos(url.start));
    assert_eq!(v.adjust_head(&doc, 2, url.start + 3), url.start, "from before");
    assert_eq!(
        v.adjust_head(&doc, url.start, url.start + 1),
        url.end,
        "stepping in passes through"
    );
    assert_eq!(v.adjust_head(&doc, 35, url.end - 1), url.end, "from after");
}

const GRAPH_FACE: FaceId = FaceId(99);

#[test]
fn an_overlay_face_from_inside_a_cluster_keeps_every_letter_in_its_cell() {
    type Run<'a> = (&'a str, u32, u32, u16);
    // The overlay, its first face, the range it covers, its runs, and text after it with its x.
    type Case<'a> = (
        &'a str,
        FaceId,
        Range<Pos>,
        &'a [Run<'a>],
        Option<(&'a str, u32)>,
        &'a str,
    );
    let cases: [Case<'_>; 4] = [
        (
            "x\u{329}y",
            GRAPH_FACE,
            8..10,
            &[("x", 64, 8, 1), ("\u{329}", 72, 0, 0), ("y", 72, 8, 1)],
            None,
            "the graph stroke takes no cell, the y its own",
        ),
        (
            "x\u{329}y",
            FaceId(9),
            8..10,
            &[("x\u{329}", 64, 8, 1), ("y", 72, 8, 1)],
            None,
            "in ordinary text the same mark stays with the x",
        ),
        (
            "x\u{301}y",
            FaceId(9),
            8..10,
            &[("x\u{301}", 64, 8, 1), ("y", 72, 8, 1)],
            None,
            "the accent is drawn in the x's cell, the y in its own",
        ),
        (
            "x\u{329}",
            GRAPH_FACE,
            8..9,
            &[("x", 64, 8, 1), ("\u{329}", 72, 0, 0)],
            Some(("ere", 72)),
            "the mark's run takes no cell, the text after the overlay stays in place",
        ),
    ];
    for (overlay, first, range, expected, after, why) in cases {
        let text = Text::from("jump to here\n");
        let overlay = StyledText {
            text: Arc::from(overlay),
            faces: Arc::from([(0..1, first), (1..overlay.len() as u32, FaceId(7))]),
        };
        let decorations = store(vec![(range, DecorKind::Overlay { text: overlay })]);
        let source = StoreDecor::doc(&decorations, None);
        let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
        let mut v = view(40, 2);
        let rows = v.build(&doc, &mut Paint::new(&SelectionSet::new(0), &mut Tagged));
        let row = &rows.rows[0];
        let runs: Vec<Run<'_>> = row
            .runs
            .iter()
            .map(|r| (row.run_text(r), r.x, r.w, r.cells))
            .collect();
        assert!(
            runs.windows(expected.len()).any(|w| w == expected),
            "{why}: {runs:?}"
        );
        if let Some((start, at)) = after {
            assert!(
                runs.iter()
                    .any(|&(text, x, _, _)| text.starts_with(start) && x == at),
                "{why}: {runs:?}"
            );
        }
    }
}

struct Tagged;

impl StyleMerge for Tagged {
    fn merge(&mut self, under: StyleId, over: StyleId) -> StyleId {
        StyleId(under.0 * 100 + over.0)
    }

    fn is_graph(&self, style: StyleId) -> bool {
        style == StyleId(GRAPH_FACE.0)
    }
}

fn whitespace() -> Whitespace {
    Whitespace {
        styles: WhitespaceStyles {
            space: StyleId(1),
            tab: StyleId(2),
            trailing: StyleId(3),
            indentation: StyleId(4),
            space_before_tab: StyleId(5),
            space_after_tab: StyleId(6),
            empty: StyleId(7),
        },
        trailing_only: false,
        indent_tabs: false,
    }
}

#[test]
fn enlarged_hebrew_letters_keep_their_measured_width_and_one_hit_position() {
    let text = Text::from("אב");
    let decorations = store(vec![(
        0..4,
        DecorKind::Sized {
            face: FaceId(9),
            height_pct: 200,
            prose: None,
        },
    )]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(20, 2);
    let metrics = SizeMetrics {
        pct: 200,
        advance: 16,
        true_advance: None,
        ascent: 22,
        descent: 7,
        row_h: 29,
    };
    v.set_params(LayoutParams {
        sizes: Arc::new(SizeTable {
            classes: [metrics].into_iter().collect(),
            ..SizeTable::default()
        }),
        ..v.params().clone()
    });
    let rows = build(&mut v, &doc, 0);
    assert_eq!(rows.cursors[0].x, 136);
    for (x, pos) in [(121, 2), (133, 2), (137, 0), (149, 0)] {
        assert_eq!(rows.rows[0].map.target_at(x), HitTarget::Pos(pos));
        assert_eq!(v.hit(&doc, x, 0), HitTarget::Pos(pos));
    }
}

fn run_styles(rows: &ViewRows, row: usize) -> Vec<(String, u32, u32)> {
    let row = &rows.rows[row];
    row.runs
        .iter()
        .map(|r| (row.run_text(r).to_owned(), r.style.0, r.marks.0))
        .collect()
}

fn build_marked(v: &mut ViewLayout, doc: &Doc<'_>, point: Pos) -> ViewRows {
    let sels = SelectionSet::new(point);
    let mut merge = TopWins;
    v.build(doc, &mut Paint::new(&sels, &mut merge).whitespace(whitespace()))
}

#[test]
fn whitespace_marks_follow_point() {
    let text = Text::from("\n\n\nx foo  \n\n\n");
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let mut v = view(40, 8);
    let eol = text.line_range(3).end;
    let rows = build_marked(&mut v, &doc, eol);
    assert_eq!(
        run_styles(&rows, 3),
        [("x foo  ".to_owned(), 0, 1)],
        "point after the trailing blanks: plain spaces, whose marks the text's run draws"
    );
    // Reuse the view to catch stale paint after moving point.
    let rows = build_marked(&mut v, &doc, text.line_range(3).start);
    assert_eq!(
        run_styles(&rows, 3),
        [("x foo".to_owned(), 0, 1), ("··".to_owned(), 3, 0)],
        "point elsewhere: trailing blanks, a run of their own"
    );
    let empty = |rows: &ViewRows| -> Vec<usize> {
        (0..rows.rows.len())
            .filter(|&r| rows.rows[r].extend == Some(StyleId(7)))
            .collect()
    };
    assert_eq!(empty(&rows), [0, 1, 2, 4, 5], "point in the text: both runs");
    let rows = build_marked(&mut v, &doc, text.line_range(1).start);
    assert_eq!(
        empty(&rows),
        [0, 4, 5],
        "point on line 1: lines 1 and 2 stay plain"
    );
    let rows = build_marked(&mut v, &doc, text.line_range(4).start);
    assert_eq!(
        empty(&rows),
        [0, 1, 2, 5],
        "point on the first line after the text"
    );
    let rows = build_marked(&mut v, &doc, text.line_range(3).start);
    assert_eq!(empty(&rows), [0, 1, 2, 4, 5], "and back in the text");
}

fn numbered(n: usize) -> Text {
    let s: String = (0..n).map(|i| format!("line {i}\n")).collect();
    Text::from(s.as_str())
}

fn fold(text: &Text, first: u32, last: u32, dots: bool) -> (Range<Pos>, DecorKind) {
    let placeholder = if dots {
        FoldPlaceholder::Row(StyledText::plain("...", None))
    } else {
        FoldPlaceholder::None
    };
    (
        text.line_range(first).start..text.line_range(last).end,
        DecorKind::Fold {
            placeholder,
            reveal: Reveal::Never,
        },
    )
}

#[test]
fn folds_merge_and_scrolling_steps_over_them() {
    let text = numbered(30);
    // The overlap extends the fold to line 9 but keeps the placeholder from lines 2–6.
    let decorations = store(vec![
        fold(&text, 2, 6, true),
        fold(&text, 3, 4, false),
        fold(&text, 5, 9, false),
        fold(&text, 12, 20, false),
    ]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(20, 6);
    let span = v.fold_at(&doc, 7).expect("line 7 is hidden");
    assert_eq!((span.first, span.last, span.has_row()), (2, 9, true));
    let rows = build(&mut v, &doc, 0);
    let kinds: Vec<RowKind> = rows.rows.iter().map(|r| r.kind).collect();
    assert_eq!(
        kinds,
        [
            RowKind::Text { line: 0, sub: 0 },
            RowKind::Text { line: 1, sub: 0 },
            RowKind::Fold { first: 2, last: 9 },
            RowKind::Text { line: 10, sub: 0 },
            RowKind::Text { line: 11, sub: 0 },
            RowKind::Text { line: 21, sub: 0 },
        ],
        "a fold without a placeholder has no row"
    );
    assert_eq!(v.window_end(&doc), text.line_range(21).end);
    v.set_top(Top::at(15));
    build(&mut v, &doc, 0);
    assert_eq!(v.top(), Top::at(21));
    assert_eq!(v.move_top(&doc, Top::at(11), 1).0, Top::at(21));
    assert_eq!(v.move_top(&doc, Top::at(21), -2).0, Top::at(10));
    let stop = text.line_range(9).end;
    assert_eq!(v.visual_bounds(&doc, stop), (stop, stop));
    v.set_top(Top::default());
    build(&mut v, &doc, 0);
    assert_eq!(v.hit(&doc, 30, 2 * 20 + 3), HitTarget::Pos(stop));
}

#[test]
fn virtual_rows_wrap_count_and_answer_clicks() {
    let text = numbered(10);
    let rows: Arc<[VRow]> = [VRow {
        indent: 2,
        text: StyledText::plain("an annotation long enough to wrap", Some(FaceId(4))),
        face: None,
        extend: false,
    }]
    .into();
    let at = text.line_range(1).start;
    let decorations = store(vec![(
        at..at,
        DecorKind::VirtualLines {
            placement: Placement::Below,
            rows,
            wrap: true,
            embed: None,
        },
    )]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(16, 8);
    let shown = build(&mut v, &doc, 0);
    let kinds: Vec<_> = shown.rows.iter().take(5).map(|r| r.kind).collect();
    assert_eq!(
        kinds,
        [
            RowKind::Text { line: 0, sub: 0 },
            RowKind::Text { line: 1, sub: 0 },
            RowKind::Virtual {
                line: 1,
                idx: 1,
                decor_row: 0,
            },
            RowKind::Virtual {
                line: 1,
                idx: 2,
                decor_row: 1,
            },
            RowKind::Virtual {
                line: 1,
                idx: 3,
                decor_row: 2,
            },
        ],
        "2 + 33 cells wrap into 3 rows of 16"
    );
    let screen_text = v.screen_text();
    let screen: Vec<&str> = screen_text.lines().take(5).collect();
    assert_eq!(
        &screen[2..5],
        ["  an annotation", "long enough to w", "rap"],
        "by clusters"
    );
    let hit = v.hit(&doc, 8, 3 * 20 + 2);
    assert!(
        matches!(hit, HitTarget::Virtual { decor, anchor, .. }
            if anchor == text.line_range(1).end && decorations.get(decor).is_some()),
        "{hit:?}"
    );
    assert_eq!(v.rows_between(&doc, Top::at(1), Top::at(2), 10), Some(4));
    v.set_rows(3);
    assert_eq!(
        v.window_end(&doc),
        text.line_range(1).end,
        "a row below a line ends at its end"
    );
}

#[test]
fn fillers_align_the_sides_of_a_diff() {
    let a = Text::from("same\nold 1\nold 2\nsame\n");
    let b = Text::from("same\nnew\nsame\nadded\n");
    let chunks = ned_layout::chunks_from_hunks(&[(1..3, 1..2), (4..4, 3..4)], 5, 5);
    assert_eq!(chunks[1], Chunk::pair(1..3, 1..2));
    let fillers = align(&chunks, 2, |_, _| 1, |_, _| Vec::new());
    let (fa, fb): (&Fillers, &Fillers) = (&fillers[0], &fillers[1]);
    assert_eq!((fa.after(3), fb.after(1)), (1, 1));
    let doc_a = Doc::new(BufferId::default(), &a, Version(1)).fillers(fa);
    let doc_b = Doc::new(BufferId::default(), &b, Version(1)).fillers(fb);
    let (mut va, mut vb) = (view(20, 6), view(20, 6));
    let sels = SelectionSet::new(0);
    let mut merge = TopWins;
    let rows_a = va.build(&doc_a, &mut Paint::new(&sels, &mut merge).filler(StyleId(8)));
    let rows_b = vb.build(&doc_b, &mut Paint::new(&sels, &mut merge).filler(StyleId(8)));
    let names = |rows: &ViewRows| -> Vec<String> {
        rows.rows
            .iter()
            .map(|r| match r.kind {
                RowKind::Text { line, .. } => format!("L{line}"),
                RowKind::Filler { .. } => "f".to_owned(),
                _ => "-".to_owned(),
            })
            .collect()
    };
    assert_eq!(names(&rows_a), ["L0", "L1", "L2", "L3", "f", "L4"]);
    assert_eq!(names(&rows_b), ["L0", "L1", "f", "L2", "L3", "L4"]);
    assert_eq!(rows_b.rows[2].extend, Some(StyleId(8)), "the filler style");
    assert!(rows_b.rows[2].gutter.is_none());
    // Fillers count for synchronized scrolling but never take the cursor.
    assert_eq!(
        va.move_top(&doc_a, Top::at(0), 4).1,
        vb.move_top(&doc_b, Top::at(0), 4).1
    );
    assert_eq!(
        vb.move_visual(&doc_b, b.line_range(1).start, None, 1).pos,
        b.line_range(2).start
    );
}

fn screen(v: &ViewLayout) -> Vec<String> {
    v.screen_text().lines().map(str::to_owned).collect()
}

fn cursor_cells(rows: &ViewRows) -> Vec<(u32, u32)> {
    rows.cursors.iter().map(|c| (c.row, c.x / 8)).collect()
}

#[test]
fn decorations_at_the_end_of_an_unterminated_last_line_are_drawn() {
    let text = Text::from("x\nabc");
    let end = text.len();
    let rows: Arc<[VRow]> = [VRow {
        indent: 0,
        text: StyledText::plain("VLINE", None),
        face: None,
        extend: false,
    }]
    .into();
    let decorations = store(vec![
        (end..end, inline("GHOST", Side::After, CursorRel::BeforeText)),
        (
            end..end,
            DecorKind::Eol {
                text: StyledText::plain("EOLNOTE", None),
                style: EolStyle::Trailing { gap: 1 },
            },
        ),
        (
            end..end,
            DecorKind::VirtualLines {
                placement: Placement::Below,
                rows,
                wrap: false,
                embed: None,
            },
        ),
    ]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(40, 4);
    let built = build(&mut v, &doc, end);
    assert_eq!(screen(&v)[..3], ["x", "abcGHOST EOLNOTE", "VLINE"]);
    assert_eq!(cursor_cells(&built), [(1, 3)], "a cursor before the ghost text");
    let preedit = store(vec![(
        end..end,
        inline("日本", Side::After, CursorRel::Inside(3)),
    )]);
    let source = StoreDecor::doc(&preedit, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let built = build(&mut v, &doc, end);
    assert_eq!(screen(&v)[1], "abc日本");
    assert_eq!(cursor_cells(&built), [(1, 5)], "the preedit's cursor");
    let marks = store(vec![(
        end..end,
        DecorKind::Fringe {
            side: FringeSide::Left,
            item: FringeItem {
                bitmap: FringeBitmap::DoubleArrow,
                face: FaceId(3),
                priority: 300,
            },
        },
    )]);
    let paint_layer = StoreDecor::paint(&marks, None);
    let sels = SelectionSet::new(end);
    let mut merge = TopWins;
    let built = v.build(&doc, &mut Paint::new(&sels, &mut merge).decorations(&paint_layer));
    assert!(built.rows[1].fringe[0].is_some(), "the last line's mark");
}

#[test]
fn visual_motion_never_sticks_on_decoration_text() {
    let mut seed = 0x0bad_cafe_dead_beef_u64;
    let mut rnd = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed % n.max(1) as u64).expect("small")
    };
    let pieces = [
        "ab",
        "c ",
        " ",
        "日本",
        "e\u{301}",
        "\t",
        "word ",
        "\n",
        "\r\n",
        "long_identifier",
    ];
    for case in 0..400 {
        let s: String = (0..rnd(30)).map(|_| pieces[rnd(pieces.len())]).collect();
        let text = Text::from(s.as_str());
        let rope = text.rope();
        let boundary = |rnd: &mut dyn FnMut(usize) -> usize| rope.char_to_byte(rnd(rope.len_chars() + 1));
        let mut decorations = Vec::new();
        for _ in 0..rnd(5) {
            let (a, b) = (boundary(&mut rnd), boundary(&mut rnd));
            let (a, b) = (a.min(b), a.max(b));
            let cursor = [CursorRel::BeforeText, CursorRel::Inside(3), CursorRel::AfterText][rnd(3)];
            let (range, kind) = match rnd(3) {
                0 => (a..a, inline("a b c d e f g h i j k", Side::After, cursor)),
                1 => (
                    a..b,
                    DecorKind::Conceal {
                        replacement: Some(StyledText::plain("…replaced…", None)),
                    },
                ),
                _ => (
                    a..b,
                    DecorKind::Fold {
                        placeholder: FoldPlaceholder::Row(StyledText::plain("...", None)),
                        reveal: Reveal::Never,
                    },
                ),
            };
            decorations.push((range, kind));
        }
        let shown: Vec<_> = decorations
            .iter()
            .map(|(r, k): &(Range<Pos>, DecorKind)| {
                (r.clone(), format!("{k:?}").chars().take(60).collect::<String>())
            })
            .collect();
        let decorations = store(decorations);
        let source = StoreDecor::doc(&decorations, None);
        let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
        let cols = 4 + u32::try_from(rnd(20)).expect("small");
        let mut v = view(cols, 6);
        for n in [1, -1] {
            let start = if n > 0 { 0 } else { text.len() };
            let mut pos = v.adjust_head(&doc, start, start);
            let mut goal = None;
            for _ in 0..200 {
                let m = v.move_visual(&doc, pos, goal, n);
                if m.moved == 0 {
                    break;
                }
                let next = v.adjust_head(&doc, pos, m.pos);
                let (from, to) = (v.locate(&doc, pos).0, v.locate(&doc, next).0);
                assert_ne!(
                    (from.block, from.row),
                    (to.block, to.row),
                    "case {case} ({n}): {s:?} at {pos}, {cols} columns, {shown:?}"
                );
                (pos, goal) = (next, Some(m.goal));
            }
        }
    }
}

/// Folds can expose line numbers wider than `top + rows`.
#[test]
fn folds_that_widen_the_gutter_keep_the_cursor_on_screen() {
    let s: String = (0..200).map(|_| format!("{}\n", "x".repeat(57))).collect();
    let text = Text::from(s.as_str());
    let decorations = store(vec![fold(&text, 83, 95, true)]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(61, 10);
    v.set_numbers(LineNumbers::RELATIVE);
    v.set_top(Top::at(80));
    let head = text.line_range(98).start;
    for policy in [ScrollPolicy::Recenter, ScrollPolicy::Conservative] {
        v.ensure_visible(&doc, head, policy, 0);
        let gutter = v.gutter_cols();
        let built = build(&mut v, &doc, head);
        assert_eq!(built.cursors.len(), 1, "{policy:?}: the cursor is on screen");
        assert_eq!(
            built.gutter_cols, gutter,
            "{policy:?}: the build keeps the fitted gutter"
        );
    }
}

#[test]
fn taller_rows_keep_the_cursor_inside_the_pixels_of_the_view() {
    let text = numbered(30);
    let sized = (0..30)
        .map(|l| {
            let face = FaceId(9);
            (
                text.line_range(l),
                DecorKind::Sized {
                    face,
                    height_pct: 150,
                    prose: None,
                },
            )
        })
        .collect();
    let decorations = store(sized);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let metrics = SizeMetrics {
        pct: 150,
        advance: 12,
        true_advance: None,
        ascent: 22,
        descent: 7,
        row_h: 29,
    };
    let mut v = ViewLayout::new(LayoutParams {
        text_cols: 40,
        sizes: Arc::new(SizeTable {
            classes: [metrics].into_iter().collect(),
            ..SizeTable::default()
        }),
        ..LayoutParams::default()
    });
    v.set_rows(10);
    for line in [8, 20, 3] {
        let head = text.line_range(line).start;
        v.ensure_visible(&doc, head, ScrollPolicy::Recenter, 0);
        let built = build(&mut v, &doc, head);
        assert_eq!(built.cursors.len(), 1, "line {line}: the cursor's row is built");
        let row = built.cursors[0].row as usize;
        let bottom: u32 = built.rows[..=row].iter().map(|r| u32::from(r.height)).sum();
        assert!(bottom <= 200, "line {line}: wholly inside the body ({bottom} px)");
        let last = built.rows.iter().rev().find_map(|r| match r.kind {
            RowKind::Text { line, .. } => Some(line),
            _ => None,
        });
        assert_eq!(
            Some(v.window_end(&doc)),
            last.map(|l| text.line_range(l).end),
            "line {line}: the window ends with its last row"
        );
    }
}

#[test]
fn a_fold_starting_on_a_cr_lf_hides_its_line() {
    let text = Text::from("x\na\r\nb\r\nc\r\nd\r\n");
    let lf = text.line_range(1).end + 1;
    let end = text.line_range(3).end;
    let decorations = store(vec![(
        lf..end,
        DecorKind::Fold {
            placeholder: FoldPlaceholder::Row(StyledText::plain("...", None)),
            reveal: Reveal::Never,
        },
    )]);
    let source = StoreDecor::doc(&decorations, None);
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&source);
    let mut v = view(20, 6);
    for line in 1..=3 {
        let span = v.fold_at(&doc, line).map(|f| (f.first, f.last));
        assert_eq!(span, Some((1, 3)), "asked from line {line}");
    }
    let down = v.move_visual(&doc, 0, None, 1);
    assert_eq!(down.pos, end, "the placeholder's stop");
    let next = v.move_visual(&doc, down.pos, Some(down.goal), 1);
    assert_eq!(next.pos, text.line_range(4).start, "and past it");
}

#[test]
fn a_head_between_cr_and_lf_is_drawn() {
    let text = Text::from("ab\r\ncd\r\n");
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let mut v = view(20, 3);
    for head in [3, 7] {
        let built = build(&mut v, &doc, head);
        assert_eq!(built.cursors.len(), 1, "head {head}");
        assert_eq!(built.cursors[0].row, u32::from(head == 7));
    }
}
