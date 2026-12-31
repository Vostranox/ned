// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The UI extracts visible terminal rows directly from `ned-term` through [`TermSource`].

use std::sync::Arc;
use std::time::Instant;

use ned_base::InputSeq;

use crate::input::KeyInput;
use crate::style::{Rgba, StyleId};
use crate::view::CursorShape;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extracted {
    Rows,
    /// Nothing changed, the output is held or the extraction failed: it keeps its rows.
    Same,
    /// The next extraction must pick up changes missed while the lock was busy.
    Busy,
}

pub trait TermSource: Send + Sync {
    /// Try the lock without waiting so a busy PTY cannot stall the UI.
    /// Copy dirty rows (all if `full`). Leave `out` unchanged on `Same` or `Busy`,
    /// even after a partial decode. Release the terminal lock before reading `CELLS_RAW`.
    fn extract(&self, out: &mut TermRows, full: bool) -> Extracted;

    /// Copy all rows without consuming the windows' pending updates.
    fn copy(&self, out: &mut TermRows) -> bool {
        self.extract(out, true) == Extracted::Rows
    }

    /// Earliest time to extract the current output. A later PTY read can release a repaint early.
    fn redraw_deadline(&self) -> Option<Instant> {
        None
    }

    /// Use cached input modes without locking. Return `true` even on a reported write
    /// refusal. Only unencoded keys fall back to normal dispatch.
    fn send_key(&self, k: &KeyInput) -> bool;

    /// Release the key sent by input `press`. Return `false` to pass it to the core for retry.
    fn release_key(&self, _press: InputSeq) -> bool {
        false
    }

    /// Use the paste encoder for text containing a line feed or carriage return.
    /// The encoder honours the program's bracketed paste mode.
    fn send_text(&self, s: &str);
}

pub type TermHandle = Arc<dyn TermSource>;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct CellFlags: u16 {
        const BOLD = 1;
        const ITALIC = 1 << 1;
        const UNDERLINE = 1 << 2;
        /// Foreground and background swapped (already applied to the colours).
        const INVERSE = 1 << 3;
        const DIM = 1 << 4;
        const STRIKE = 1 << 5;
        /// The first half of a wide character.
        const WIDE = 1 << 6;
        /// The second half of a wide character: draw nothing.
        const SPACER = 1 << 7;
        const HYPERLINK = 1 << 8;
        const INVISIBLE = 1 << 9;
        /// `ch` is the first code point only; the cluster is in [`TermRows::clusters`].
        const CLUSTER = 1 << 10;
    }
}

/// One cell with resolved colours (palette and OSC overrides applied by the engine).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TermCell {
    pub ch: char,
    pub fg: Rgba,
    pub bg: Rgba,
    pub flags: CellFlags,
}

