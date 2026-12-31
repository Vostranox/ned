// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The global row index counts text rows before folds, virtual rows and fillers.
//! Build it off the core and UI threads because it visits every line.
//! Redisplay starts at the top anchor and needs no global counts.

use std::ops::Range;

use ned_base::CancelToken;

use crate::cache::LineCache;
use crate::conv::u32_of;
use crate::params::LayoutParams;
use crate::view::Doc;

const CANCEL_EVERY: u32 = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowIndex {
    rows: Vec<u32>,
    /// The Fenwick tree of `rows`, one-based: `tree[i]` sums the `i & i.wrapping_neg()` lines that end
    /// with line `i - 1`.
    tree: Vec<u64>,
}

impl Default for RowIndex {
    fn default() -> RowIndex {
        RowIndex::from_rows(Vec::new())
    }
}

impl RowIndex {
    /// Use a dedicated cache so the full scan does not evict the view's row counts.
    pub fn build(
        doc: &Doc<'_>,
        params: &LayoutParams,
        cache: &mut LineCache,
        cancel: &CancelToken,
    ) -> Option<RowIndex> {
        let lines = doc.lines();
        let mut rows = Vec::with_capacity(usize::try_from(lines).unwrap_or(0));
        for line in 0..lines {
            if line % CANCEL_EVERY == 0 && cancel.is_cancelled() {
                return None;
            }
            rows.push(cache.rows(doc, params, line));
        }
        Some(RowIndex::from_rows(rows))
    }

    pub fn from_rows(mut rows: Vec<u32>) -> RowIndex {
        for count in &mut rows {
            *count = (*count).max(1);
        }
        let tree = fenwick(&rows);
        RowIndex { rows, tree }
    }

    pub fn lines(&self) -> u32 {
        u32_of(self.rows.len())
    }

    pub fn total(&self) -> u64 {
        self.before(self.rows.len())
    }

    pub fn rows_of(&self, line: u32) -> Option<u32> {
        self.rows.get(usize::try_from(line).ok()?).copied()
    }

    /// A line past the last one starts after every row.
    pub fn row_of(&self, line: u32, sub: u32) -> u64 {
        let at = usize::try_from(line).unwrap_or(usize::MAX).min(self.rows.len());
        let within = self.rows.get(at).map_or(0, |rows| sub.min(rows - 1));
        self.before(at) + u64::from(within)
    }

    /// Returns (line, row within line), clamped to the last row or `(0, 0)` if empty.
    pub fn line_at(&self, row: u64) -> (u32, u32) {
        if self.rows.is_empty() {
            return (0, 0);
        }
        let mut left = row.min(self.total() - 1);
        // The Fenwick descent: the most lines whose rows together stay at or below `row`.
        let mut at = 0;
        let mut step = self.tree.len().next_power_of_two();
        while step > 0 {
            let next = at + step;
            if next < self.tree.len() && self.tree[next] <= left {
                at = next;
                left -= self.tree[next];
            }
            step /= 2;
        }
        (u32_of(at), u32::try_from(left).unwrap_or(u32::MAX))
    }

    pub fn set(&mut self, line: u32, rows: u32) {
        let Some(at) = usize::try_from(line).ok().filter(|at| *at < self.rows.len()) else {
            return;
        };
        let rows = rows.max(1);
        let old = std::mem::replace(&mut self.rows[at], rows);
        let mut i = at + 1;
        while i < self.tree.len() {
            self.tree[i] = self.tree[i] - u64::from(old) + u64::from(rows);
            i += i & i.wrapping_neg();
        }
    }

    pub fn splice(&mut self, lines: Range<u32>, rows: &[u32]) {
        let len = self.rows.len();
        let clamp = |line: u32| usize::try_from(line).unwrap_or(usize::MAX).min(len);
        let start = clamp(lines.start);
        let end = clamp(lines.end).max(start);
        self.rows
            .splice(start..end, rows.iter().map(|count| (*count).max(1)));
        self.rebuild_from(start);
    }

    /// Nodes through `start` still sum only untouched lines. Feed their prefix sums
    /// into parents in the suffix before summing the suffix.
    fn rebuild_from(&mut self, start: usize) {
        self.tree.truncate(start + 1);
        self.tree
            .extend(self.rows[start..].iter().map(|count| u64::from(*count)));
        let len = self.tree.len();
        let mut i = start;
        while i > 0 {
            let parent = i + (i & i.wrapping_neg());
            if parent < len {
                self.tree[parent] += self.tree[i];
            }
            i -= i & i.wrapping_neg();
        }
        for i in start + 1..len {
            let parent = i + (i & i.wrapping_neg());
            if parent < len {
                self.tree[parent] += self.tree[i];
            }
        }
    }

