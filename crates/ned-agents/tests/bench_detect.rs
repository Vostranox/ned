// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! These timings exclude snapshot extraction, measured separately by `term_lock`.
//! `detector_unchanged` models a counter change that leaves the screen text unchanged.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the bench reads its fixtures before it measures"
)]

use std::hint::black_box;
use std::path::Path;
use std::time::{Duration, Instant};

use ned_agents::detect::digest;
use ned_agents::detect::manifest::bundled;
use ned_agents::detect::regions::Input;
use ned_base::budget::bench_report;

const SCREENS: [(&str, &str); 4] = [
    ("idle", "✳ Claude Code"),
    ("working", "⠋ Claude Code"),
    ("blocked", "✳ Claude Code"),
    ("done", "✳ Claude Code"),
];

/// Match the terminal benchmarks.
const COLS: usize = 160;
const ROWS: usize = 48;

const RUNS: usize = 2_000;

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort_unstable();
    samples[samples.len() / 2]
}

/// Transcript padding must not trigger any manifest rule.
fn transcript_row(n: usize) -> String {
    const WORDS: [&str; 14] = [
        "● Read",
        "crates/ned-agents/src/detect/mod.rs",
        "⎿",
        "fn apply(cx: &mut Cx<'_>, b: BufferId)",
        "the",
        "hysteresis",
        "holds a plain turn end",
        "for three rechecks;",
        "Update(src/hub.rs)",
        "+12 −3",
        "a word against a blocker",
        "waits for the screen",
        "cargo test -p ned-agents",
        "passed.",
    ];
    let mut row = String::with_capacity(COLS * 3);
    let mut words = WORDS.iter().cycle().skip(n % WORDS.len());
    while row.chars().count() < COLS {
        row.push_str(words.next().copied().unwrap_or(""));
        row.push(' ');
    }
    row.chars().take(COLS).collect()
}

/// Fill the rows above the prompt so the timing includes work that scales with screen size.
fn dense(fixture: &str) -> String {
    let rows: Vec<&str> = fixture.lines().collect();
    let first = rows.iter().position(|r| !r.trim().is_empty()).unwrap_or(0);
    let own = &rows[first..];
    let mut text = String::with_capacity(COLS * ROWS * 2);
    for n in 0..ROWS.saturating_sub(own.len()) {
        text.push_str(&transcript_row(n));
        text.push('\n');
    }
    for row in own {
        text.push_str(row);
        text.push('\n');
    }
    text
}

fn input<'a>(screen: &'a str, title: &'a str) -> Input<'a> {
    Input {
        screen,
        title,
        progress: "",
    }
}

fn screens() -> Vec<(&'static str, String, &'static str)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/agents/screens");
    SCREENS
        .iter()
        .map(|(name, title)| {
            let text = std::fs::read_to_string(dir.join(format!("{name}.txt"))).expect("the fixture");
            (*name, text, *title)
        })
        .collect()
}

#[test]
#[ignore = "bench: run by `cargo xtask bench --report B27`"]
fn b27_detector_full_screens() {
    let manifest = bundled("claude").expect("the bundled Claude manifest");
    let mut slowest = Duration::ZERO;
    let mut unchanged = Vec::with_capacity(RUNS * SCREENS.len());
    for (name, fixture, title) in screens() {
        let screen = dense(&fixture);
        assert_eq!(
            manifest.evaluate(input(&screen, title)).state,
            manifest.evaluate(input(&fixture, title)).state,
            "{name}: the transcript above changes no decision"
        );
        let mut changed = Vec::with_capacity(RUNS);
        for _ in 0..RUNS {
            let started = Instant::now();
            black_box(manifest.evaluate(input(black_box(&screen), title)));
            changed.push(started.elapsed());
            let last = digest(&screen, Some(title), "");
            let started = Instant::now();
            let same = digest(black_box(&screen), black_box(Some(title)), "") == last;
            unchanged.push(started.elapsed());
            assert!(same, "an unchanged screen digests the same");
        }
        slowest = slowest.max(median(changed));
    }
    let unchanged = median(unchanged);
    bench_report("B27", "detector_changed", slowest.as_secs_f64() * 1e3, "ms");
    bench_report("B27", "detector_unchanged", unchanged.as_secs_f64() * 1e6, "us");
}
