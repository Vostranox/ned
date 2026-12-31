// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Time only the core's work. Building and diffing run on the CPU pool during a render.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod common;

use std::hint::black_box;
use std::time::{Duration, Instant};

use common::{TestCore, special};
use ned_base::budget::bench_report;
use ned_base::{BufferId, FaceId, KeymapId};
use ned_core::Progress;
use ned_core::section::keyed::keyed_doc;
use ned_core::section::stream::{apply_batch, split};
use ned_core::section::{KeyedBlock, SectionDoc, SectionSpec, SectionState, SectionWriter, apply_sections};
use ned_text::SpanProps;

const RUNS: usize = 9;

const FILES: usize = 100;
const HUNKS: usize = 10;
const LINES: usize = 100;

const ENTRIES: usize = 10_000;

fn diff(w: &mut SectionWriter, round: usize) {
    w.line("Head:     main  Add the parser", Some(FaceId(1)));
    w.section("unstaged", "", |w| {
        w.heading("Unstaged changes (100)", Some(FaceId(2)));
        for f in 0..FILES {
            let spec = SectionSpec::new("file", &format!("src/file_{f:03}.rs")).keymap(KeymapId(0));
            w.section_with(spec, |w| {
                w.heading(&format!("modified   src/file_{f:03}.rs"), Some(FaceId(3)));
                for h in 0..HUNKS {
                    let header = format!("@@ -{0},{LINES} +{0},{LINES} @@ fn item_{h}", h * 200 + 1);
                    w.section("hunk", &header, |w| {
                        w.heading(&header, Some(FaceId(4)));
                        for l in 0..LINES {
                            let edited = f == FILES / 2 && h == HUNKS / 2 && l == 0;
                            let mark = if edited { round % 7 } else { 0 };
                            w.line(&format!("+    let value_{l} = compute({l}, {mark});"), None);
                        }
                    });
                }
            });
        }
    });
}

/// Drop the diff's reference before timing so the core holds the last reference to the old identity table.
fn apply_timed(t: &TestCore, buf: BufferId, doc: SectionDoc) -> Duration {
    let (prev, base, at) = t
        .core
        .read(|r| {
            let b = r.editor().buffers.get(buf).expect("the buffer");
            (SectionState::table_for(b), b.text().clone(), b.version())
        })
        .expect("free");
    let patch = SectionDoc::diff(&prev, doc, &base, at);
    drop(prev);
    let start = Instant::now();
    t.core
        .update(|cx| black_box(apply_sections(cx, buf, patch)))
        .expect("free")
        .expect("applies");
    start.elapsed()
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_section_refresh() {
    let t = TestCore::new();
    let buf = special(&t, "diff");
    apply_timed(&t, buf, SectionDoc::build(|w| diff(w, 0)));
    let times = (1..=RUNS)
        .map(|round| apply_timed(&t, buf, SectionDoc::build(|w| diff(w, round))))
        .collect();
    bench_report("B31", "refresh", ms(median(times)), "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_section_stream() {
    let t = TestCore::new();
    let mut worst = Vec::new();
    for _ in 0..RUNS {
        let buf = special(&t, "diff");
        let (prev, base, at) = t
            .core
            .read(|r| {
                let b = r.editor().buffers.get(buf).expect("the buffer");
                (SectionState::table_for(b), b.text().clone(), b.version())
            })
            .expect("free");
        let patch = SectionDoc::diff(&prev, SectionDoc::build(|w| diff(w, 0)), &base, at);
        let mut slowest = Duration::ZERO;
        for mut batch in split(buf, patch, 0..0) {
            loop {
                let start = Instant::now();
                let progress = t.core.update(|cx| apply_batch(cx, &mut batch)).expect("free");
                slowest = slowest.max(start.elapsed());
                if progress == Progress::Done {
                    break;
                }
            }
        }
        worst.push(slowest);
    }
    bench_report("B31", "refresh", ms(median(worst)), "ms");
}

fn listing(round: usize) -> Vec<KeyedBlock> {
    (0..ENTRIES)
        .map(|i| {
            let size = if i == ENTRIES / 2 { 4096 + round } else { 4096 };
            let name = format!("file_{i:05}.txt");
            let mut block = KeyedBlock::new(&name, &format!("  -rw-r--r-- 1 me me {size:>6} Oct 19 {name}"));
            let start = block.text.len() - name.len();
            block.runs.push((
                start..block.text.len(),
                SpanProps {
                    face: Some(FaceId(5)),
                    ..SpanProps::default()
                },
            ));
            block
        })
        .collect()
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_keyed_refresh() {
    let t = TestCore::new();
    let buf = special(&t, "dir");
    apply_timed(&t, buf, keyed_doc(&listing(0)));
    let times = (1..=RUNS)
        .map(|round| apply_timed(&t, buf, keyed_doc(&listing(round))))
        .collect();
    bench_report("B31", "refresh", ms(median(times)), "ms");
}

fn apply_slowest(t: &TestCore, buf: BufferId, doc: SectionDoc) -> Duration {
    let (prev, base, at) = t
        .core
        .read(|r| {
            let b = r.editor().buffers.get(buf).expect("the buffer");
            (SectionState::table_for(b), b.text().clone(), b.version())
        })
        .expect("free");
    let patch = SectionDoc::diff(&prev, doc, &base, at);
    drop(prev);
    if !patch.streams() {
        return t
            .core
            .update(|cx| {
                let start = Instant::now();
                black_box(apply_sections(cx, buf, patch)).expect("applies");
                start.elapsed()
            })
            .expect("free");
    }
    let mut slowest = Duration::ZERO;
    for mut batch in split(buf, patch, 0..0) {
        loop {
            let (progress, took) = t
                .core
                .update(|cx| {
                    let start = Instant::now();
                    let progress = apply_batch(cx, &mut batch);
                    (progress, start.elapsed())
                })
                .expect("free");
            slowest = slowest.max(took);
            if progress == Progress::Done {
                break;
            }
        }
    }
    slowest
}

/// Removal can cost as much as addition because the core handles the removed items, runs and marks.
#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_keyed_filter() {
    let t = TestCore::new();
    let buf = special(&t, "dir");
    apply_timed(&t, buf, keyed_doc(&listing(0)));
    let filtered = |round: usize| -> Vec<KeyedBlock> {
        listing(round)
            .into_iter()
            .enumerate()
            .filter(|(i, _)| i % 4 != 0 && !(2_000..3_000).contains(i))
            .map(|(_, block)| block)
            .collect()
    };
    let worst = (1..=RUNS)
        .map(|round| {
            let blocks = if round % 2 == 1 {
                filtered(round)
            } else {
                listing(round)
            };
            apply_slowest(&t, buf, keyed_doc(&blocks))
        })
        .collect();
    bench_report("B31", "refresh", ms(median(worst)), "ms");
}
