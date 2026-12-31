// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask bench` reads the `NED-BENCH` lines printed by these ignored tests.
//! The 180–399 byte cases exercise wrapping at roughly 230 columns.

use std::hint::black_box;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::budget::bench_report;
use ned_base::{BufferId, FaceId, NamespaceId, Pos, Version};
use ned_display::StyleId;
use ned_layout::build::runs::guides::GuideStyles;
use ned_layout::{
    Doc, LayoutParams, LineNumbers, Paint, StoreDecor, StyleSpan, Top, TopWins, ViewLayout, Whitespace,
    WhitespaceStyles,
};
use ned_text::{
    CursorRel, DecorKind, DecorScope, DecorStore, Decoration, EolStyle, FoldPlaceholder, FringeBitmap,
    FringeItem, FringeSide, Gravity, Placement, Reveal, SelectionSet, Side, StyledText, Text, VRow, VcsKind,
};

const LINES: usize = 100_000;
const POSITIONS: usize = 200;
const ROWS: u32 = 56;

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

fn workload() -> Text {
    let words = [
        "fn",
        "let",
        "mut",
        "self",
        "match",
        "Some",
        "None",
        "impl",
        "pub",
        "struct",
        "value",
        "index",
        "layout",
        "row",
        "cache",
        "=>",
        "{",
        "}",
        "(x)",
        "&str",
        "日本語",
        "👍",
        "ñandú",
    ];
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut text = String::new();
    for line in 0..LINES {
        let len = match rng.below(100) {
            0 => 400 + rng.below(800),
            1..=8 => 180 + rng.below(220),
            _ => 10 + rng.below(70),
        };
        if rng.below(50) == 0 {
            text.push('\t');
        }
        if line % 997 == 0 {
            text.push_str("e\u{301}\u{1} ");
        }
        let start = text.len();
        while text.len() - start < len {
            text.push_str(words[rng.below(words.len())]);
            text.push(' ');
        }
        text.push('\n');
    }
    Text::from(text.as_str())
}

fn highlights(text: &Text, lines: std::ops::Range<u32>) -> Vec<StyleSpan> {
    let mut spans = Vec::new();
    for line in lines {
        let range = text.line_range(line);
        let s = text.slice(range.clone()).to_cow();
        let mut at = range.start;
        for (i, word) in s.split(' ').enumerate() {
            if !word.is_empty() {
                spans.push(StyleSpan {
                    range: at..at + word.len(),
                    style: StyleId(1 + (i % 2) as u32),
                    colors: Default::default(),
                });
            }
            at += word.len() + 1;
        }
    }
    spans
}

fn layout() -> ViewLayout {
    let mut v = ViewLayout::new(LayoutParams {
        text_cols: 238,
        ..LayoutParams::default()
    });
    v.set_rows(ROWS);
    v.set_numbers(LineNumbers::RELATIVE);
    v
}

fn build(v: &mut ViewLayout, doc: &Doc<'_>, cursor: Pos, spans: &[StyleSpan]) -> Duration {
    let sels = SelectionSet::new(cursor);
    let mut merge = TopWins;
    let mut paint = Paint::new(&sels, &mut merge).highlights(spans);
    let start = Instant::now();
    let rows = v.build(doc, &mut paint);
    let took = start.elapsed();
    black_box(rows);
    took
}