    /// Returns the start and length of the thumb in pixels.
    pub fn thumb(&self, (top, top_sub): (u32, u32), shown: u32, track: u32, least: u32) -> (u32, u32) {
        let total = self.total().max(1);
        let shown = u64::from(shown).min(total);
        if shown >= total {
            return (0, track);
        }
        let track_px = u64::from(track);
        let len = (track_px * shown / total).max(u64::from(least)).min(track_px);
        let first = self.row_of(top, top_sub).min(total - shown);
        let start = u128::from(track_px - len) * u128::from(first) / u128::from(total - shown);
        (
            u32::try_from(start).unwrap_or(track),
            u32::try_from(len).unwrap_or(track),
        )
    }

    pub fn line_at_track(&self, y: u32, track: u32) -> u32 {
        let y = u64::from(y.min(track.saturating_sub(1)));
        let row = u128::from(self.total()) * u128::from(y) / u128::from(track.max(1));
        self.line_at(u64::try_from(row).unwrap_or(u64::MAX)).0
    }

    fn before(&self, lines: usize) -> u64 {
        let mut i = lines.min(self.rows.len());
        let mut sum = 0;
        while i > 0 {
            sum += self.tree[i];
            i -= i & i.wrapping_neg();
        }
        sum
    }
}

fn fenwick(rows: &[u32]) -> Vec<u64> {
    let mut tree = Vec::with_capacity(rows.len() + 1);
    tree.push(0);
    tree.extend(rows.iter().map(|count| u64::from(*count)));
    for i in 1..tree.len() {
        let parent = i + (i & i.wrapping_neg());
        if parent < tree.len() {
            tree[parent] += tree[i];
        }
    }
    tree
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walk(index: &RowIndex) -> Vec<(u32, u32)> {
        (0..index.total()).map(|row| index.line_at(row)).collect()
    }

    #[test]
    fn a_large_index_keeps_the_thumb_on_the_track() {
        let n = u32::MAX;
        let index = RowIndex::from_rows(vec![n; 3]);
        assert_eq!(index.thumb((2, n - 1), 1, n, 1), (n - 1, 1));
        assert_eq!(index.line_at_track(n - 1, n), 2);
    }

    #[test]
    fn rows_sum_and_are_found_both_ways() {
        let index = RowIndex::from_rows(vec![1, 3, 0, 2, 1]);
        assert_eq!(index.lines(), 5);
        assert_eq!(index.total(), 8, "an empty line still shows a row");
        assert_eq!(index.row_of(0, 0), 0);
        assert_eq!(index.row_of(1, 2), 3);
        assert_eq!(index.row_of(1, 9), 3, "kept within the line's rows");
        assert_eq!(index.row_of(3, 0), 5);
        assert_eq!(index.row_of(9, 0), 8, "past the last line");
        assert_eq!(
            walk(&index),
            [(0, 0), (1, 0), (1, 1), (1, 2), (2, 0), (3, 0), (3, 1), (4, 0)]
        );
        assert_eq!(index.line_at(100), (4, 0), "past the end: the last row");
        assert_eq!(RowIndex::default().line_at(3), (0, 0));
        for line in 0..index.lines() {
            assert_eq!(index.line_at(index.row_of(line, 0)), (line, 0));
        }
    }

    #[test]
    fn splices_anywhere_keep_the_sums_a_build_makes() {
        let mut seed = 0x2545_f491_u64;
        let mut next = |below: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % below.max(1)
        };
        let mut counts: Vec<u32> = (0..97).map(|_| 1 + next(4) as u32).collect();
        let mut index = RowIndex::from_rows(counts.clone());
        for _ in 0..400 {
            let len = counts.len() as u64;
            let start = next(len + 1) as usize;
            let end = start + next(len + 1 - start as u64).min(5) as usize;
            let new: Vec<u32> = (0..next(7)).map(|_| 1 + next(4) as u32).collect();
            counts.splice(start..end, new.iter().copied());
            index.splice(start as u32..end as u32, &new);
            assert_eq!(index, RowIndex::from_rows(counts.clone()));
        }
        index.splice(index.lines()..index.lines(), &[2, 3]);
        counts.extend([2, 3]);
        assert_eq!(index, RowIndex::from_rows(counts), "an append");
    }
}
