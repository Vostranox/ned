// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod common;

use std::time::{Duration, Instant};

use ned_base::budget::bench_report;
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::mode::activate::set_major;
use ned_core::syntax::barrier::await_tree;
use ned_core::syntax::decorator::highlights;
use ned_core::syntax::languages::prepare;
use ned_core::syntax::matching::{PAIRS, PairCheckpoints, nearest};
use ned_lang::syntax::lang::LangSyntax;
use ned_lang::syntax::{Overrides, PpssCache, Syntax};
use ned_text::Text;
use tokio::task::LocalSet;

use crate::common::TestCore;

const LINE: &str = "fn f(a: (u32, [u8; 4])) { g(x[i], {y}); h((1, 2), [3]) }\n";

fn mean(runs: &[Duration]) -> Duration {
    runs.iter().sum::<Duration>() / u32::try_from(runs.len()).expect("a few runs")
}

struct Case {
    name: &'static str,
    pairs: &'static [(char, char)],
    column: usize,
    count: usize,
}

impl Case {
    const fn new(name: &'static str, pairs: &'static [(char, char)], column: usize, count: usize) -> Self {
        Self {
            name,
            pairs,
            column,
            count,
        }
    }
}

/// The first round warms the parse state and stack checkpoints.
fn pair_query(source: &str, case: &Case) -> Duration {
    let text = Text::from(source);
    let (overrides, cache) = (Overrides::new(), PpssCache::new());
    let syntax = Syntax::new(&text, &LangSyntax::plain().syntax, &overrides, &cache);
    let checkpoints = PairCheckpoints::new();
    let lines = text.line_count() - 1;
    let positions: Vec<usize> = (0..200)
        .map(|i| text.line_range(lines / 200 * i + 7).start + case.column)
        .collect();
    let query = |pos: usize| {
        case.pairs
            .iter()
            .map(|&pair| nearest(&syntax, Some(&checkpoints), pair, pos, case.count, None).len())
            .sum::<usize>()
    };
    syntax.ppss(text.len());
    for &pos in &positions {
        query(pos);
    }
    let mut runs = Vec::with_capacity(positions.len());
    for &pos in &positions {
        let started = Instant::now();
        std::hint::black_box(query(pos));
        runs.push(started.elapsed());
    }
    mean(&runs)
}

#[test]
#[ignore = "bench: cargo xtask bench --report B10"]
fn b10_match_pair_object() {
    let source = LINE.repeat(50 * 1024 * 1024 / LINE.len());
    let unclosed = format!("({source}");
    let paren: &[(char, char)] = &[('(', ')')];
    let cases = [
        (&source, Case::new("inside a pair", paren, 9, 1)),
        (&source, Case::new("at a line start", paren, 0, 1)),
        (&source, Case::new("m, the seven pairs", &PAIRS, 9, 1)),
        (&source, Case::new("a pair the text lacks", &[('<', '>')], 9, 1)),
        (&unclosed, Case::new("after an unclosed opener", paren, 9, 2)),
    ];
    let mut slowest = Duration::ZERO;
    for (source, case) in &cases {
        let took = pair_query(source, case);
        eprintln!(
            "B10 match_pair_object, {}: {:.1} us",
            case.name,
            took.as_secs_f64() * 1e6
        );
        slowest = slowest.max(took);
    }
    bench_report("B10", "match_pair_object", slowest.as_secs_f64() * 1e6, "us");
    // Two pairs close around the cursor. Looking for a third takes the walk to its limit.
    let beyond = Case::new("beyond the pairs that close", paren, 9, 3);
    let took = pair_query(&unclosed, &beyond);
    bench_report("B10", "match_pair_unclosed", took.as_secs_f64() * 1e3, "ms");
}

fn c_source() -> String {
    let mut source = String::from("#include <stdio.h>\n\n");
    for i in 0..250 {
        source.push_str(&format!(
            "static int function_{i}(int a, const char *s)
{{
    if (a > {i}) {{
        return printf(\"%s\\n\", s);
    }}
    return a * 2;
}}

"
        ));
    }
    source
}

const VISITS: usize = 7;

#[test]
#[ignore = "bench: cargo xtask bench --report B35"]
fn b35_first_highlight() {
    let t = TestCore::new();
    let source = c_source();
    LocalSet::new().block_on(&t.rt, async {
        let c = t
            .core
            .read(|r| r.editor().reg.modes.id("c"))
            .expect("free")
            .expect("C's mode");
        let language = t
            .core
            .read(|r| ned_core::syntax::languages::languages(r.editor()).by_name("c"))
            .expect("free")
            .expect("C");
        // Query compilation falls outside the timing, as for a language prewarmed at `startup.idle`.
        prepare(&t.core, language).await.expect("C prepares");
        let mut runs = Vec::with_capacity(VISITS);
        for visit in 0..VISITS {
            let started = Instant::now();
            let b = t
                .core
                .update(|cx| {
                    let name = format!("big{visit}.c");
                    let spec =
                        BufferSpec::new(&name, BufferKind::File).with_text(Text::from(source.as_str()));
                    let b = cx.editor().create_buffer(spec);
                    set_major(cx, b, c).expect("C's mode");
                    b
                })
                .expect("free");
            await_tree(&t.core, b).await.expect("a tree");
            let painted = t
                .core
                .read(|r| highlights(r.editor(), b, 0..4096).len())
                .expect("free");
            runs.push(started.elapsed());
            assert!(painted > 0, "the first viewport is highlighted");
        }
        runs.sort_unstable();
        bench_report(
            "B35",
            "first_highlight",
            runs[VISITS / 2].as_secs_f64() * 1e3,
            "ms",
        );
    });
}
