// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Commit graph arms meet at edge midpoints or corners. The frame carries each cell as a
//! private-use character so the overlay leaves the original git text available for copying.

use bitflags::bitflags;

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct GraphCell: u16 {
        const UP = 1;
        const DOWN = 1 << 1;
        const LEFT = 1 << 2;
        const RIGHT = 1 << 3;
        const UP_LEFT = 1 << 4;
        const UP_RIGHT = 1 << 5;
        const DOWN_LEFT = 1 << 6;
        const DOWN_RIGHT = 1 << 7;
        /// Along the bottom edge (git's `_`).
        const BOTTOM = 1 << 8;
        const NODE = 1 << 9;
    }
}

/// A cell's flags are its offset from the start of Supplementary Private Use Area-B.
const BASE: u32 = 0x10_0000;

impl GraphCell {
    pub fn to_char(self) -> char {
        char::from_u32(BASE + u32::from(self.bits())).unwrap_or(' ')
    }

    pub fn of_char(c: char) -> Option<GraphCell> {
        let bits = u32::from(c).checked_sub(BASE)?;
        GraphCell::from_bits(u16::try_from(bits).ok()?)
    }

    pub fn fallback(self) -> char {
        if self.contains(GraphCell::NODE) {
            '*'
        } else if self.intersects(GraphCell::UP | GraphCell::DOWN) {
            '|'
        } else if self.intersects(GraphCell::UP_RIGHT | GraphCell::DOWN_LEFT) {
            '/'
        } else if self.intersects(GraphCell::UP_LEFT | GraphCell::DOWN_RIGHT) {
            '\\'
        } else if self.contains(GraphCell::BOTTOM) {
            '_'
        } else if self.intersects(GraphCell::LEFT | GraphCell::RIGHT) {
            '-'
        } else {
            ' '
        }
    }
}
