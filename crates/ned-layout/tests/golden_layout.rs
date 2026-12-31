// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Layout oracles from Emacs 32.0.50, configured as in `tests/data/oracles/layout/PROVENANCE.toml`.
//!
//! The probe windows: 8 × 20 px cells, 8 px fringes, a 1 px divider on windows with a right neighbour,
//! relative line numbers with the current line absolute.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::env;
use std::fs;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use ned_base::{BufferId, ColumnUnit, FaceId, NamespaceId, Pos, Version};
use ned_display::{Advance, HitTarget, RowKind, SizeMetrics};
use ned_layout::{
    Doc, LayoutParams, LineNumbers, Paint, RecenterAt, ScrollPolicy, SizeTable, StoreDecor, Top, TopWins,
    ViewLayout, ViewRows, Whitespace, WrapMode,
};
use ned_text::{
    CursorRel, DecorKind, DecorScope, DecorStore, Decoration, EolStyle, FoldPlaceholder, Goal, Gravity,
    Placement, Reveal, SelectionSet, Side, StyledText, Text, VRow,
};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn oracle(name: &str) -> String {
    let path = repo().join("tests/data/oracles/layout").join(name);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read the oracle {}: {e}", path.display()))
}

fn field<'a>(line: &'a str, key: &str) -> &'a str {
    let at = line
        .find(&format!(" {key}="))
        .unwrap_or_else(|| panic!("no {key}= in {line}"));
    let rest = &line[at + key.len() + 2..];
    rest.split(' ').next().unwrap_or_default()
}

fn number(line: &str, key: &str) -> u32 {
    field(line, key)
        .parse()
        .unwrap_or_else(|_| panic!("{key} in {line}"))
}

/// Point and line are 1-based. Point counts characters and x counts pixels.
struct Pt {
    point: usize,
    line: u32,
    x: u32,
    start_line: u32,
}

fn pt(dump: &str, id: &str) -> Pt {
    let prefix = format!("PT {id} ");
    let line = dump
        .lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no step {id}"));
    let posn = &line[line.find("posn=(").map_or(0, |i| i + 6)..];
    let mut xy = posn.split([' ', '.', ')']).filter(|s| !s.is_empty());
    Pt {
        point: number(line, "point") as usize,
        line: number(line, "line"),
        x: xy.next().and_then(|v| v.parse().ok()).unwrap_or(0),
        start_line: number(line, "start-line"),
    }
}

fn starts(dump: &str, tag: &str) -> Vec<usize> {
    let line = dump
        .lines()
        .find(|l| l.starts_with(&format!("LINE {tag} ")))
        .unwrap_or_else(|| panic!("no line {tag}"));
    parse_starts(line)
}

fn parse_starts(line: &str) -> Vec<usize> {
    let list = &line[line.find("starts=(").map_or(0, |i| i + 8)..];
    list[..list.find(')').unwrap_or(list.len())]
        .split(' ')
        .filter_map(|s| s.parse().ok())
        .collect()
}

/// (character index, x in pixels, y in pixels) from a `LINE` record.
fn xy(dump: &str, tag: &str) -> Vec<(usize, u32, u32)> {
    let mut lines = dump
        .lines()
        .skip_while(|l| !l.starts_with(&format!("LINE {tag} ")));
    lines.next();
    let record = lines.next().unwrap_or_default().trim();
    let samples: Vec<_> = record
        .strip_prefix("XY ")
        .unwrap_or_default()
        .split(' ')
        .filter_map(|item| {
            let (i, at) = item.split_once(':')?;
            let (x, y) = at.split_once('/')?;
            Some((i.parse().ok()?, x.parse().ok()?, y.parse().ok()?))
        })
        .collect();
    assert!(!samples.is_empty(), "missing XY samples for {tag}");
    samples
}

/// Subtract the fringes and divider, then Emacs's extra cell before the gutter digits.
fn body_cols(total: u32, divider: bool) -> u32 {
    (total * 8 - 16 - u32::from(divider)) / 8 - 1
}

fn view(total_cols: u32, divider: bool, rows: u32, wrap: WrapMode) -> ViewLayout {
    let mut v = ViewLayout::new(LayoutParams {
        text_cols: body_cols(total_cols, divider),
        wrap,
        ..LayoutParams::default()
    });
    v.set_rows(rows);
    v.set_numbers(LineNumbers::RELATIVE);
    v
}

fn doc_of(text: &Text) -> Doc<'_> {
    Doc::new(BufferId::default(), text, Version(1))
}

fn build(v: &mut ViewLayout, doc: &Doc<'_>, point: Pos) -> ViewRows {
    let sels = SelectionSet::new(point);
    let mut merge = TopWins;
    v.build(doc, &mut Paint::new(&sels, &mut merge))
}

fn byte_of(text: &Text, point: usize) -> Pos {
    text.rope().char_to_byte(point - 1)
}

fn char_starts(v: &mut ViewLayout, text: &Text, line: u32) -> Vec<usize> {
    let doc = doc_of(text);
    let rows = if line + 1 < doc.lines() {
        v.rows_between(&doc, Top::at(line), Top::at(line + 1), 10_000)
            .expect("a few rows")
    } else {
        i64::from(v.move_top(&doc, Top::at(line), 10_000).0.row) + 1
    };
    let first = text.rope().byte_to_char(text.line_range(line).start);
    (0..u32::try_from(rows).expect("a few rows"))
        .map(|sub| text.rope().byte_to_char(v.pos_at(&doc, line, sub, 0)) - first)
        .collect()
}

