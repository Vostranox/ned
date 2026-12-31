// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The refresh budget covers core stalls, including Lua rendering and applying the diff.
//! The CPU pool computes the diff.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the bench reads the guide's file on the test thread, not on the core's"
)]

use std::path::Path;
use std::time::Duration;

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::PoolConfig;
use ned_base::budget::bench_report;
use ned_lua::{UnitOptions, unit};

const RUNS: usize = 9;
const BLOCK: &str = "-- bench: a keyed section tree of 10 000 entries";

fn guide_tree() -> String {
    let guide = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/plugins/04-side-windows.md");
    let text = std::fs::read_to_string(&guide).expect("the guide's chapter 4");
    text.split("```lua\n")
        .filter_map(|block| block.split("```").next())
        .find(|code| code.starts_with(BLOCK))
        .expect("the bench's code block")
        .to_owned()
}

fn median(mut values: Vec<Duration>) -> Duration {
    values.sort();
    values[values.len() / 2]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn run(h: &mut Harness, source: String) {
    let report = h
        .run("bench", move |core| async move {
            unit::run_source(&core, "bench.lua", source.as_bytes(), &UnitOptions::evaluation())
        })
        .expect("the unit ran");
    assert!(report.ok(), "{:?}", report.lines());
}

const OPEN: [usize; 5] = [1, 25, 50, 75, 100];

/// Toggle one visible entry so exactly one row changes.
const MARKED: usize = (OPEN[1] - 1) * 100 + 8;

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_plugin_section_tree() {
    let mut h = Harness::new(HarnessOpts {
        cpu: Some(PoolConfig::for_machine()),
        ..HarnessOpts::default()
    })
    .expect("the harness starts");
    run(
        &mut h,
        format!(
            "bigtree = (function()\n{}\nend)()\n\
             bigtree_buf = ned.buffer.create {{ name = \"tree\", kind = \"special\" }}\n\
             bigtree_open = {{ {} }}\n\
             bigtree.render(bigtree_buf, bigtree_open, 0)\n",
            guide_tree(),
            OPEN.map(|d| format!("[{d}] = true")).join(", ")
        ),
    );
    let lines = h
        .core()
        .read(|r| {
            let ed = r.editor();
            ed.buffers
                .by_name("tree")
                .and_then(|b| ed.buffers.get(b))
                .map_or(0, |b| b.text().line_count())
        })
        .expect("free");
    assert!(
        lines as usize >= 100 + OPEN.len() * 99,
        "the tree has its open entries: {lines} lines"
    );
    let (mut applies, mut batches, mut writes) = (Vec::new(), Vec::new(), Vec::new());
    for round in 1..=RUNS {
        h.core().stalls().reset_worst();
        let changed = if round % 2 == 0 { 0 } else { MARKED };
        run(
            &mut h,
            format!("bigtree.render(bigtree_buf, bigtree_open, {changed})"),
        );
        let stalls = h.core().stalls();
        applies.push(stalls.worst_apply());
        batches.push(stalls.worst_batch());
        writes.push(stalls.worst_poll());
    }
    assert!(
        applies.iter().all(|d| !d.is_zero()),
        "every render was applied by the core"
    );
    let worst: Vec<Duration> = (0..RUNS)
        .map(|i| applies[i].max(batches[i]).max(writes[i]))
        .collect();
    println!(
        "the Lua writing the document: {:.2} ms, the slowest batch: {:.2} ms, the apply: {:.2} ms (medians)",
        ms(median(writes)),
        ms(median(batches)),
        ms(median(applies))
    );
    bench_report("B31", "refresh", ms(median(worst)), "ms");
}
