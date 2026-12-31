// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! B31 times the core's apply step for one changed file. Whole refreshes include redisplay
//! and fall back to wall time when the thread CPU clock is unavailable.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the bench makes its fixture on its own thread, not on the core"
)]

use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::BufferId;
use ned_base::budget::bench_report;
use ned_core::runtime::Stopwatch;
use ned_core::section::keyed::keyed_doc;
use ned_core::section::{KeyedBlock, SectionDoc, SectionState, apply_sections};

const RUNS: usize = 9;

const ENTRIES: usize = 10_000;

struct Fixture(PathBuf);

impl Fixture {
    fn new(links: bool) -> Fixture {
        let name = if links { "links" } else { "files" };
        let path = std::env::temp_dir().join(format!("ned-bench-dired-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("a directory");
        let files = if links { ENTRIES / 2 } else { ENTRIES };
        for i in 0..files {
            fs::write(path.join(format!("file_{i:05}.txt")), "").expect("a file");
            if links {
                let target = PathBuf::from(format!("file_{i:05}.txt"));
                ned_platform::fs::ops::symlink(&target, &path.join(format!("link_{i:05}"))).expect("a link");
            }
        }
        Fixture(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Keep the size column the same width so only one entry changes.
fn changed(blocks: &[KeyedBlock], round: usize) -> Vec<KeyedBlock> {
    let mut blocks = blocks.to_vec();
    let middle = &mut blocks[1 + ENTRIES / 2];
    let size = middle.text.find(" 0 ").expect("an empty file's size");
    middle
        .text
        .replace_range(size + 1..size + 2, &(round % 10).to_string());
    blocks
}

/// Drop the diff's identity table before timing, as the CPU job does in a real render.
fn apply_timed(h: &mut Harness, buf: BufferId, blocks: &[KeyedBlock]) -> Duration {
    let (prev, base, at) = h.update(|cx| {
        let b = cx.editor().buffers.get(buf).expect("the listing");
        (SectionState::table_for(b), b.text().clone(), b.version())
    });
    let patch = SectionDoc::diff(&prev, keyed_doc(blocks), &base, at);
    drop(prev);
    h.update(move |cx| {
        let start = Instant::now();
        black_box(apply_sections(cx, buf, patch)).expect("applies");
        start.elapsed()
    })
}

fn whole_refreshes(h: &mut Harness, buf: BufferId, fixture: &Fixture) -> Duration {
    let grown = fixture.0.join(format!("file_{:05}.txt", 7));
    let refreshes = (1..=RUNS)
        .map(|round| {
            fs::write(&grown, "x".repeat(round * 1000)).expect("the file grows");
            let clock = h.update(|_| Stopwatch::start());
            h.run("bench.refresh", move |core| async move {
                ned_dir::buffer::refresh(&core, buf).await
            })
            .expect("the refresh ends")
            .expect("the refresh succeeds");
            h.update(move |_| clock.busy())
        })
        .collect();
    median(refreshes)
}

fn open(h: &mut Harness, fixture: &Fixture) -> BufferId {
    let dir = fixture.0.clone();
    let buf = h
        .update(|cx| ned_dir::buffer::open_dir(cx, &dir))
        .expect("a listing");
    h.settle();
    buf
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_dired_refresh() {
    let fixture = Fixture::new(false);
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let buf = open(&mut h, &fixture);
    let shown = h
        .update(|cx| ned_dir::buffer::render_blocks(cx.editor(), buf))
        .expect("the listing's blocks");
    // `dir.dot_entries` defaults to off, so only the header adds a row.
    assert_eq!(shown.len(), ENTRIES + 1, "the header and every file");
    let batches = (1..=RUNS)
        .map(|round| apply_timed(&mut h, buf, &changed(&shown, round)))
        .collect();
    println!(
        "dir: a whole refresh takes {:.3} ms of the core thread's CPU time (every step and the redisplay)",
        ms(whole_refreshes(&mut h, buf, &fixture))
    );
    let links = Fixture::new(true);
    let buf = open(&mut h, &links);
    println!(
        "dir: with half the entries symbolic links, {:.3} ms",
        ms(whole_refreshes(&mut h, buf, &links))
    );
    println!(
        "dir: sorting 20 000 names by name takes {:.3} ms of the CPU pool",
        ms(name_sort())
    );
    bench_report("B31", "refresh", ms(median(batches)), "ms");
}

fn name_sort() -> Duration {
    let names: Vec<String> = (0..ENTRIES)
        .map(|i| format!("File_{i:05}_k.txt"))
        .chain((0..ENTRIES).map(|i| format!("Some Long Directory Name {i} copy")))
        .rev()
        .collect();
    let times = (0..RUNS)
        .map(|_| {
            let mut sorted = names.clone();
            let start = Instant::now();
            sorted.sort_by(|a, b| ned_dir::natural_sort::compare(a, b));
            let took = start.elapsed();
            black_box(sorted);
            took
        })
        .collect();
    median(times)
}