fn assert_screen(name: &str, actual: &str) {
    let path = repo().join("tests/vectors/layout").join(format!("{name}.txt"));
    if env::var_os("NED_BLESS").is_some() {
        fs::create_dir_all(path.parent().expect("the golden directory"))
            .expect("create the golden directory");
        fs::write(&path, actual).expect("write the golden");
        return;
    }
    let expected = fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("missing golden {} (NED_BLESS=1 writes it)", path.display()));
    assert_eq!(actual, expected, "screen of {name} (NED_BLESS=1 rewrites it)");
}

fn scene_a() -> Text {
    let tw = 57;
    let mut t = String::new();
    t += &"A".repeat(tw);
    t += "\n";
    t += &"B".repeat(tw + 1);
    t += "\n";
    t += &"C".repeat(2 * tw + 5);
    t += "\n";
    t += &format!("{}日本EEEEE\n", "D".repeat(tw - 1));
    t += &format!("{}\tGGGGG\n", "F".repeat(tw - 2));
    t += "a\tbb\tccc\tdddd\te\n";
    t += "e\u{301}e\u{301} n\u{303} 👍🏽 👩\u{200d}💻 日本語 x\n";
    t += "    indented    words  with   spaces   \n";
    t += &format!("{}👍III\n", "H".repeat(tw - 1));
    t += &format!("{}\n", "x\u{301}".repeat(tw + 2));
    t += "abc\tdef\n";
    t += &format!("{}\tK\n", "J".repeat(tw - 1));
    t += "last line no newline";
    Text::from(t.as_str())
}

#[test]
fn scene_a_char_wrap() {
    let dump = oracle("dump1.txt");
    let text = scene_a();
    let mut v = view(64, true, 56, WrapMode::Char);
    let rows = build(&mut v, &doc_of(&text), 0);
    assert_eq!(v.text_cols(), 57, "Emacs window-max-chars-per-line");
    for line in 0..13 {
        let emacs = starts(&dump, &format!("A-L{}", line + 1));
        let ned = char_starts(&mut v, &text, line);
        match line {
            // A 2-cell glyph never uses the 7 px slack. Emacs fits the 14 px 日 at cell 56.
            3 => assert_eq!((ned, emacs), (vec![0, 56], vec![0, 57])),
            // whitespace-mode's » widens Emacs' 1-cell TAB to 5 cells, so Emacs splits it.
            4 => assert_eq!((ned, emacs), (vec![0, 57], vec![0, 56])),
            _ => assert_eq!(ned, emacs, "row starts of line {}", line + 1),
        }
    }
    let row = |i: usize| &rows.rows[i];
    let bitmap = |i: usize, side: usize| row(i).fringe[side].map(|m| m.bitmap);
    let shapes = ned_layout::params::WrapMarks::SHAPES;
    assert_eq!(
        (bitmap(0, 0), bitmap(0, 1)),
        (None, None),
        "57 cells exactly: one row, no arrow"
    );
    assert_eq!((bitmap(1, 0), bitmap(1, 1)), (None, Some(shapes.wrap_end)));
    assert_eq!((bitmap(2, 0), bitmap(2, 1)), (Some(shapes.wrap_start), None));
    assert!(
        row(1).gutter.is_some() && row(2).gutter.is_none(),
        "continuation rows are not numbered"
    );
    assert_eq!(
        row(0).gutter.as_ref().map(|g| &*g.text),
        Some("1"),
        "the current line is absolute"
    );
    assert_eq!(row(1).gutter.as_ref().map(|g| &*g.text), Some("1"));
    assert_screen("scene_a_char_wrap", &v.screen_text());
}

#[test]
fn scene_b_word_wrap() {
    let dump = oracle("dump1.txt");
    let tw = 57;
    let mut t = String::new();
    t += "Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt ut labore et dolore magna aliqua. Ut enim ad minim veniam, quis nostrud exercitation.\n";
    t += &format!("{} next words here\n", "W".repeat(tw));
    t += &format!("{} next\n", "V".repeat(tw - 1));
    t += &format!("{}  next\n", "U".repeat(tw - 1));
    t += &format!("{} abcdef ghi\n", "T".repeat(tw - 3));
    t += &format!("{} tail words\n", "X".repeat(tw + 10));
    t += &format!("{}\n", "日本語".repeat(30));
    t += &format!("word\tword\tword {} zz\n", "Y".repeat(tw - 15));
    t += "short\n";
    t += &format!("{}日本 after\n", "S".repeat(tw - 1));
    let text = Text::from(t.as_str());
    let mut v = view(64, true, 56, WrapMode::Word);
    let rows = build(&mut v, &doc_of(&text), 0);
    for line in 0..10 {
        let emacs = starts(&dump, &format!("B-L{}", line + 1));
        let ned = char_starts(&mut v, &text, line);
        match line {
            // CJK at 2 cells, 28 per 57-cell row (Emacs 33 at 14 px).
            6 => assert_eq!((ned, emacs), (vec![0, 28, 56, 84], vec![0, 33, 66])),
            // No glyph in the slack.
            9 => assert_eq!((ned, emacs), (vec![0, 56], vec![0, 57])),
            _ => assert_eq!(ned, emacs, "row starts of line {}", line + 1),
        }
    }
    assert!(
        rows.rows.iter().all(|r| r.fringe == [None, None]),
        "visual-line-mode: no fringe indicators"
    );
}

fn numbers_text(n: usize) -> Text {
    let s: String = (1..=n).map(|i| format!("line {i}\n")).collect();
    Text::from(s.as_str())
}

