// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use ned_base::budget::bench_report;
use ned_lang::preproc::inactive_regions;
use ned_text::Text;

const RUNS: usize = 11;

fn corpus(bytes: usize) -> String {
    let mut out = String::from("#include <stdio.h>\n#define HAVE_WINDOW_SYSTEM\n#undef HAVE_NS\n\n");
    let mut n = 0_usize;
    while out.len() < bytes {
        n += 1;
        let _ = write!(
            out,
            "/* Item {n}: walks the glyph rows. */\nstatic int\ndisplay_{n} (struct it *it, int limit)\n{{\n  \
             int total = 0;\n  for (struct glyph_row *row = it->rows; row && limit-- > 0; row++)\n    \
             total += row->used * {n};\n"
        );
        match n % 16 {
            0 => out.push_str(
                "#ifdef HAVE_WINDOW_SYSTEM\n#if defined HAVE_NS || 0\n  total = ns_frame (it);\n#else\n  \
                 total += 1;\n#endif\n#elif defined (MSDOS)\n  total = dos_frame (it);\n#endif\n",
            ),
            2 => out.push_str(
                "  total = (limit > 0\n           ?\n\
                 #ifdef HAVE_WINDOW_SYSTEM\n           window_total (it)\n#else\n           0\n\
                 #endif\n           : total);\n",
            ),
            4 | 8 | 12 => out.push_str(
                "#if !defined (HAVE_NS) && GLYPH_DEBUG\n  check_rows (it);\n#else\n  total -= 1;\n#endif\n",
            ),
            _ => {}
        }
        if n.is_multiple_of(64) {
            let _ = writeln!(out, "#define ITEM_{n}_DONE\n#undef ITEM_{}_DONE", n - 1);
        }
        out.push_str("  return total;\n}\n\n");
    }
    out
}

fn median(mut runs: Vec<Duration>) -> Duration {
    runs.sort();
    runs[runs.len() / 2]
}

fn evaluate(source: &str) -> (Duration, usize) {
    let language = ned_lang::grammar::builtin::language("c").expect("C is static");
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&language).expect("the grammar loads");
    let tree = parser.parse(source, None).expect("a tree");
    let text = Text::from(source);
    let mut found = 0;
    let runs = (0..RUNS)
        .map(|_| {
            let started = Instant::now();
            let regions = inactive_regions(tree.root_node(), &text, &[] as &[&str]).expect("C");
            let took = started.elapsed();
            found = regions.len();
            took
        })
        .collect();
    (median(runs), found)
}

#[test]
#[ignore = "bench: cargo xtask bench --report B51"]
fn b51_inactive_evaluation() {
    for (limit, bytes) in [("eval_1mb", 1 << 20), ("eval_10mb", 10 << 20)] {
        let (took, found) = evaluate(&corpus(bytes));
        assert!(
            found > 0,
            "the corpus has inactive branches, after its first directive in an expression"
        );
        bench_report("B51", limit, took.as_secs_f64() * 1e3, "ms");
    }
}
