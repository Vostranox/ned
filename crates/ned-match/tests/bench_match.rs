// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Time each key from post-rule construction to the first `MatchReady` for its epoch.
//! Typing starts as soon as sorting is requested so the first keys can overlap the sort.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, unbounded};
use ned_base::budget::bench_report;
use ned_base::{CpuBudget, PoolConfig};
use ned_match::{
    Coordinator, InputEnd, ItemBatch, ItemKind, MatchPool, MatchReady, PatternConfig, PostRules,
};
use ned_platform::mem::resident_bytes;

const TYPED: [&str; 4] = ["share icons png", "lib py !test", "~shicpng", ",usi"];

/// Start each run with a fresh store to avoid cache hits from earlier runs.
const RUNS: usize = 5;

const WAIT: Duration = Duration::from_secs(30);

const ROOTS: [&str; 10] = [
    "/usr/share/icons/hicolor",
    "/usr/share/doc",
    "/usr/share/locale",
    "/usr/lib/python3.13/site-packages",
    "/usr/lib/python3.13/test",
    "/usr/include",
    "/usr/lib/x86_64-linux-gnu",
    "/usr/share/man/man3",
    "/usr/lib/node_modules",
    "/usr/share/texmf-dist/tex/latex",
];
const SYLLABLES: [&str; 30] = [
    "ka", "lib", "gtk", "wid", "get", "py", "con", "sole", "shi", "cp", "ng", "ui", "set", "test", "mo",
    "re", "da", "ta", "net", "x", "q", "ver", "ti", "co", "Py", "Gtk", "Qt", "Core", "X", "README",
];
const FOREIGN: [&str; 4] = ["übersetzung", "café", "日本語", "Ärger"];
const SIZES: [&str; 6] = ["16x16", "22x22", "48x48", "scalable", "256x256", "apps"];
const EXTENSIONS: [&str; 12] = [
    ".png", ".svg", ".py", ".pyc", ".h", ".so", ".html", ".mo", ".gz", ".js", ".tex", "",
];

struct Paths(u64);

impl Paths {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn word(&mut self, out: &mut String) {
        for _ in 0..1 + self.next(3) {
            out.push_str(SYLLABLES[self.next(SYLLABLES.len())]);
        }
    }

    fn path(&mut self) -> String {
        let mut path = String::from(ROOTS[self.next(ROOTS.len())]);
        if path.contains("icons") {
            path.push('/');
            path.push_str(SIZES[self.next(SIZES.len())]);
        }
        for _ in 0..self.next(4) {
            path.push('/');
            self.word(&mut path);
            if self.next(4) == 0 {
                path.push('-');
                self.word(&mut path);
            }
        }
        path.push('/');
        if self.next(500) == 0 {
            path.push_str(FOREIGN[self.next(FOREIGN.len())]);
        }
        self.word(&mut path);
        if self.next(3) == 0 {
            path.push('_');
            self.word(&mut path);
        }
        path.push_str(EXTENSIONS[self.next(EXTENSIONS.len())]);
        path
    }
}

fn depth(path: &str) -> u16 {
    u16::try_from(path.matches('/').count()).unwrap_or(u16::MAX)
}

fn paths(count: usize) -> Vec<String> {
    let mut paths = Paths(0x2545_f491_4f6c_dd1d);
    (0..count).map(|_| paths.path()).collect()
}

struct Workload {
    items: Vec<String>,
    kind: ItemKind<'static>,
    config: PatternConfig,
    queries: &'static [&'static str],
    default: &'static str,
}

/// Keep the B11 and B17 inputs stable. The generator never emits the directory itself.
fn gate(count: usize) -> Workload {
    Workload {
        items: paths(count),
        kind: ItemKind::Text,
        config: PatternConfig::default(),
        queries: &TYPED,
        default: "/usr/share/doc",
    }
}

fn session(pool: &Arc<MatchPool>, workload: &Workload) -> (Coordinator, Receiver<MatchReady>) {
    let (ready, published) = unbounded();
    let coordinator = Coordinator::spawn(Arc::clone(pool), workload.config.clone(), move |r| {
        let _ = ready.send(r);
    })
    .expect("the coordinator starts");
    let sink = coordinator.sink();
    for slice in workload.items.chunks(4_096) {
        let mut buckets: Vec<ItemBatch> = Vec::new();
        for item in slice {
            let bucket = u32::from(depth(item));
            match buckets.iter_mut().find(|batch| batch.bucket() == bucket) {
                Some(batch) => batch.push_as(item, workload.kind),
                None => {
                    let mut batch = ItemBatch::in_bucket(bucket);
                    batch.push_as(item, workload.kind);
                    buckets.push(batch);
                }
            }
        }
        for batch in buckets {
            sink.push(batch).expect("the coordinator runs");
        }
    }
    while published.recv_timeout(WAIT).expect("a snapshot").rows < workload.items.len() {}
    (coordinator, published)
}

fn type_queries(
    workload: &Workload,
    coordinator: &Coordinator,
    published: &Receiver<MatchReady>,
) -> Vec<Duration> {
    coordinator.end_input(InputEnd::SortBuckets);
    let mut latencies = Vec::new();
    for &query in workload.queries {
        for end in query.char_indices().map(|(at, c)| at + c.len_utf8()) {
            let input = &query[..end];
            let start = Instant::now();
            let rules = PostRules::input_first(input, true, Some(workload.default));
            let epoch = coordinator.set_query(input, rules);
            while published.recv_timeout(WAIT).expect("a snapshot").epoch != epoch {}
            latencies.push(start.elapsed());
        }
    }
    latencies
}

fn slowest_key(workload: Workload) -> f64 {
    let budget = CpuBudget::new(PoolConfig::for_machine().cpu_permits);
    let pool = Arc::new(MatchPool::new(budget).expect("the pool starts"));
    let runs: Vec<Vec<Duration>> = (0..RUNS)
        .map(|_| {
            let (coordinator, published) = session(&pool, &workload);
            let latencies = type_queries(&workload, &coordinator, &published);
            coordinator.stop();
            latencies
        })
        .collect();
    let keys = runs[0].len();
    (0..keys)
        .map(|key| {
            let mut times: Vec<Duration> = runs.iter().map(|run| run[key]).collect();
            times.sort_unstable();
            times[RUNS / 2]
        })
        .max()
        .map_or(0.0, |slowest| slowest.as_secs_f64() * 1e3)
}

fn bytes_per_item(workload: Workload) -> f64 {
    let budget = CpuBudget::new(PoolConfig::for_machine().cpu_permits);
    let pool = Arc::new(MatchPool::new(budget).expect("the pool starts"));
    let before = resident_bytes().expect("the resident memory");
    let (coordinator, _published) = session(&pool, &workload);
    let after = resident_bytes().expect("the resident memory");
    coordinator.stop();
    after.saturating_sub(before) as f64 / workload.items.len() as f64
}

#[test]
#[ignore = "bench: cargo xtask bench --report B11"]
fn b11_picker_key_100k() {
    bench_report("B11", "picker_key_100k", slowest_key(gate(100_000)), "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B11"]
fn b11_picker_key_600k() {
    bench_report("B11", "picker_key_600k", slowest_key(gate(600_000)), "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B17"]
fn b17_matcher_per_item() {
    bench_report("B17", "matcher_per_item", bytes_per_item(gate(600_000)), "B");
}