#[test]
fn line_number_width() {
    let dump = oracle("dump1.txt");
    let text = numbers_text(1200);
    let doc = doc_of(&text);
    let mut v = view(240, false, 56, WrapMode::Char);
    let mut checked = 0;
    for record in dump.lines().filter(|l| l.starts_with("D target=")) {
        let (target, start, width) = (
            number(record, "target"),
            number(record, "start-line"),
            number(record, "lnum-width"),
        );
        let point = text.line_range(target - 1).start;
        v.recenter(&doc, point, RecenterAt::Middle, 0);
        assert_eq!(v.top().block + 1, start, "window start for line {target}");
        let rows = build(&mut v, &doc, point);
        // Emacs sizes the gutter to the window. ned uses the whole file to keep the width stable.
        assert!(width <= 4, "Emacs's digits with line {start} on top: {width}");
        assert_eq!(
            rows.gutter_cols, 5,
            "1200 lines: four digits and a blank, line {start} on top"
        );
        checked += 1;
    }
    assert_eq!(checked, 10, "every measured window start");
    let eob = text.len();
    v.recenter(&doc, eob, RecenterAt::Row(-3), 0);
    let rows = build(&mut v, &doc, eob);
    let last = rows
        .rows
        .iter()
        .rev()
        .find(|r| matches!(r.kind, ned_display::RowKind::Text { .. }));
    let last = last.expect("text rows");
    assert_eq!(last.kind, ned_display::RowKind::Text { line: 1200, sub: 0 });
    assert!(last.gutter.is_none());
    assert_eq!(rows.cursors[0].row, 53, "(recenter -3): point on row H - 3");
    assert_screen("line_number_width_eob", &v.screen_text());
}

fn motion_text() -> Text {
    let digits = "0123456789".repeat(10);
    Text::from(format!("{digits}\nshort\n\tx\tyz\nab日本語cd\n{digits}\nend\n").as_str())
}

enum Op {
    Goto(u32, u32),
    Vertical(i32),
    End,
    Begin,
}

#[test]
fn motion_line_move_visual() {
    let dump = oracle("dump2.txt");
    let text = motion_text();
    let doc = doc_of(&text);
    let mut v = view(64, true, 56, WrapMode::Char);
    let steps: &[(Op, Option<&str>)] = &[
        (Op::Goto(0, 30), Some("M0")),
        (Op::Vertical(1), Some("M1")),
        (Op::Vertical(1), Some("M2")),
        (Op::Vertical(1), Some("M3")),
        (Op::Vertical(1), Some("M4")),
        (Op::Vertical(1), Some("M5")),
        (Op::Vertical(1), Some("M6")),
        (Op::Goto(4, 6), Some("M7")),
        (Op::Vertical(-1), Some("M8")),
        (Op::Vertical(-1), Some("M9")),
        (Op::Vertical(-1), Some("M10")),
        (Op::Goto(4, 5), Some("M11")),
        (Op::Vertical(-1), Some("M12")),
        (Op::Vertical(-1), Some("M13")),
        (Op::Goto(4, 3), Some("M14")),
        (Op::Vertical(-1), Some("M15")),
        (Op::Vertical(-1), Some("M16")),
        (Op::Goto(0, 20), None),
        (Op::End, Some("M17")),
        (Op::End, Some("M18")),
        (Op::Begin, Some("M19")),
        (Op::Goto(0, 70), None),
        (Op::Begin, Some("M20")),
        (Op::End, Some("M21")),
        (Op::Goto(0, 56), Some("M22")),
        (Op::Vertical(1), Some("M23")),
        (Op::Goto(0, 57), Some("M24")),
    ];
    let mut pos = 0;
    let mut goal: Option<Goal> = None;
    for (op, id) in steps {
        match op {
            Op::Goto(line, col) => {
                pos = text.from_line_col(*line, *col, ColumnUnit::Display { tab: 4 });
                goal = None;
            }
            Op::Vertical(n) => {
                let moved = v.move_visual(&doc, pos, goal, *n);
                (pos, goal) = (moved.pos, Some(moved.goal));
            }
            Op::End => pos = v.visual_bounds(&doc, pos).1,
            Op::Begin => pos = v.visual_bounds(&doc, pos).0,
        }
        let Some(id) = id else { continue };
        let emacs = pt(&dump, id);
        let want = byte_of(&text, emacs.point);
        if *id == "M17" {
            // Emacs ends a wrapped row at the next row's first character. Resume the probe there.
            assert_eq!((pos, want), (56, 57));
            pos = want;
            continue;
        }
        assert_eq!(
            pos, want,
            "{id}: Emacs point {} (line {})",
            emacs.point, emacs.line
        );
        let line = text.line_range(emacs.line - 1);
        let plain = text
            .slice(line)
            .to_string()
            .bytes()
            .all(|b| b.is_ascii_graphic() || b == b' ');
        if plain {
            // The probe's line numbers take 32 px.
            assert_eq!(v.locate(&doc, pos).1 * 8 + 32, emacs.x, "{id}: x");
        }
    }
}

