// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::budget::bench_report;
use ned_base::{FaceId, NamespaceId, Payload, Pos};
use ned_text::{
    AnchorTree, ChangeSet, DecorKind, DecorScope, DecorStore, Decoration, Gravity, IntervalTree, Keep,
};

const ENTRIES: usize = 100_000;

const TEXT: usize = 2_000_000;

const EDITS: usize = 20_000;

const RUNS: usize = 7;

const BULK: usize = 10_000;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % n as u64).unwrap_or(0)
    }
}

fn edits(rng: &mut Rng) -> Vec<ChangeSet> {
    let mut len = TEXT;
    (0..EDITS)
        .map(|i| {
            let mut b = ChangeSet::builder(len);
            let at = rng.below(len);
            if i % 2 == 0 {
                b.insert(at, "x");
                len += 1;
            } else {
                b.delete(at..at + 1);
                len -= 1;
            }
            b.build()
        })
        .collect()
}

/// Median microseconds per edit.
fn per_edit(mut run: impl FnMut() -> Duration) -> f64 {
    let mut times: Vec<Duration> = (0..RUNS).map(|_| run()).collect();
    times.sort();
    times[RUNS / 2].as_secs_f64() * 1e6 / EDITS as f64
}

#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_anchor_update_100k() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut tree = AnchorTree::new();
    for i in 0..ENTRIES {
        let gravity = if i % 2 == 0 { Gravity::Left } else { Gravity::Right };
        tree.create(rng.below(TEXT), gravity);
    }
    let us = per_edit(|| {
        let edits = edits(&mut rng);
        let mut tree = tree.clone();
        let start = Instant::now();
        for cs in &edits {
            tree.apply(black_box(cs));
        }
        let took = start.elapsed();
        assert_eq!(black_box(&tree).len(), ENTRIES);
        took
    });
    bench_report("B25", "anchor_update_100k", us, "us");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_interval_update_100k() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut tree = IntervalTree::new();
    for i in 0..ENTRIES {
        let start = rng.below(TEXT);
        let gravity = |bit: usize| {
            if i >> bit & 1 == 0 {
                Gravity::Left
            } else {
                Gravity::Right
            }
        };
        tree.insert(start..start + rng.below(80), (gravity(0), gravity(1)), i);
    }
    let us = per_edit(|| {
        let edits = edits(&mut rng);
        let mut tree = tree.clone();
        let start = Instant::now();
        for cs in &edits {
            tree.apply(black_box(cs), |_, _| Keep::Keep);
        }
        let took = start.elapsed();
        assert_eq!(black_box(&tree).len(), ENTRIES);
        took
    });
    bench_report("B25", "interval_update_100k", us, "us");
}

/// Long intervals model folds and sections. Every edit inside one changes its length.
#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_interval_update_mixed_100k() {
    let mut rng = Rng(0x0f1e_2d3c_4b5a_6978);
    let mut tree = IntervalTree::new();
    for i in 0..ENTRIES {
        let start = rng.below(TEXT);
        let len = if i % 100 == 0 {
            rng.below(50_000)
        } else {
            rng.below(80)
        };
        let gravity = |bit: usize| {
            if i >> bit & 1 == 0 {
                Gravity::Left
            } else {
                Gravity::Right
            }
        };
        tree.insert(start..start + len, (gravity(0), gravity(1)), i);
    }
    let us = per_edit(|| {
        let edits = edits(&mut rng);
        let mut tree = tree.clone();
        let start = Instant::now();
        for cs in &edits {
            tree.apply(black_box(cs), |_, _| Keep::Keep);
        }
        let took = start.elapsed();
        assert_eq!(black_box(&tree).len(), ENTRIES);
        took
    });
    bench_report("B25", "interval_update_mixed_100k", us, "us");
}

/// After a deletion collapses the anchors, typing should move each gravity group as a unit.
#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_anchor_update_grouped_100k() {
    const AT: Pos = 1_000;
    let mut rng = Rng(0x1357_9bdf_2468_ace0);
    let mut tree = AnchorTree::new();
    for i in 0..ENTRIES {
        let gravity = if i % 2 == 0 { Gravity::Left } else { Gravity::Right };
        tree.create(AT + rng.below(ENTRIES), gravity);
    }
    let mut b = ChangeSet::builder(TEXT);
    b.delete(AT..AT + ENTRIES);
    tree.apply(&b.build());
    let len = TEXT - ENTRIES;
    let typing: Vec<ChangeSet> = (0..EDITS)
        .map(|i| {
            let mut b = ChangeSet::builder(len + i % 2);
            if i % 2 == 0 {
                b.insert(AT, "x");
            } else {
                b.delete(AT..AT + 1);
            }
            b.build()
        })
        .collect();
    let us = per_edit(|| {
        let mut tree = tree.clone();
        let start = Instant::now();
        for cs in &typing {
            tree.apply(black_box(cs));
        }
        let took = start.elapsed();
        assert_eq!(black_box(&tree).len(), ENTRIES);
        took
    });
    bench_report("B25", "anchor_update_grouped_100k", us, "us");
}

/// Sort before timing because providers deliver highlights in start order.
fn highlights(rng: &mut Rng) -> Vec<Decoration> {
    let mut starts: Vec<Pos> = (0..BULK).map(|_| rng.below(TEXT)).collect();
    starts.sort_unstable();
    starts
        .into_iter()
        .enumerate()
        .map(|(i, start)| Decoration {
            range: start..start + 1 + rng.below(30),
            kind: DecorKind::Highlight {
                face: FaceId(u32::try_from(i % 24).unwrap_or(0)),
            },
            priority: 0,
            scope: DecorScope::Buffer,
            gravity: (Gravity::Right, Gravity::Left),
            evaporate: true,
            data: None,
        })
        .collect()
}

#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_decoration_bulk_10k() {
    let ms = bulk_replace(|_| None);
    bench_report("B25", "decoration_bulk_10k", ms, "ms");
}

/// Adding data forces each highlight into storage with an id.
#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_decoration_bulk_data_10k() {
    let data: Payload = Arc::new(7_u32);
    let ms = bulk_replace(|_| Some(Arc::clone(&data)));
    bench_report("B25", "decoration_bulk_data_10k", ms, "ms");
}

fn bulk_replace(data: impl Fn(usize) -> Option<Payload>) -> f64 {
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let ns = NamespaceId(3);
    let with_data = |rng: &mut Rng| -> Vec<Decoration> {
        highlights(rng)
            .into_iter()
            .enumerate()
            .map(|(i, d)| Decoration { data: data(i), ..d })
            .collect()
    };
    let mut store = DecorStore::new();
    store.replace(ns, None, with_data(&mut rng));
    let mut times: Vec<Duration> = (0..RUNS)
        .map(|_| {
            let next = with_data(&mut rng);
            let start = Instant::now();
            store.replace(ns, None, black_box(next));
            let took = start.elapsed();
            assert_eq!(black_box(&store).len(), BULK);
            took
        })
        .collect();
    times.sort();
    times[RUNS / 2].as_secs_f64() * 1e3
}
