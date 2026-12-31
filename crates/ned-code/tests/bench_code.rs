// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask bench` reads the `NED-BENCH` lines from these ignored tests.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

use std::time::{Duration, Instant};

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::budget::bench_report;
use ned_code::format::{bounded_change, minimal_change};
use ned_code::inactive;
use ned_core::edit::commit::commit_buffer;
use ned_text::PreparedChange;

const RUNS: usize = 11;

const BLOCK: &str = "fn f() {\nlet x = compute(1, 2, 3);\n    x\n}\n";

/// About 9 MB of functions whose bodies a formatter re-indents.
fn unformatted() -> String {
    BLOCK.repeat(9 * 1024 * 1024 / BLOCK.len())
}

fn median(mut runs: Vec<Duration>) -> Duration {
    runs.sort();
    runs[runs.len() / 2]
}

/// Keep preparation outside the timer because the CPU pool handles it.
#[test]
#[ignore = "bench: cargo xtask bench --report B30"]
fn b30_format_apply() {
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let text = unformatted();
    let formatted = text.replace("\nlet x", "\n    let x");
    let b = h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.by_name("scratch").expect("the scratch buffer");
        let len = ed.buffers.get(b).map_or(0, |buffer| buffer.text().len());
        cx.edit(b)
            .expect("writable")
            .replace(0..len, &text)
            .expect("a replace");
        commit_buffer(cx, b);
        b
    });
    let mut runs = Vec::with_capacity(RUNS);
    for run in 0..RUNS {
        let (base, version) = h.update(|cx| {
            let buffer = cx.editor().buffers.get(b).expect("the buffer");
            (buffer.text().clone(), buffer.version())
        });
        let target = if run % 2 == 0 { &formatted } else { &text };
        let change = minimal_change(&base, target);
        assert!(change.edits().len() > 100_000, "one line in four changes");
        let applied = bounded_change(&base, &change).expect("past the limit: joined");
        let prepared = PreparedChange::from_edits(&base, version, applied);
        runs.push(h.update(|cx| {
            let started = Instant::now();
            cx.edit(b)
                .expect("writable")
                .apply_prepared(prepared)
                .expect("fresh");
            commit_buffer(cx, b);
            started.elapsed()
        }));
        assert_eq!(&h.buffer("scratch"), target, "the change formats the buffer");
    }
    bench_report("B30", "apply_prepared", median(runs).as_secs_f64() * 1e3, "ms");
}

/// Reusing the original version makes the backlog grow by one edit per run.
#[test]
#[ignore = "bench: cargo xtask bench --report B51"]
fn b51_inactive_swap_in() {
    const REGIONS: usize = 20_000;
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let line = "    int dimmed = compute (1, 2, 3);\n";
    let text = line.repeat(10 * 1024 * 1024 / line.len());
    let b = h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.by_name("scratch").expect("the scratch buffer");
        let len = ed.buffers.get(b).map_or(0, |buffer| buffer.text().len());
        cx.edit(b)
            .expect("writable")
            .replace(0..len, &text)
            .expect("a replace");
        commit_buffer(cx, b);
        b
    });
    let stride = text.len() / REGIONS / line.len() * line.len();
    let regions: Vec<std::ops::Range<usize>> = (0..REGIONS)
        .map(|i| i * stride..i * stride + 2 * line.len() - 1)
        .collect();
    let swap_in = |h: &mut Harness, since: ned_base::Version| {
        let made = regions.clone();
        h.update(|cx| {
            cx.edit(b).expect("writable").insert(0, "x").expect("an insert");
            commit_buffer(cx, b);
            let started = Instant::now();
            inactive::show(cx.editor(), b, since, made);
            started.elapsed()
        })
    };
    let mut single = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let since = h.update(|cx| cx.editor().buffers.get(b).expect("the buffer").version());
        single.push(swap_in(&mut h, since));
    }
    let since = h.update(|cx| cx.editor().buffers.get(b).expect("the buffer").version());
    let backlog: Vec<Duration> = (0..RUNS).map(|_| swap_in(&mut h, since)).collect();
    assert_eq!(h.update(|cx| inactive::regions(cx.editor(), b).len()), REGIONS);
    bench_report("B51", "swap_in_20k", median(single).as_secs_f64() * 1e3, "ms");
    bench_report(
        "B51",
        "swap_in_20k_backlog",
        median(backlog).as_secs_f64() * 1e3,
        "ms",
    );
}

#[test]
#[ignore = "bench: cargo xtask bench --report B26"]
fn b26_semantic_tokens_core() {
    use ned_core::syntax::{decorator, sched, semantic};
    use ned_lang::Face;

    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let line = "let x = compute(y);\n";
    let source = line.repeat(10_000);
    let b = h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.by_name("scratch").expect("scratch");
        let len = ed.buffers.get(b).expect("buffer").text().len();
        cx.edit(b)
            .expect("writable")
            .replace(0..len, &source)
            .expect("text");
        commit_buffer(cx, b);
        b
    });
    let mut swaps = Vec::new();
    let mut paints = Vec::new();
    let variable = Face::by_name("variable").expect("variable");
    let function = Face::by_name("function").expect("function");
    for shift in 0..RUNS {
        let mut spans = Vec::new();
        for i in 0..10_000 {
            let at = i * line.len() + shift;
            for (range, face) in [(4..5, variable), (8..15, function), (16..17, variable)] {
                spans.push(semantic::Token::new(at + range.start..at + range.end, face));
            }
        }
        h.update(|cx| {
            let ed = cx.editor();
            let version = ed.buffers.get(b).expect("buffer").version();
            let start = Instant::now();
            semantic::set(ed, b, version, spans);
            swaps.push(start.elapsed());
            cx.edit(b).expect("writable").insert(0, " ").expect("insert");
            commit_buffer(cx, b);
            let ed = cx.editor();
            let end = shift + 1 + source.len();
            let start = Instant::now();
            sched::sync(ed, b);
            let page = decorator::highlights(ed, b, end - 50 * line.len()..end);
            paints.push(start.elapsed());
            assert_eq!(page.len(), 150);
            assert_eq!(page[149].0.end, end - 3);
        });
    }
    bench_report(
        "B26",
        "semantic_swap_10k_lines",
        median(swaps).as_secs_f64() * 1e6,
        "us",
    );
    bench_report(
        "B26",
        "semantic_edit_paint_10k_lines",
        median(paints).as_secs_f64() * 1e6,
        "us",
    );
}