#[test]
fn hit_testing_round_trip() {
    let text = motion_text();
    let doc = doc_of(&text);
    let mut v = view(64, true, 56, WrapMode::Char);
    build(&mut v, &doc, 0);
    assert_eq!(v.hit(&doc, 10 * 8 + 3, 5), HitTarget::Pos(10));
    assert_eq!(v.hit(&doc, 1, 25), HitTarget::Pos(57));
    assert_eq!(v.hit(&doc, 50 * 8, 25), HitTarget::Pos(100));
    // The CJK line (row 4): inside 本 (cells 4–5) → the byte of 本.
    let l4 = text.line_range(3).start;
    assert_eq!(
        v.hit(&doc, 5 * 8 + 2, 4 * 20 + 5),
        HitTarget::Pos(l4 + "ab日".len())
    );
    assert_eq!(
        v.hit(&doc, 0, 55 * 20),
        HitTarget::Pos(text.len()),
        "past the end of the text"
    );
    let shown = &v.shown()[4];
    assert_eq!(shown.map.target_at(5 * 8 + 2), HitTarget::Pos(l4 + "ab日".len()));
    let dump = oracle("dump1.txt");
    let scene = scene_a();
    let scene_doc = doc_of(&scene);
    let mut a = view(64, true, 56, WrapMode::Char);
    build(&mut a, &scene_doc, 0);
    for (tag, line) in [("A-L1", 0), ("A-L2", 1), ("A-L3", 2), ("A-L13", 12)] {
        let start = scene.line_range(line).start;
        for (i, x, y) in xy(&dump, tag) {
            let hit = a.hit(&scene_doc, x - 32 + 1, y + 1);
            assert_eq!(hit, HitTarget::Pos(start + i), "{tag} char {i} at ({x}, {y})");
        }
    }
}

#[test]
fn scrolling_recenter_and_policies() {
    let dump = oracle("dump2.txt");
    let text = numbers_text(1200);
    let doc = doc_of(&text);
    let line = |n: u32| text.line_range(n - 1).start;
    let top_line = |v: &ViewLayout| v.top().block + 1;
    let expect = |v: &ViewLayout, id: &str| assert_eq!(top_line(v), pt(&dump, id).start_line, "{id}");
    let mut v = view(240, false, 56, WrapMode::Char);
    let h = i64::from(v.rows());
    v.recenter(&doc, line(200), RecenterAt::Middle, 0);
    expect(&v, "S1");
    for (id, at) in [
        ("S2", RecenterAt::Middle),
        ("S3", RecenterAt::Top),
        ("S4", RecenterAt::Bottom),
        ("S5", RecenterAt::Middle),
    ] {
        v.recenter(&doc, line(200), at, 0);
        expect(&v, id);
    }
    v.ensure_visible(&doc, line(227), ScrollPolicy::Recenter, 0);
    expect(&v, "S6");
    v.ensure_visible(&doc, line(228), ScrollPolicy::Recenter, 0);
    expect(&v, "S7");
    v.ensure_visible(&doc, line(200), ScrollPolicy::Recenter, 0);
    expect(&v, "S8");
    v.ensure_visible(&doc, line(199), ScrollPolicy::Recenter, 0);
    expect(&v, "S9");
    // In ASCII the probe's 1-based point minus one is a byte offset.
    let point = |id: &str| pt(&dump, id).point - 1;
    let down = v.half_page(&doc, line(199), true);
    expect(&v, "S10");
    assert_eq!(down, point("S10"), "S10 point");
    let up = v.half_page(&doc, down, false);
    expect(&v, "S11");
    assert_eq!(up, point("S11"), "S11 point");
    v.recenter(&doc, text.len(), RecenterAt::Row(-3), 0);
    expect(&v, "S12");
    v.set_top(Top::default());
    expect(&v, "S13");
    let page = v.scroll_page(&doc, 0, true);
    assert_eq!((page.moved, page.at_edge), (h - 2, false));
    expect(&v, "S14");
    assert_eq!(page.pos, point("S14"), "S14 point");
    let back = v.scroll_page(&doc, page.pos, false);
    assert_eq!(back.moved, -(h - 2));
    expect(&v, "S15");
    assert_eq!(back.pos, point("S15"), "S15 point");
    for (id, rows) in [("S16", 25), ("S17", 26)] {
        let mut small = view(240, false, rows, WrapMode::Char);
        small.recenter(&doc, line(200), RecenterAt::Middle, 0);
        expect(&small, id);
    }
    // The Emacs probe sets `scroll-conservatively` to 101 for compilation buffers (S18–S20).
    let comp = numbers_text(400);
    let comp_doc = doc_of(&comp);
    let comp_line = |n: u32| comp.line_range(n - 1).start;
    let mut c = view(240, false, 56, WrapMode::Char);
    c.recenter(&comp_doc, comp_line(101), RecenterAt::Middle, 0);
    c.ensure_visible(&comp_doc, comp_line(128), ScrollPolicy::Conservative, 0);
    expect(&c, "S18");
    c.ensure_visible(&comp_doc, comp_line(129), ScrollPolicy::Conservative, 0);
    expect(&c, "S19");
    c.ensure_visible(&comp_doc, comp_line(144), ScrollPolicy::Conservative, 0);
    expect(&c, "S20");
}

#[test]
fn hscroll_follows_the_cursor_in_truncated_views() {
    let dump = oracle("dump2.txt");
    let text = Text::from(format!("{}\nshort\n", "abcdefghij".repeat(20)).as_str());
    let doc = doc_of(&text);
    // The probe's `truncate-partial-width-windows` setting truncates windows under 50 columns.
    let mut v = view(45, true, 56, WrapMode::None);
    assert_eq!(v.text_cols(), 38);
    for (id, col) in [("H2", 70), ("H3", 71), ("H4", 120), ("H5", 100), ("H6", 5)] {
        v.ensure_visible(&doc, col, ScrollPolicy::Recenter, 0);
        let emacs = dump
            .lines()
            .find(|l| l.starts_with(&format!("{id} hscroll=")))
            .map(|l| number(l, "hscroll"))
            .expect("hscroll record");
        // Allow for Emacs recentering in pixels while ned centers on whole cells.
        assert!(
            v.hscroll().abs_diff(emacs) <= 3,
            "{id}: ned {} Emacs {emacs}",
            v.hscroll()
        );
    }
}

