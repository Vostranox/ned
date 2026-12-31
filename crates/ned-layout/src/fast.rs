// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Printable ASCII without decorations that move breaks takes one cell per byte.
//! Word breaks must agree with [`break_rows`](crate::breaks::break_rows).

use smallvec::SmallVec;

use crate::breaks::{Measure, RowSpan};
use crate::conv::u32_of;
use crate::params::WrapMode;

/// The branchless fold over each chunk lets the compiler vectorize the range check.
pub fn is_plain_ascii(bytes: &[u8]) -> bool {
    bytes.chunks(64).all(|chunk| {
        chunk
            .iter()
            .fold(true, |ok, &b| ok & (b.wrapping_sub(0x20) < 0x5f))
    })
}

/// `from` and the next row start are offsets in `text`. Spans are line-relative,
/// with `text[0]` at byte `base` and logical x `base_lx`.
pub fn rows_from(
    text: &[u8],
    from: usize,
    m: &Measure,
    base: u32,
    base_lx: u64,
    max_rows: usize,
    out: &mut SmallVec<[RowSpan; 2]>,
) -> Option<usize> {
    let wrap = m.wrap();
    let mut start = from;
    for _ in 0..max_rows {
        let next = if wrap == WrapMode::None {
            None
        } else {
            next_row(text, start, m.cols(), wrap)
        };
        let end = next.unwrap_or(text.len());
        let mut cells = u32_of(end - start);
        if wrap == WrapMode::None {
            cells = cells.min(m.cols());
        }
        out.push(RowSpan {
            first_elem: base + u32_of(start),
            start: base + u32_of(start),
            lead: 0,
            start_lx: base_lx + start as u64,
            cells,
        });
        start = next?;
    }
    Some(start)
}

fn next_row(text: &[u8], start: usize, cols: u32, wrap: WrapMode) -> Option<usize> {
    let cols = cols.max(1) as usize;
    if text.len() - start <= cols {
        return None;
    }
    // Include the first byte that won't fit. It may start a word exactly at the edge.
    let edge = start + cols;
    if wrap == WrapMode::Word
        && let Some(p) = (start + 1..=edge)
            .rev()
            .find(|&p| text[p - 1] == b' ' && text[p] != b' ')
    {
        return Some(p);
    }
    Some(edge)
}