impl Default for TermCell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: Rgba::default(),
            bg: Rgba::default(),
            flags: CellFlags::empty(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TermCursor {
    pub col: u16,
    pub row: u16,
    /// Whether the position belongs to this viewport, even when the cursor is hidden.
    pub in_viewport: bool,
    pub visible: bool,
    pub shape: CursorShape,
    /// The program's OSC 12 colour, else the theme's terminal cursor colour. In copy state ned
    /// uses the `cursor` face's colour. `None` selects the default foreground.
    pub color: Option<Rgba>,
}

impl Default for TermCursor {
    fn default() -> Self {
        Self {
            col: 0,
            row: 0,
            in_viewport: true,
            visible: true,
            shape: CursorShape::Box,
            color: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TermRows {
    pub cols: u16,
    pub rows: u16,
    /// `rows × cols` cells, row-major.
    pub cells: Vec<TermCell>,
    /// Per row: the grapheme clusters of [`CellFlags::CLUSTER`] cells, by column.
    pub clusters: Vec<Vec<(u16, Box<str>)>>,
    /// Per row: rewritten by the last extraction (consumed by the renderer).
    pub dirty: Vec<bool>,
    pub default_fg: Rgba,
    pub default_bg: Rgba,
    pub cursor: TermCursor,
}

impl TermRows {
    /// Keep the prompt in a bottom-anchored preview even while the program hides the cursor.
    pub fn preview_top(&self, height: u16) -> u16 {
        let top = self.rows.saturating_sub(height);
        if self.cursor.in_viewport && self.cursor.row <= top {
            self.cursor.row.saturating_add(1).saturating_sub(height)
        } else {
            top
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        if (self.cols, self.rows) == (cols, rows) {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.cells = vec![TermCell::default(); usize::from(cols) * usize::from(rows)];
        self.clusters = vec![Vec::new(); usize::from(rows)];
        self.dirty = vec![true; usize::from(rows)];
    }

    fn row_range(&self, y: u16) -> std::ops::Range<usize> {
        let cols = usize::from(self.cols);
        let start = usize::from(y) * cols;
        start..start + cols
    }

    pub fn row(&self, y: u16) -> &[TermCell] {
        self.cells.get(self.row_range(y)).unwrap_or_default()
    }

    pub fn row_mut(&mut self, y: u16) -> &mut [TermCell] {
        let range = self.row_range(y);
        self.cells.get_mut(range).unwrap_or_default()
    }

    /// The plain text of row `y`: clusters expanded, spacers skipped, trailing blanks trimmed.
    pub fn row_text(&self, y: u16) -> String {
        self.row_prefix(y, self.cols)
    }

    pub fn row_prefix(&self, y: u16, cols: u16) -> String {
        let mut text = self.row_cells(y, 0, cols);
        text.truncate(text.trim_end().len());
        text
    }

    /// Text of the cells in `from..cols`, expanding clusters and keeping trailing spaces.
    pub fn row_cells(&self, y: u16, from: u16, cols: u16) -> String {
        let clusters = self.clusters.get(usize::from(y));
        let mut text = String::new();
        for (x, cell) in self
            .row(y)
            .iter()
            .take(usize::from(cols))
            .enumerate()
            .skip(usize::from(from))
        {
            if cell.flags.contains(CellFlags::SPACER)
                || (cell.flags.contains(CellFlags::WIDE) && x + 1 == usize::from(cols) && cols < self.cols)
            {
                continue;
            }
            let cluster = cell
                .flags
                .contains(CellFlags::CLUSTER)
                .then(|| clusters?.iter().find(|(cx, _)| usize::from(*cx) == x))
                .flatten();
            match cluster {
                Some((_, g)) => text.push_str(g),
                None => text.push(cell.ch),
            }
        }
        text
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TermState {
    #[default]
    Char,
    Copy,
    Passthrough,
    /// The program exited; the view is in copy state with a footer.
    Exited,
}

/// A range of grid cells in reading order: `start` inclusive, `end` exclusive, as (row, column).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CellRange {
    pub start: (u16, u16),
    pub end: (u16, u16),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TermOverlay {
    /// ned's cursor in copy state, the only one drawn then.
    pub cursor: Option<TermCursor>,
    pub marks: Vec<(CellRange, StyleId)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_text_expands_clusters_and_skips_spacers() {
        let mut rows = TermRows::default();
        rows.resize(6, 1);
        let line = rows.row_mut(0);
        line[0].ch = 'a';
        line[1] = TermCell {
            ch: '本',
            flags: CellFlags::WIDE,
            ..TermCell::default()
        };
        line[2].flags = CellFlags::SPACER;
        line[3] = TermCell {
            ch: '👍',
            flags: CellFlags::CLUSTER,
            ..TermCell::default()
        };
        rows.clusters[0].push((3, "👍🏽".into()));
        assert_eq!(rows.row_text(0), "a本👍🏽");
        assert_eq!(rows.row_cells(0, 3, 5), "👍🏽 ");
        assert_eq!(
            rows.row_prefix(0, 2),
            "a",
            "a cropped wide glyph stays inside its pane"
        );
        assert_eq!(rows.row_prefix(0, 3), "a本");
        assert_eq!(rows.row_prefix(0, 4), "a本👍🏽");
    }
}