fn store_of(decorations: Vec<(Range<Pos>, DecorKind)>) -> DecorStore {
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

fn fold(text: &Text, first: u32, last: u32, dots: bool) -> (Range<Pos>, DecorKind) {
    let placeholder = if dots {
        FoldPlaceholder::Row(StyledText::plain("...", None))
    } else {
        FoldPlaceholder::None
    };
    let range = text.line_range(first).start..text.line_range(last).end;
    let kind = DecorKind::Fold {
        placeholder,
        reveal: Reveal::Never,
    };
    (range, kind)
}

fn virtual_lines(
    text: &Text,
    line: u32,
    placement: Placement,
    rows: &[&str],
    wrap: bool,
) -> (Range<Pos>, DecorKind) {
    let at = text.line_range(line).start;
    let rows: Arc<[VRow]> = rows
        .iter()
        .map(|r| VRow {
            indent: 0,
            text: StyledText::plain(r, Some(FaceId(9))),
            face: None,
            extend: false,
        })
        .collect();
    let kind = DecorKind::VirtualLines {
        placement,
        rows,
        wrap,
        embed: None,
    };
    (at..at, kind)
}

fn row_names(rows: &ViewRows, take: usize) -> String {
    rows.rows
        .iter()
        .take(take)
        .map(|r| match r.kind {
            RowKind::Text { line, .. } => format!("L{}", line + 1),
            RowKind::Fold { first, .. } => format!("...{}", first + 1),
            RowKind::Virtual { .. } => "v".to_owned(),
            _ => "-".to_owned(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn numbers_of(rows: &ViewRows, take: usize) -> String {
    rows.rows
        .iter()
        .take(take)
        .map(|r| r.gutter.as_ref().map_or(String::new(), |g| g.text.to_string()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn line_texts(n: usize) -> Text {
    let s: String = (1..=n).map(|i| format!("line {i} text\n")).collect();
    Text::from(s.as_str())
}

#[test]
fn folds_mc_hide_unmatched_lines() {
    let dump = oracle("dump4.txt");
    let s: String = (1..=40)
        .map(|i| {
            if [8, 20, 21, 33].contains(&i) {
                format!("match line {i}\n")
            } else {
                format!("line {i} text\n")
            }
        })
        .collect();
    let text = Text::from(s.as_str());
    // Cursors on lines 8, 20, 21 and 33 with two lines of context: the rest is hidden behind `...` rows.
    let store = store_of(vec![
        fold(&text, 0, 4, true),
        fold(&text, 10, 16, true),
        fold(&text, 23, 29, true),
        fold(&text, 35, 40, true),
    ]);
    let source = StoreDecor::doc(&store, None);
    let doc = doc_of(&text).decorations(&source);
    let mut v = view(240, false, 56, WrapMode::Char);
    let point = text.line_range(7).start;
    let rows = build(&mut v, &doc, point);
    let emacs: Vec<String> = dump
        .lines()
        .find(|l| l.starts_with("MCROWS "))
        .expect("MCROWS record")
        .split(' ')
        .skip(1)
        .filter_map(|item| item.split_once(':').map(|(_, line)| line.to_owned()))
        .collect();
    // Emacs names a `...` row by the line it starts in, the first hidden one.
    let ned: Vec<String> = row_names(&rows, emacs.len())
        .split(' ')
        .map(|r| r.replace("...", "L"))
        .collect();
    assert_eq!(ned, emacs, "rows of the mc-hide scene");
    assert_eq!(
        row_names(&rows, 20),
        "...1 L6 L7 L8 L9 L10 ...11 L18 L19 L20 L21 L22 L23 ...24 L31 L32 L33 L34 L35 ...36"
    );
    // At the window start Emacs numbers a placeholder by the last hidden line. ned uses the first.
    assert_eq!(
        numbers_of(&rows, 20),
        "7 2 1 8 1 2 3 10 11 12 13 14 15 16 23 24 25 26 27 28"
    );
    let moved = v.move_visual(&doc, text.line_range(9).start, None, 1);
    assert_eq!(moved.pos, text.line_range(16).end);
    assert_screen("folds_mc_hide", &v.screen_text());
}

#[test]
fn virtual_lines_and_numbers() {
    let dump = oracle("dump3.txt");
    let text = line_texts(40);
    let eol = |line: u32| text.line_range(line).end;
    let store = store_of(vec![
        virtual_lines(
            &text,
            5,
            Placement::Below,
            &["├─ First message", "└─ Second message"],
            true,
        ),
        (
            eol(8)..eol(8),
            DecorKind::Eol {
                text: StyledText::plain("Eol message here (+1)", Some(FaceId(10))),
                style: EolStyle::Trailing { gap: 3 },
            },
        ),
        virtual_lines(
            &text,
            13,
            Placement::Above,
            &[
                "Diff with HEAD",
                "-old line",
                "+new line",
                "(q)Quit  (p)Previous  (n)Next",
            ],
            false,
        ),
        virtual_lines(
            &text,
            19,
            Placement::Above,
            &["Research Bot         2026-10-14 09:56 Initial commit"],
            false,
        ),
        (
            eol(24)..eol(24),
            DecorKind::Inline {
                text: StyledText::plain("_completion_suffix", Some(FaceId(11))),
                side: Side::After,
                cursor: CursorRel::BeforeText,
            },
        ),
    ]);
    let source = StoreDecor::doc(&store, None);
    let doc = doc_of(&text).decorations(&source);
    let mut v = view(64, true, 56, WrapMode::Char);
    let point = text.line_range(4).start;
    let rows = build(&mut v, &doc, point);
    assert_eq!(
        row_names(&rows, 24),
        "L1 L2 L3 L4 L5 L6 v v L7 L8 L9 L10 L11 L12 L13 v v v v L14 L15 L16 L17 L18"
    );
    // ned keeps line 14's number on the text. Emacs gives it to the first row of the peek.
    let numbers: Vec<String> = numbers_of(&rows, 24).split(' ').map(str::to_owned).collect();
    assert_eq!((numbers[6].as_str(), numbers[8].as_str()), ("", "2"));
    assert_eq!((numbers[15].as_str(), numbers[19].as_str()), ("", "9"));
    // The `eol` annotation starts 3 cells after the 11 cells of line 9 (one for the cursor).
    let annotated = &rows.rows[10];
    let last = annotated.runs.last().expect("the annotation");
    assert_eq!(
        (last.x, annotated.run_text(last)),
        ((11 + 3) * 8, "Eol message here (+1)")
    );
    // Emacs loses the goal column on the annotated line (V4) and across the peek (V5).
    let bol = |line: u32| text.line_range(line - 1).start;
    let step = |v: &mut ViewLayout, pos: Pos, goal: Option<Goal>, n: i32| {
        let moved = v.move_visual(&doc, pos, goal, n);
        (moved.pos, Some(moved.goal))
    };
    let (p, g) = step(&mut v, bol(5) + 3, None, 1);
    assert_eq!(p, byte_of(&text, pt(&dump, "V2").point), "V2");
    let (p, g) = step(&mut v, p, g, 1);
    assert_eq!(p, byte_of(&text, pt(&dump, "V3").point), "V3");
    let (p, _) = step(&mut v, p, g, -1);
    assert_eq!(
        (p, byte_of(&text, pt(&dump, "V4").point)),
        (bol(6) + 3, eol(5)),
        "V4"
    );
    let (p, g) = step(&mut v, bol(13) + 3, None, 1);
    assert_eq!(
        (p, byte_of(&text, pt(&dump, "V5").point)),
        (bol(14) + 3, bol(14)),
        "V5"
    );
    let (p, _) = step(&mut v, p, g, 1);
    assert_eq!(p, byte_of(&text, pt(&dump, "V6").point), "V6");
    let ghost = eol(24);
    v.ensure_visible(&doc, ghost, ScrollPolicy::Recenter, 0);
    let shown = build(&mut v, &doc, ghost);
    assert_eq!(shown.cursors[0].x, 12 * 8, "V8: on the ghost text's first cell");
    assert_screen("virtual_lines", &v.screen_text());
}

#[test]
fn folds_motion_and_point_adjustment() {
    let dump = oracle("dump3.txt");
    let text = line_texts(40);
    let store = store_of(vec![fold(&text, 4, 11, true), fold(&text, 19, 24, false)]);
    let source = StoreDecor::doc(&store, None);
    let doc = doc_of(&text).decorations(&source);
    let mut v = view(64, true, 56, WrapMode::Char);
    let start = byte_of(&text, pt(&dump, "I1").point);
    let rows = build(&mut v, &doc, start);
    let record = dump.lines().find(|l| l.starts_with("ROWS I1 ")).expect("ROWS I1");
    let emacs: Vec<String> = record
        .split(' ')
        .skip(2)
        .filter_map(|item| item.rsplit_once('@').map(|(_, line)| line.to_owned()))
        .filter(|line| line != "L20")
        .collect();
    // Emacs keeps the newline after a plain invisible range visible (an empty row at L20).
    // ned hides whole lines.
    let ned: Vec<String> = row_names(&rows, emacs.len())
        .split(' ')
        // Emacs labels the placeholder by its first hidden line (`L5`).
        .map(|r| r.replace("...", "L"))
        .collect();
    assert_eq!(ned, emacs, "rows of the invisible-text scene");
    let mut pos = start;
    let mut goal = None;
    for (id, n) in [("I2", 1), ("I3", 1), ("I4", 1), ("I5", -2)] {
        let moved = v.move_visual(&doc, pos, goal, n);
        (pos, goal) = (moved.pos, Some(moved.goal));
        assert_eq!(pos, byte_of(&text, pt(&dump, id).point), "{id}");
    }
    let placeholder = v.locate(&doc, text.line_range(11).end);
    assert_eq!(
        (placeholder.1 * 8 + 32, pt(&dump, "I3").x),
        (56, 56),
        "I3: the cursor after `...`"
    );
    // A jump into a fold lands on its placeholder or, without one, back on the side it came from.
    let bol = |line: u32| text.line_range(line - 1).start;
    let eol = |line: u32| text.line_range(line - 1).end;
    assert_eq!(v.adjust_head(&doc, bol(4), bol(8) + 3), eol(12), "I6");
    assert_eq!(byte_of(&text, pt(&dump, "I6").point), bol(5));
    assert_eq!(v.adjust_head(&doc, bol(30), bol(22) + 3), bol(26), "I7");
    assert_eq!(byte_of(&text, pt(&dump, "I7").point), eol(25));
    assert_eq!(v.adjust_head(&doc, bol(18), bol(22) + 3), eol(19), "I8");
    assert_eq!(byte_of(&text, pt(&dump, "I8").point), bol(20));
    // A single step from the boundary must cross the fold or the cursor gets stuck.
    assert_eq!(v.adjust_head(&doc, eol(19), bol(20)), bol(26));
    assert_eq!(v.adjust_head(&doc, eol(12), eol(12) - 1), eol(4));
}

#[test]
fn word_wrap_edge_cases() {
    let dump = oracle("dump7.txt");
    let a = |n: usize| "a".repeat(n);
    let lines = [
        format!("{} bbbb ccc dd", a(52)),
        format!("{} bbbb", a(52)),
        format!("{} bbbbb ccc", a(52)),
        format!("{} bbbb   ccc", a(50)),
        format!("x{}y", " ".repeat(55)),
        format!("{}\tb", a(56)),
    ];
    let text = Text::from(format!("{}\n", lines.join("\n")).as_str());
    let mut v = view(64, true, 56, WrapMode::Word);
    build(&mut v, &doc_of(&text), 0);
    let tw = dump
        .lines()
        .find_map(|l| l.strip_prefix("TW="))
        .and_then(|w| w.parse::<u32>().ok());
    assert_eq!(Some(v.text_cols()), tw, "window-max-chars-per-line");
    let records = dump.lines().filter(|l| l.starts_with("WW L"));
    assert_eq!(records.clone().count(), 6, "all WW records");
    for (i, record) in records.enumerate() {
        let emacs = parse_starts(record);
        let line = u32::try_from(i).expect("six lines");
        assert_eq!(char_starts(&mut v, &text, line), emacs, "{record}");
    }
}

/// The metrics of a face height from the formula for JetBrains Mono NF at 14 px.
fn size_class(pct: u16) -> SizeMetrics {
    let px = (14.0 * f64::from(pct) / 100.0).round();
    let ascent = (1.02 * px).ceil();
    let descent = (0.30 * px).ceil();
    let whole = |v: f64| u16::try_from(v as i64).expect("a few pixels");
    SizeMetrics {
        pct,
        advance: whole((0.6 * px).round()),
        true_advance: None,
        ascent: whole(ascent),
        descent: whole(descent),
        row_h: whole((ascent + descent).max(20.0)),
    }
}

#[test]
fn size_classes_heights_and_advances() {
    let dump = oracle("dump6.txt");
    let text = Text::from(
        "normal line\nheading 1.1\nheading 1.2\nannotation 0.9\ndot 0.8\nheading 1.5\ncjk 日本語\nemoji 👍\nafter\n",
    );
    let sized = |line: u32, pct: u16| {
        let range = text.line_range(line);
        let kind = DecorKind::Sized {
            face: FaceId(20 + u32::from(pct)),
            height_pct: pct,
            prose: None,
        };
        (range, kind)
    };
    let store = store_of(vec![
        sized(1, 110),
        sized(2, 120),
        sized(3, 90),
        sized(4, 80),
        sized(5, 150),
    ]);
    let source = StoreDecor::doc(&store, None);
    let doc = doc_of(&text).decorations(&source);
    let mut v = ViewLayout::new(LayoutParams {
        text_cols: body_cols(240, false),
        sizes: Arc::new(SizeTable {
            classes: [80, 90, 100, 110, 120, 150].into_iter().map(size_class).collect(),
            ..SizeTable::default()
        }),
        ..LayoutParams::default()
    });
    v.set_rows(20);
    v.set_numbers(LineNumbers::RELATIVE);
    let rows = build(&mut v, &doc, 0);
    let records = dump.lines().filter(|l| l.starts_with("HEIGHT L"));
    assert_eq!(records.clone().count(), 9, "all HEIGHT records");
    for (i, record) in records.enumerate() {
        let (height, eol_x) = (number(record, "line-pixel-height"), number(record, "eol-x"));
        let row = &rows.rows[i];
        let width = row.runs.iter().map(|r| r.x + r.w).max().unwrap_or(0);
        let ned = (u32::from(row.height), width + 32);
        match i {
            // A fallback font never grows a row, and CJK takes 2 cells (14 px each in Emacs).
            6 => assert_eq!((ned, (height, eol_x)), ((20, 112), (22, 106)), "{record}"),
            // An emoji takes 2 cells (17 px in Emacs).
            7 => assert_eq!((ned, (height, eol_x)), ((20, 96), (20, 97)), "{record}"),
            _ => assert_eq!(ned, (height, eol_x), "{record}"),
        }
    }
    assert_eq!(rows.rows[5].baseline, size_class(150).ascent);
}

fn sized_view(range: Range<Pos>, class: SizeMetrics, params: LayoutParams) -> (DecorStore, ViewLayout) {
    let store = store_of(vec![(
        range,
        DecorKind::Sized {
            face: FaceId(9),
            height_pct: class.pct,
            prose: None,
        },
    )]);
    let mut v = ViewLayout::new(LayoutParams {
        sizes: Arc::new(SizeTable {
            classes: [class].into_iter().collect(),
            ..SizeTable::default()
        }),
        ..params
    });
    v.set_rows(2);
    (store, v)
}

#[test]
fn wrapping_keeps_the_wide_character_after_two_million_cells_of_tabs() {
    // Each pair of TABs fills a row, including the pair that crosses 2³² fine units.
    let text = Text::from(format!("x{}界", "\t".repeat(34_954)).as_str());
    let params = LayoutParams {
        text_cols: 120,
        tab_width: 60,
        wrap: WrapMode::Char,
        ..LayoutParams::default()
    };
    let (store, mut v) = sized_view(0..1, size_class(150), params);
    let source = StoreDecor::doc(&store, None);
    let doc = doc_of(&text).decorations(&source);
    let wide = text.grapheme_prev(text.len());
    let (at, col) = v.locate(&doc, wide);
    assert_eq!((at.row, col), (17_477, 0));
    v.set_top(at);
    let rows = build(&mut v, &doc, wide);
    assert_eq!(rows.rows[0].text.as_ref(), "界");
    assert_eq!(rows.rows[0].map.target_at(0), HitTarget::Pos(wide));
}

#[test]
fn a_sized_line_scrolls_past_two_million_cells_of_tabs() {
    // Cross the fine-unit limit at TAB 4096 and the next placement mark at TAB 4160.
    let text = Text::from(format!("x{}z", "\t".repeat(4160)).as_str());
    let params = LayoutParams {
        text_cols: 80,
        tab_width: 512,
        wrap: WrapMode::None,
        ..LayoutParams::default()
    };
    let (store, mut v) = sized_view(0..1, size_class(150), params);
    let source = StoreDecor::doc(&store, None);
    let doc = doc_of(&text).decorations(&source);
    let end = text.len();
    let col = 4160 * 512;
    v.ensure_visible(&doc, end, ScrollPolicy::Recenter, 0);
    assert_eq!(v.locate_logical(&doc, end).1, col + 1);
    assert_eq!(v.pos_at(&doc, 0, 0, col - 1), end - 2);
    let rows = build(&mut v, &doc, end);
    assert_eq!(rows.rows[0].text.as_ref(), "z");
    assert_eq!(rows.cursors[0].x, 76 * 8);
    assert_eq!(rows.rows[0].map.target_at(75 * 8), HitTarget::Pos(end - 1));
}

#[test]
fn a_scrolled_cursor_uses_the_cell_of_its_snapped_pixel() {
    let text = Text::from("x".repeat(84).as_str());
    let class = SizeMetrics {
        true_advance: Advance::new(7.56),
        ..size_class(90)
    };
    let params = LayoutParams {
        advance: Advance::new(8.4),
        wrap: WrapMode::None,
        ..LayoutParams::default()
    };
    let (store, mut v) = sized_view(82..83, class, params);
    let source = StoreDecor::doc(&store, None);
    let doc = doc_of(&text).decorations(&source);
    v.set_hscroll(42);
    let rows = build(&mut v, &doc, 83);
    assert_eq!(v.locate_logical(&doc, 83).1, 82);
    assert_eq!(rows.cursors[0].x, 344);
    let cell = v.params().grid().col_at(rows.cursors[0].x);
    assert_eq!(v.locate(&doc, 83).1 - v.hscroll(), cell);
    v.set_params(LayoutParams {
        text_cols: cell,
        ..v.params().clone()
    });
    assert!(build(&mut v, &doc, 83).cursors.is_empty());
}

#[test]
fn tab_stops_ignore_whitespace_marks() {
    let without = oracle("dump5.txt");
    let with = oracle("dump4.txt");
    let text = Text::from("abc\tdef\n\tx\n  \ty\nabcd\tz\nab\tc\na\tb\n");
    let doc = doc_of(&text);
    let mut v = view(240, false, 56, WrapMode::Char);
    let sels = SelectionSet::new(0);
    let mut merge = TopWins;
    let marks = Paint::new(&sels, &mut merge).whitespace(Whitespace::default());
    let mut marks = marks;
    v.build(&doc, &mut marks);
    let records = without.lines().filter(|l| l.starts_with("TABS2 L"));
    assert_eq!(records.clone().count(), 6, "all TABS2 records");
    for (i, record) in records.enumerate() {
        let line = u32::try_from(i).expect("six lines");
        let start = text.line_range(line).start;
        for item in record.split(' ').skip(2).filter(|s| !s.starts_with("cols")) {
            let (k, x) = item.split_once(':').expect("index:x");
            let k: usize = k.parse().expect("an index");
            let x: u32 = x.parse().expect("a pixel");
            let pos = text.rope().char_to_byte(text.rope().byte_to_char(start) + k);
            assert_eq!(v.locate(&doc, pos).1 * 8 + 32, x, "{record}: char {k}");
        }
    }
    // Emacs' `»` mark widens a 1-cell TAB to 5 cells (`d` at 96). ned's marks change no width.
    let widened = with
        .lines()
        .find(|l| l.starts_with("TABS ws=1 L1 "))
        .expect("TABS ws=1 L1");
    assert!(widened.contains(" 4:96 "));
    assert_eq!(v.locate(&doc, 4).1 * 8 + 32, 64);
    let row = &v.shown()[0];
    let tab = row
        .runs
        .iter()
        .find(|r| r.flags.contains(ned_display::RunFlags::TAB))
        .expect("the TAB");
    assert_eq!((row.run_text(tab), tab.cells), ("»", 1));
}

#[test]
fn fast_path_matches_general_path() {
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let alphabet = b"ab  cdefg hij  k";
    let mut cases = 0;
    let mut elems = Vec::new();
    for _ in 0..3000 {
        let len = (rnd() % 400) as usize;
        let s: String = (0..len)
            .map(|_| alphabet[(rnd() % alphabet.len() as u64) as usize] as char)
            .collect();
        ned_layout::elements::elements(&s, &mut elems);
        let text = Text::from(s.as_str());
        let doc = doc_of(&text);
        for cols in [1u32, 2, 3, 7, 10, 57] {
            for wrap in [WrapMode::Char, WrapMode::Word] {
                let params = LayoutParams {
                    text_cols: cols,
                    wrap,
                    ..LayoutParams::default()
                };
                let general =
                    ned_layout::breaks::break_rows(&elems, &params, u32::try_from(len).expect("short"));
                let fast = ned_layout::cache::LineCache::default()
                    .line(&doc, &params, 0)
                    .cached;
                assert!(fast.ascii, "{s:?} takes the fast path");
                assert_eq!(fast.layout, general, "{s:?} cols {cols} {wrap:?}");
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 36_000);
}
