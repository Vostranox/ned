// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Undo, merging and pruning share the 16 ms core batch budget. Merges also have 0.5 ms per key.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ned_base::budget::bench_report;
use ned_base::{InvocationId, Pos, Version};
use ned_text::{
    ChangeSet, Committed, HistoryPolicy, MergeKey, NodeIx, SelectionSet, Text, UndoLimits, UndoTree,
};

const RUNS: usize = 5;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % n as u64).unwrap_or(0)
    }
}

struct Buffer {
    text: Text,
    version: Version,
    tree: UndoTree,
}

impl Buffer {
    fn new(text: &str, limits: UndoLimits) -> Self {
        Self {
            text: Text::from(text),
            version: Version::ZERO,
            tree: UndoTree::new(HistoryPolicy::Record, limits),
        }
    }

    fn commit(&mut self, at: std::ops::Range<Pos>, s: &str, key: Option<MergeKey>) -> NodeIx {
        let mut b = ChangeSet::builder(self.text.len());
        b.replace(at.clone(), s);
        let cs = b.build();
        let inverse = cs.apply(&mut self.text);
        self.version = self.version.next();
        let sels = |p| SelectionSet::new(p).snapshot();
        let committed = Committed {
            changes: Arc::new(cs),
            inverse: Arc::new(inverse),
            spans: Vec::new(),
            version: self.version,
            command: None,
            time: SystemTime::UNIX_EPOCH,
        };
        self.tree
            .record(committed, key, sels(at.start), sels(at.start + s.len()))
            .expect("recorded")
    }
}

fn median(mut run: impl FnMut() -> Duration) -> Duration {
    let mut times: Vec<Duration> = (0..RUNS).map(|_| run()).collect();
    times.sort();
    times[RUNS / 2]
}

#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_undo_plan_across_16k() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut buf = Buffer::new(&"x".repeat(100_000), UndoLimits::default());
    for _ in 0..16_000 {
        let at = rng.below(buf.text.len() + 1);
        buf.commit(at..at, "y", None);
    }
    let took = median(|| {
        let start = Instant::now();
        let plan = buf.tree.plan_goto(black_box(NodeIx(0)));
        let took = start.elapsed();
        assert_eq!(plan.changes.len_after(), 100_000);
        took
    });
    bench_report("B25", "undo_plan_across_16k", took.as_secs_f64() * 1e3, "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_undo_segment_merge_32k() {
    const SEGMENTS: usize = 32_000;
    let took = median(|| {
        let mut buf = Buffer::new("", UndoLimits::default());
        let key = Some(MergeKey::Invocation(InvocationId(1), 0));
        let start = Instant::now();
        for _ in 0..SEGMENTS {
            let end = buf.text.len();
            black_box(buf.commit(end..end, "0123456789abcdef", key));
        }
        start.elapsed()
    });
    let us = took.as_secs_f64() * 1e6 / SEGMENTS as f64;
    bench_report("B25", "undo_segment_merge_32k", us, "us");
}

/// The newest edit qualifies, so one region undo should skip the rest of the history.
#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_undo_region_first_80k() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut buf = Buffer::new(&"line\n".repeat(20_000), UndoLimits::default());
    for _ in 0..80_000 {
        let at = rng.below(buf.text.len() + 1);
        buf.commit(at..at, "edit", None);
    }
    let end = buf.text.len();
    let at = buf.commit(end..end, "newest", None);
    let took = median(|| {
        let mut tree = buf.tree.clone();
        let start = Instant::now();
        let plan = tree.plan_region(black_box(end..end + 6), 1, false);
        let took = start.elapsed();
        assert!(plan.is_ok_and(|plan| plan.changes.len_after() == end));
        took
    });
    assert_ne!(at, NodeIx(0));
    bench_report("B25", "undo_region_first_80k", took.as_secs_f64() * 1e3, "ms");
}

/// Use the median to limit the effect of scheduler pauses on a busy machine.
#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_undo_prune_pass() {
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let mut buf = Buffer::new(&"text\n".repeat(20_000), UndoLimits::default());
    let block = "z".repeat(64);
    let mut passes: Vec<Duration> = Vec::new();
    for _ in 0..300_000 {
        let at = rng.below(buf.text.len() + 1);
        let before = buf.tree.bytes();
        let start = Instant::now();
        black_box(buf.commit(at..at, &block, None));
        let took = start.elapsed();
        if buf.tree.bytes() < before {
            passes.push(took);
        }
    }
    assert!(buf.tree.bytes() <= UndoLimits::default().max_bytes);
    assert!(buf.tree.node_count() < 200_000 && passes.len() > 5);
    passes.sort();
    let median = passes[passes.len() / 2];
    bench_report("B25", "undo_prune_pass", median.as_secs_f64() * 1e3, "ms");
}
