// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Aligned diff views for two-way comparisons and three-way merges.
//! Pad changed chunks below their last line and align equal chunks line by line.
//! For empty ranges, pad after the preceding line or before the first line.
//! Matching each chunk's height across views keeps scrolling in sync.
//! Fillers have no line number or cursor stop.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use smallvec::SmallVec;

static STAMPS: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Default)]
pub struct Fillers {
    before_first: u32,
    /// (line, rows) with rows > 0, sorted by line, one entry per line.
    after: Vec<(u32, u32)>,
    /// Copies share a stamp until the rows change.
    stamp: u64,
}

impl PartialEq for Fillers {
    fn eq(&self, other: &Self) -> bool {
        self.before_first == other.before_first && self.after == other.after
    }
}

impl Eq for Fillers {}

impl Fillers {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stamp(&self) -> u64 {
        self.stamp
    }

    /// Adds `rows` filler rows below `line` (above the first line when `None`).
    pub fn add(&mut self, line: Option<u32>, rows: u32) {
        if rows > 0 {
            let now = self.get(line);
            self.set(line, now + rows);
        }
    }

    pub fn set(&mut self, line: Option<u32>, rows: u32) {
        if self.get(line) == rows {
            return;
        }
        self.stamp = STAMPS.fetch_add(1, Ordering::Relaxed);
        let Some(line) = line else {
            self.before_first = rows;
            return;
        };
        let at = match self.after.last() {
            // Lines usually come in order.
            Some(&(last, _)) if last < line => self.after.len(),
            _ => self.after.partition_point(|(l, _)| *l < line),
        };
        match self.after.get_mut(at) {
            Some((l, n)) if *l == line && rows > 0 => *n = rows,
            Some((l, _)) if *l == line => {
                self.after.remove(at);
            }
            _ if rows > 0 => self.after.insert(at, (line, rows)),
            _ => {}
        }
    }

    fn get(&self, line: Option<u32>) -> u32 {
        line.map_or(self.before_first, |l| self.after(l))
    }

    pub fn after(&self, line: u32) -> u32 {
        let i = self.after.partition_point(|(l, _)| *l < line);
        match self.after.get(i) {
            Some(&(l, rows)) if l == line => rows,
            _ => 0,
        }
    }

    pub fn before_first(&self) -> u32 {
        self.before_first
    }

    pub fn total(&self) -> u32 {
        self.before_first + self.after.iter().map(|(_, rows)| rows).sum::<u32>()
    }

