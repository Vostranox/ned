// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! In a side-by-side diff, selections and motions stay on the side where they start.
//! Rectangles and multiple selections bypass region shaping.

use std::ops::Range;

use ned_base::Pos;
use ned_text::Text;

use crate::buffer::Buffer;

/// Return one range per selected line in `within`, excluding line breaks and fillers.
/// Windows request visible lines only. Copy requests all lines and joins them with line breaks.
/// `None` gives the plain region.
pub type Shaper = fn(text: &Text, mark: Pos, head: Pos, within: Range<Pos>) -> Option<Vec<Range<Pos>>>;

/// Bound motions to the side containing `at`. `None` means the whole line.
/// Vertical motion keeps its side across lines that belong to neither side.
pub type LineBounds = fn(text: &Text, at: Pos, line: u32) -> Option<Range<Pos>>;

/// Vertical motions skip rows with no text on the starting side.
pub type Filler = fn(text: &Text, at: Pos, line: u32) -> bool;

#[derive(Clone, Copy, Debug)]
pub struct RegionShape {
    pub region: Shaper,
    pub line: LineBounds,
    pub filler: Filler,
}

/// A section list can highlight headings instead of the region. Copy still uses the region.
#[derive(Clone, Copy, Debug)]
pub struct RegionDrawn(pub fn(buffer: &Buffer, region: Range<Pos>) -> bool);

pub fn drawn(buffer: &Buffer, region: Range<Pos>) -> bool {
    buffer
        .ext
        .get::<RegionDrawn>()
        .is_none_or(|drawn| (drawn.0)(buffer, region))
}

pub fn shaped(buffer: &Buffer, mark: Pos, head: Pos, within: Range<Pos>) -> Option<Vec<Range<Pos>>> {
    let shape = buffer.ext.get::<RegionShape>()?;
    (shape.region)(buffer.text(), mark, head, within)
}

pub fn line_bounds(buffer: &Buffer, at: Pos, line: u32) -> Option<Range<Pos>> {
    let shape = buffer.ext.get::<RegionShape>()?;
    (shape.line)(buffer.text(), at, line)
}
