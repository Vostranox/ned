// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only virtual rows marked with [`CursorRows`] can take the cursor. They are
//! read-only and unwrapped, as in a diff's inline display of old lines.

use std::ops::Range;
use std::sync::Arc;

use ned_base::Pos;
use ned_text::{CursorRows, Goal};

use crate::block::BlockRow;
use crate::build::virt::{block_at_row, cluster_spans, text_cells};
use crate::conv::u32_of;
use crate::motion::{goal_column, signed};
use crate::scroll::ScrollPolicy;
use crate::view::{Doc, Top, ViewLayout};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RowSpot {
    pub line: u32,
    /// The row in that block, its rows above the line first ([`Top::row`]).
    pub row: u32,
    /// The cell of the row's text the cursor is before (its end past the last).
    pub col: u32,
}

impl RowSpot {
    pub fn top(self) -> Top {
        Top {
            block: self.line,
            row: self.row,
            px: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Spot {
    Pos(Pos),
    Row(RowSpot),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorRow {
    pub rows: Arc<CursorRows>,
    pub index: u32,
    pub count: u32,
    /// The row's text before truncation.
    pub text: Arc<str>,
    pub indent: u32,
    /// Cursor rows never scroll horizontally. Stop at the ellipsis for cut text,
    /// the last cluster for an exact fit, or the text's end if a cell remains.
    pub reach: u32,
    pub above: bool,
}

impl CursorRow {
    pub fn cells(&self) -> u32 {
        text_cells(&self.text)
    }

    pub fn col_at(&self, x: u32) -> u32 {
        let x = x.saturating_sub(self.indent);
        let mut at = 0;
        for (_, w) in cluster_spans(&self.text) {
            if at + w > x {
                return at.min(self.reach);
            }
            at += w;
        }
        at.min(self.reach)
    }

    /// The row's source line. If the source lines outnumber the rows, the last row stands for the rest.
    pub fn lines(&self) -> Range<u32> {
        let lines = &self.rows.lines;
        let first = lines.start.saturating_add(self.index).min(lines.end);
        let rest = self.index + 1 == self.count && lines.len() > self.count as usize;
        let end = if rest { lines.end } else { first.saturating_add(1) };
        first..end.min(lines.end)
    }
}

fn reach(text: &str, max: u32) -> u32 {
    let room = max.saturating_sub(1);
    let mut used = 0;
    for (_, w) in cluster_spans(text) {
        if used + w > room {
            break;
        }
        used += w;
    }
    used
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RowMove {
    pub spot: Spot,
    pub goal: Goal,
    pub moved: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RowPaint {
    /// The primary cursor's row, where it is drawn in place of at its head.
    pub cursor: Option<RowSpot>,
    /// Endpoints may come in either order when the region extends onto a cursor row.
    pub region: Option<(Spot, Spot)>,
}

/// Display order by block, placement above/on/below the text, then position or row and column.
type Order = (u32, u8, u64);

impl ViewLayout {
    /// The virtual decoration at this display row, its row within that decoration and its placement.
    pub(crate) fn virtual_block_at(
        &mut self,
        doc: &Doc<'_>,
        line: u32,
        row: u32,
    ) -> Option<(crate::view::VirtualBlock, u32, bool)> {
        if doc.plain() {
            return None;
        }
        let (shape, what) = self.block_row(doc, line, row);
        let (above, mut n) = match what {
            BlockRow::Above(n) if shape.first == line => (true, n),
            BlockRow::Below(n) if shape.first == line => (false, n),
            _ => return None,
        };
        if above && line == 0 {
            n = n.checked_sub(doc.filler_rows().map_or(0, |f| f.before_first()))?;
        }
        let decos = self.decos(doc, line)?;
        let cols = self.text_cols();
        let blocks = if above { &decos.above } else { &decos.below };
        let (block, index) = block_at_row(blocks, n, cols)?;
        Some((block.clone(), index, above))
    }

    pub fn cursor_row(&mut self, doc: &Doc<'_>, line: u32, row: u32) -> Option<CursorRow> {
        let (block, index, above) = self.virtual_block_at(doc, line, row)?;
        let rows = block.cursor?;
        let shown = &block.rows[index as usize];
        let indent = u32::from(shown.indent);
        Some(CursorRow {
            rows,
            index,
            count: u32_of(block.rows.len()),
            text: Arc::clone(&shown.text.text),
            indent,
            reach: reach(&shown.text.text, self.text_cols().saturating_sub(indent)),
            above,
        })
    }

    pub fn first_cursor_row(&mut self, doc: &Doc<'_>, line: u32) -> Option<u32> {
        let info = self.block_info(doc, line);
        let virtual_rows = (0..info.above).chain(info.above + info.text..info.rows());
        virtual_rows
            .into_iter()
            .find(|&row| self.cursor_row(doc, line, row).is_some())
    }

    /// Return `None` for ordinary motion if the move neither starts on nor encounters a cursor row.
    pub fn move_rows(&mut self, doc: &Doc<'_>, from: Spot, goal: Option<Goal>, n: i32) -> Option<RowMove> {
        if doc.plain() {
            return None;
        }
        let (start, goal) = match from {
            Spot::Pos(p) => self.visual_goal(doc, p, goal),
            Spot::Row(s) => {
                let indent = self.cursor_row(doc, s.line, s.row).map_or(0, |r| r.indent);
                let x_cells = indent + s.col;
                (s.top(), goal.unwrap_or(Goal::Visual { x_cells }))
            }
        };
        let mut crossed = matches!(from, Spot::Row(_));
        let (mut at, mut moved) = (start, 0);
        while moved < n.unsigned_abs() {
            let Some(next) = self.row_stop_beside(doc, at, n > 0) else {
                break;
            };
            at = next;
            moved += 1;
            crossed |= self.cursor_row(doc, at.block, at.row).is_some();
        }
        if !crossed {
            return None;
        }
        let spot = match self.cursor_row(doc, at.block, at.row) {
            Some(row) => Spot::Row(RowSpot {
                line: at.block,
                row: at.row,
                col: row.col_at(goal_column(goal)),
            }),
            None => Spot::Pos(self.landing(doc, at, goal)),
        };
        Some(RowMove {
            spot,
            goal,
            moved: signed(moved, n),
        })
    }

    fn row_stop_beside(&mut self, doc: &Doc<'_>, t: Top, down: bool) -> Option<Top> {
        let mut t = t;
        loop {
            t = self.row_beside(doc, t, down)?;
            if self.is_stop_row(doc, t) || self.cursor_row(doc, t.block, t.row).is_some() {
                return Some(t);
            }
        }
    }

    /// Count a cursor row as one line. `None` defers to ordinary motion.
    pub fn move_lines(&mut self, doc: &Doc<'_>, from: Spot, n: i32) -> Option<Spot> {
        if doc.plain() {
            return None;
        }
        // From the start of the line, as the ordinary half page counts its lines.
        let mut at = match from {
            Spot::Pos(p) => {
                let line = doc.text().line_of(p.min(doc.len()));
                self.locate_px(doc, doc.text().line_range(line).start).0
            }
            Spot::Row(s) => s.top(),
        };
        let mut crossed = matches!(from, Spot::Row(_));
        for _ in 0..n.unsigned_abs() {
            let Some(next) = self.line_stop_beside(doc, at, n > 0) else {
                break;
            };
            at = next;
            crossed |= self.cursor_row(doc, at.block, at.row).is_some();
        }
        if !crossed {
            return None;
        }
        Some(match self.cursor_row(doc, at.block, at.row) {
            Some(_) => Spot::Row(RowSpot {
                line: at.block,
                row: at.row,
                col: 0,
            }),
            None => Spot::Pos(self.pos_for_goal(doc, at.block, at.row, Goal::Column(0))),
        })
    }

    fn line_stop_beside(&mut self, doc: &Doc<'_>, t: Top, down: bool) -> Option<Top> {
        let mut t = t;
        loop {
            t = self.row_beside(doc, t, down)?;
            let starts = matches!(
                self.block_row(doc, t.block, t.row).1,
                BlockRow::Text(0) | BlockRow::Placeholder
            );
            if (starts && self.is_stop_row(doc, t)) || self.cursor_row(doc, t.block, t.row).is_some() {
                return Some(t);
            }
        }
    }

    /// Search from the top when paging down and the bottom when paging up.
    /// A text stop ends the search with `None`.
    pub fn edge_cursor_row(&mut self, doc: &Doc<'_>, down: bool) -> Option<RowSpot> {
        let top = self.clamp_top(doc, self.top());
        let rows = i64::from(self.rows_built(doc, top).max(1));
        let (mut t, distance) = if down {
            (top, rows - 1)
        } else {
            self.move_top(doc, top, rows - 1)
        };
        for step in 0..=distance {
            if self.cursor_row(doc, t.block, t.row).is_some() {
                return Some(RowSpot {
                    line: t.block,
                    row: t.row,
                    col: 0,
                });
            }
            if step == distance || self.is_stop_row(doc, t) {
                return None;
            }
            t = self.row_beside(doc, t, down)?;
        }
        None
    }

    pub fn recenter_row(&mut self, doc: &Doc<'_>, spot: RowSpot) {
        self.fit_gutter(doc);
        let (top, _) = self.move_top(doc, spot.top(), -i64::from(self.rows() / 2));
        self.set_top(top);
        self.fit_gutter(doc);
        self.fit_row_pixels(doc, spot.top());
    }

    pub fn ensure_row_visible(&mut self, doc: &Doc<'_>, spot: RowSpot, policy: ScrollPolicy, margin: u32) {
        self.fit_gutter(doc);
        let (h, m) = (i64::from(self.rows()), i64::from(margin));
        let row = spot.top();
        let distance = self.rows_between(doc, self.top(), row, self.rows().saturating_add(1));
        let at = match distance {
            Some(d) if d >= m && d < h - m => return self.fit_row_pixels(doc, row),
            Some(d) if policy == ScrollPolicy::Conservative && d < m => m,
            Some(_) if policy == ScrollPolicy::Conservative => h - 1 - m,
            None if policy == ScrollPolicy::Conservative => {
                let below = (row.block, row.row) > (self.top().block, self.top().row);
                if below { h - 1 - m } else { m }
            }
            _ => h / 2,
        };
        let (top, _) = self.move_top(doc, row, -at.max(0));
        self.adjust_top(top);
        self.fit_gutter(doc);
        self.fit_row_pixels(doc, row);
    }

    pub fn shows_row(&mut self, doc: &Doc<'_>, spot: RowSpot) -> bool {
        self.row_is_shown(doc, spot.top())
    }

    fn order(&mut self, doc: &Doc<'_>, spot: Spot) -> Order {
        match spot {
            Spot::Pos(p) => (doc.text().line_of(p.min(doc.len())), 1, p as u64),
            Spot::Row(s) => {
                let side = if s.row < self.block_shape(doc, s.line).above {
                    0
                } else {
                    2
                };
                (s.line, side, (u64::from(s.row) << 32) | u64::from(s.col))
            }
        }
    }

    pub fn ordered(&mut self, doc: &Doc<'_>, ends: (Spot, Spot)) -> (Spot, Spot) {
        if self.order(doc, ends.1) < self.order(doc, ends.0) {
            (ends.1, ends.0)
        } else {
            ends
        }
    }

    /// The flag says whether the region continues past the row's end.
    pub fn region_on_row(
        &mut self,
        doc: &Doc<'_>,
        ends: (Spot, Spot),
        t: Top,
        cells: u32,
    ) -> Option<(Range<u32>, bool)> {
        let (start, end) = self.ordered(doc, ends);
        let on_row = |s: Spot| match s {
            Spot::Row(s) if (s.line, s.row) == (t.block, t.row) => Some(s.col),
            _ => None,
        };
        let row_start = RowSpot {
            line: t.block,
            row: t.row,
            col: 0,
        };
        let from = match on_row(start) {
            Some(col) => col.min(cells),
            None if self.order(doc, start) <= self.order(doc, Spot::Row(row_start)) => 0,
            None => return None,
        };
        let to = match on_row(end) {
            Some(col) => Some(col.min(cells)),
            None if self.order(doc, Spot::Row(row_start)) < self.order(doc, end) => None,
            None => return None,
        };
        match to {
            Some(to) if to <= from => None,
            Some(to) => Some((from..to, false)),
            None => Some((from..cells, true)),
        }
    }
}