    pub fn is_empty(&self) -> bool {
        self.before_first == 0 && self.after.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chunk {
    pub sides: SmallVec<[Range<u32>; 3]>,
    /// Set only when all sides contain the same lines in the same order.
    pub equal: bool,
}

impl Chunk {
    pub fn pair(a: Range<u32>, b: Range<u32>) -> Self {
        Self {
            sides: SmallVec::from_iter([a, b]),
            equal: false,
        }
    }

    pub fn same(a: Range<u32>, b: Range<u32>) -> Self {
        Self {
            equal: true,
            ..Self::pair(a, b)
        }
    }
}

/// `rows(side, line)` counts wrapped and virtual rows, excluding fillers.
/// For equal chunks, `varying` must include every line whose row count may differ
/// between sides, including all lines when layout parameters differ.
pub fn align(
    chunks: &[Chunk],
    sides: usize,
    mut rows: impl FnMut(usize, u32) -> u32,
    mut varying: impl FnMut(usize, Range<u32>) -> Vec<u32>,
) -> Vec<Fillers> {
    let mut out = vec![Fillers::new(); sides];
    let mut own: SmallVec<[u32; 3]> = SmallVec::new();
    for chunk in chunks {
        if chunk.equal {
            align_equal(chunk, &mut out, &mut rows, &mut varying);
            continue;
        }
        own.clear();
        own.extend(
            chunk
                .sides
                .iter()
                .enumerate()
                .map(|(side, lines)| lines.clone().map(|line| rows(side, line)).sum::<u32>()),
        );
        let height = own.iter().copied().max().unwrap_or(0);
        for ((side, lines), &mine) in chunk.sides.iter().enumerate().zip(&own) {
            let below = if lines.is_empty() {
                lines.start.checked_sub(1)
            } else {
                Some(lines.end - 1)
            };
            if let Some(fillers) = out.get_mut(side) {
                fillers.add(below, height - mine);
            }
        }
    }
    out
}

fn align_equal(
    chunk: &Chunk,
    out: &mut [Fillers],
    rows: &mut impl FnMut(usize, u32) -> u32,
    varying: &mut impl FnMut(usize, Range<u32>) -> Vec<u32>,
) {
    let mut offsets: Vec<u32> = chunk
        .sides
        .iter()
        .enumerate()
        .flat_map(|(side, lines)| {
            let start = lines.start;
            varying(side, lines.clone())
                .into_iter()
                .map(move |line| line - start)
        })
        .collect();
    offsets.sort_unstable();
    offsets.dedup();
    let mut own: SmallVec<[u32; 3]> = SmallVec::new();
    for k in offsets {
        own.clear();
        own.extend(
            chunk
                .sides
                .iter()
                .enumerate()
                .map(|(side, lines)| rows(side, lines.start + k)),
        );
        let height = own.iter().copied().max().unwrap_or(0);
        for ((side, lines), &mine) in chunk.sides.iter().enumerate().zip(&own) {
            if let Some(fillers) = out.get_mut(side) {
                fillers.add(Some(lines.start + k), height - mine);
            }
        }
    }
}

pub fn chunks_from_hunks(hunks: &[(Range<u32>, Range<u32>)], lines_a: u32, lines_b: u32) -> Vec<Chunk> {
    let mut chunks = Vec::with_capacity(hunks.len() * 2 + 1);
    let (mut a, mut b) = (0, 0);
    let equal = |chunks: &mut Vec<Chunk>, a: u32, b: u32, to_a: u32, to_b: u32| {
        let n = to_a.saturating_sub(a).min(to_b.saturating_sub(b));
        if n > 0 {
            chunks.push(Chunk::same(a..a + n, b..b + n));
        }
    };
    for (ha, hb) in hunks {
        equal(&mut chunks, a, b, ha.start, hb.start);
        chunks.push(Chunk::pair(ha.clone(), hb.clone()));
        (a, b) = (ha.end, hb.end);
    }
    equal(&mut chunks, a, b, lines_a, lines_b);
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_lines_and_three_sides() {
        let chunks = [Chunk {
            sides: SmallVec::from_iter([0..1, 0..0, 0..2]),
            equal: false,
        }];
        let rows = |side: usize, _line: u32| if side == 0 { 3 } else { 1 };
        let fillers = align(&chunks, 3, rows, |_, _| Vec::new());
        assert_eq!(fillers[0].after(0), 0);
        assert_eq!(
            fillers[1].before_first(),
            3,
            "an empty range at the start: above the first line"
        );
        assert_eq!(fillers[2].after(1), 1);
    }

    #[test]
    fn equal_chunks_measure_only_the_lines_that_vary() {
        let chunks = chunks_from_hunks(&[], 100_000, 100_000);
        let mut asked = 0;
        let rows = |side: usize, line: u32| {
            asked += 1;
            if side == 1 && line == 40_000 { 3 } else { 1 }
        };
        let varying = |side: usize, lines: Range<u32>| {
            if side == 1 && lines.contains(&40_000) {
                vec![40_000]
            } else {
                Vec::new()
            }
        };
        let fillers = align(&chunks, 2, rows, varying);
        assert_eq!((fillers[0].after(40_000), fillers[1].total()), (2, 0));
        assert_eq!(asked, 2, "the varying line on both sides, nothing else");
    }
}