#[test]
#[ignore = "bench: cargo xtask bench --report B17"]
fn b17_layout_per_view() {
    let text = workload();
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let lines = text.line_count();
    let mut v = layout();
    let mut most = 0;
    for top in (0..lines).step_by(ROWS as usize) {
        let spans = highlights(&text, top..(top + ROWS).min(lines));
        v.set_top(Top::at(top));
        build(&mut v, &doc, text.line_range(top).start, &spans);
        most = most.max(v.cache_bytes());
    }
    bench_report("B17", "layout_per_view", most as f64 / 1e6, "MB");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B3"]
fn b3_viewport() {
    let text = workload();
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let (mut cold, mut warm) = (Duration::ZERO, Duration::ZERO);
    for _ in 0..POSITIONS {
        let top = u32::try_from(rng.below(LINES - ROWS as usize)).unwrap_or(0);
        let spans = highlights(&text, top..top + ROWS);
        let cursor = text.line_range(top + 10).start;
        let mut v = layout();
        v.set_top(Top::at(top));
        cold += build(&mut v, &doc, cursor, &spans);
        let moved = text.line_range(top + 11).start + 3;
        warm += build(&mut v, &doc, moved, &spans);
    }
    let mean = |total: Duration| total.as_secs_f64() * 1e3 / POSITIONS as f64;
    bench_report("B3", "viewport_cold", mean(cold), "ms");
    bench_report("B3", "viewport_warm", mean(warm), "ms");
}

fn decoration(range: Range<Pos>, kind: DecorKind) -> Decoration {
    Decoration {
        range,
        kind,
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    }
}

fn decorations(text: &Text) -> DecorStore {
    let mut rng = Rng(0x00dd_b1a5_e5f1_u64);
    let lines = text.line_count() as usize;
    let line = |rng: &mut Rng| u32::try_from(rng.below(lines)).unwrap_or(0);
    let mut doc = Vec::new();
    for i in 0..2_000 {
        let at = text.line_range(line(&mut rng)).end;
        let style = if i % 4 == 0 {
            EolStyle::RightAligned {
                reserved: 0,
                min_room: 10,
            }
        } else {
            EolStyle::Trailing { gap: 3 }
        };
        let kind = DecorKind::Eol {
            text: StyledText::plain(
                "mismatched types: expected `usize`, found `u32` (+1)",
                Some(FaceId(30)),
            ),
            style,
        };
        doc.push(decoration(at..at, kind));
    }
    for _ in 0..1_000 {
        let range = text.line_range(line(&mut rng));
        let first_word = text.slice(range.clone()).to_cow().find(' ').unwrap_or(0);
        let at = range.start + first_word;
        let kind = DecorKind::Inline {
            text: StyledText::plain(": usize", Some(FaceId(31))),
            side: Side::After,
            cursor: CursorRel::AfterText,
        };
        doc.push(decoration(at..at, kind));
    }
    let rows: Arc<[VRow]> = [
        "├─ error: mismatched types in this expression",
        "└─ note: expected due to this",
    ]
    .iter()
    .map(|t| VRow {
        indent: 4,
        text: StyledText::plain(t, Some(FaceId(32))),
        face: None,
        extend: false,
    })
    .collect();
    for _ in 0..500 {
        let at = text.line_range(line(&mut rng)).start;
        let kind = DecorKind::VirtualLines {
            placement: Placement::Below,
            rows: rows.clone(),
            wrap: true,
            embed: None,
        };
        doc.push(decoration(at..at, kind));
    }
    for i in 0..1_000 {
        let first = line(&mut rng);
        let last = (first + 4 + u32::try_from(rng.below(46)).unwrap_or(0))
            .min(u32::try_from(lines - 1).unwrap_or(0));
        let placeholder = if i % 2 == 0 {
            FoldPlaceholder::Row(StyledText::plain("...", None))
        } else {
            FoldPlaceholder::None
        };
        let range = text.line_range(first).start..text.line_range(last).end;
        let kind = DecorKind::Fold {
            placeholder,
            reveal: Reveal::Never,
        };
        doc.push(decoration(range, kind));
    }
    let mut paint = Vec::new();
    for i in 0..1_500 {
        let at = text.line_range(line(&mut rng)).start;
        let item = if i % 3 == 0 {
            FringeItem {
                bitmap: FringeBitmap::Vcs(VcsKind::Changed),
                face: FaceId(33),
                priority: 100,
            }
        } else {
            FringeItem {
                bitmap: FringeBitmap::DoubleArrow,
                face: FaceId(34),
                priority: 300,
            }
        };
        let kind = DecorKind::Fringe {
            side: FringeSide::Left,
            item,
        };
        paint.push(decoration(at..at, kind));
    }
    let mut store = DecorStore::new();
    for d in doc.into_iter().chain(paint) {
        store.add(NamespaceId(1), d);
    }
    store
}

#[test]
#[ignore = "bench: cargo xtask bench --report B3"]
fn b3_viewport_decorated() {
    let text = workload();
    let store = decorations(&text);
    let (doc_layer, paint_layer) = (StoreDecor::doc(&store, None), StoreDecor::paint(&store, None));
    let doc = Doc::new(BufferId::default(), &text, Version(1)).decorations(&doc_layer);
    let whitespace = Whitespace {
        styles: WhitespaceStyles {
            space: StyleId(40),
            tab: StyleId(41),
            trailing: StyleId(42),
            indentation: StyleId(43),
            space_before_tab: StyleId(44),
            space_after_tab: StyleId(45),
            empty: StyleId(46),
        },
        trailing_only: false,
        indent_tabs: false,
    };
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let (mut cold, mut warm) = (Duration::ZERO, Duration::ZERO);
    let decorated_build = |v: &mut ViewLayout, cursor: Pos, spans: &[StyleSpan]| {
        let sels = SelectionSet::new(cursor);
        let mut merge = TopWins;
        let mut paint = Paint::new(&sels, &mut merge)
            .highlights(spans)
            .decorations(&paint_layer)
            .whitespace(whitespace);
        let start = Instant::now();
        let rows = v.build(&doc, &mut paint);
        let took = start.elapsed();
        black_box(rows);
        took
    };
    for _ in 0..POSITIONS {
        let top = u32::try_from(rng.below(LINES - ROWS as usize)).unwrap_or(0);
        let spans = highlights(&text, top..top + 2 * ROWS);
        let cursor = text.line_range(top + 10).start;
        let mut v = layout();
        v.set_top(Top::at(top));
        cold += decorated_build(&mut v, cursor, &spans);
        let moved = text.line_range(top + 11).start + 3;
        warm += decorated_build(&mut v, moved, &spans);
    }
    let mean = |total: Duration| total.as_secs_f64() * 1e3 / POSITIONS as f64;
    bench_report("B3", "viewport_cold", mean(cold), "ms");
    bench_report("B3", "viewport_warm", mean(warm), "ms");
}

fn guided_workloads() -> (Text, Text) {
    let base = workload();
    let mut lines: Vec<String> = base
        .slice(0..base.len())
        .to_string()
        .lines()
        .map(str::to_owned)
        .collect();
    for line in lines.iter_mut().step_by(499) {
        line.insert_str(0, "שלום עולם ");
    }
    let mut blank = String::from("fn f() {\n");
    for i in 0..ROWS {
        blank.push_str(&format!("    let a{i} = {i};\n"));
    }
    blank.push_str(&"\n".repeat(2000));
    blank.push_str("    g();\n}\n");
    (Text::from(lines.join("\n").as_str()), Text::from(blank.as_str()))
}

/// Both guide workloads share the decorated viewport's timing limits.
#[test]
#[ignore = "bench: cargo xtask bench --report B3"]
fn b3_viewport_guides() {
    let (text, blank) = guided_workloads();
    let styles = GuideStyles {
        guide: StyleId(50),
        active: StyleId(51),
    };
    let guided_build = |v: &mut ViewLayout, doc: &Doc<'_>, cursor: Pos, spans: &[StyleSpan]| {
        let sels = SelectionSet::new(cursor);
        let mut merge = TopWins;
        let mut paint = Paint::new(&sels, &mut merge).highlights(spans).guides(styles, 4);
        let start = Instant::now();
        let rows = v.build(doc, &mut paint);
        let took = start.elapsed();
        black_box(rows);
        took
    };
    let doc = Doc::new(BufferId::default(), &text, Version(1));
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let (mut cold, mut warm) = (Duration::ZERO, Duration::ZERO);
    for _ in 0..POSITIONS {
        let top = u32::try_from(rng.below(LINES - ROWS as usize)).unwrap_or(0);
        let spans = highlights(&text, top..top + ROWS);
        let mut v = layout();
        v.set_top(Top::at(top));
        cold += guided_build(&mut v, &doc, text.line_range(top + 10).start, &spans);
        warm += guided_build(&mut v, &doc, text.line_range(top + 11).start + 3, &spans);
    }
    let blank_doc = Doc::new(BufferId::default(), &blank, Version(1));
    let (mut blank_cold, mut blank_warm) = (Duration::ZERO, Duration::ZERO);
    for i in 0..POSITIONS {
        let top = ROWS + 400 + u32::try_from(i).unwrap_or(0) * 5;
        let mut v = layout();
        v.set_top(Top::at(top));
        blank_cold += guided_build(&mut v, &blank_doc, blank.line_range(top + 10).start, &[]);
        blank_warm += guided_build(&mut v, &blank_doc, blank.line_range(top + 11).start, &[]);
    }
    let mean = |total: Duration| total.as_secs_f64() * 1e3 / POSITIONS as f64;
    bench_report("B3", "viewport_cold", mean(cold), "ms");
    bench_report("B3", "viewport_warm", mean(warm), "ms");
    bench_report("B3", "viewport_cold", mean(blank_cold), "ms");
    bench_report("B3", "viewport_warm", mean(blank_warm), "ms");
}
