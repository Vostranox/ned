// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::VecDeque;
use std::ops::Range;

use ned_base::Pos;
use ned_text::Goal;

use crate::block::BlockRow;
use crate::cache::LineAt;
use crate::params::WrapMode;
use crate::view::{Doc, Top, ViewLayout};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ScrollPolicy {
    #[default]
    Recenter,
    /// Scroll only far enough to bring the cursor inside the margins.
    Conservative,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecenterAt {
    Middle,
    Top,
    Bottom,
    /// Negative rows count from the bottom.
    Row(i32),
}

impl RecenterAt {
    /// Rows to leave above point, before clamping the viewport to the available rows.
    pub fn rows_above(self, height: u32, margin: u32) -> u32 {
        match self {
            Self::Middle => height / 2,
            Self::Top => margin,
            Self::Bottom => height.saturating_sub(1).saturating_sub(margin),
            Self::Row(r) if r >= 0 => r.unsigned_abs().min(height.saturating_sub(1)),
            Self::Row(r) => height.saturating_sub(r.unsigned_abs()),
        }
    }
}

pub fn horizontal_margin(width: u32) -> u32 {
    5.min(width.saturating_sub(1) / 2)
}

fn tab_at(doc: &Doc<'_>, pos: Pos) -> bool {
    pos < doc.len() && doc.text().rope().byte(pos) == b'\t'
}

/// Cells of a truncated view kept free right of a cursor at the end of its line when scrolling there.
const EOL_ROOM: u32 = 4;

impl ViewLayout {
    /// Virtual rows count. The last row can reach the top of the view. Returns the new
    /// anchor and the signed distance actually moved.
    /// Downward scrolling only needs to count a long line through the destination row.
    pub fn move_top(&mut self, doc: &Doc<'_>, t: Top, rows: i64) -> (Top, i64) {
        let mut t = self.clamp_top(doc, t);
        let mut left = rows;
        while left > 0 {
            let cap = u32::try_from((i64::from(t.row) + 1).saturating_add(left)).unwrap_or(u32::MAX);
            let in_block = i64::from(self.block_rows_upto(doc, t.block, cap)) - 1 - i64::from(t.row);
            if in_block >= left {
                t.row += u32::try_from(left).unwrap_or(u32::MAX);
                return (t, rows);
            }
            let last = Top {
                row: t.row + u32::try_from(in_block.max(0)).unwrap_or(0),
                ..t
            };
            match self.row_after(doc, last) {
                Some(next) => {
                    left -= in_block.max(0) + 1;
                    t = next;
                }
                None => return (last, rows - left + in_block.max(0)),
            }
        }
        while left < 0 {
            if u64::from(t.row) >= left.unsigned_abs() {
                t.row -= u32::try_from(left.unsigned_abs()).unwrap_or(0);
                return (t, rows);
            }
            let first = Top { row: 0, ..t };
            left += i64::from(t.row);
            match self.row_before(doc, first) {
                Some(prev) => {
                    left += 1;
                    t = prev;
                }
                None => return (first, rows - left),
            }
        }
        (t, rows)
    }

    pub fn scroll(&mut self, doc: &Doc<'_>, rows: i64) -> i64 {
        let (top, moved) = self.move_top(doc, self.top(), rows);
        self.set_top(top);
        moved
    }

    /// The signed number of rows from `a` to `b`, or `None` when they are more than `limit` rows apart.
    pub fn rows_between(&mut self, doc: &Doc<'_>, a: Top, b: Top, limit: u32) -> Option<i64> {
        let (a, b) = (self.clamp_top(doc, a), self.clamp_top(doc, b));
        if (a.block, a.row) <= (b.block, b.row) {
            self.rows_forward(doc, a, b, limit)
        } else {
            self.rows_forward(doc, b, a, limit).map(|n| -n)
        }
    }

    fn rows_forward(&mut self, doc: &Doc<'_>, a: Top, b: Top, limit: u32) -> Option<i64> {
        let limit = i64::from(limit);
        if a.block == b.block {
            let n = i64::from(b.row) - i64::from(a.row);
            return (n <= limit).then_some(n);
        }
        // Rows past `limit + 1` change no answer.
        let cap = |n: i64| u32::try_from(limit - n + 1).unwrap_or(u32::MAX);
        let first = cap(-i64::from(a.row));
        let mut n = i64::from(self.block_rows_upto(doc, a.block, first)) - i64::from(a.row);
        let mut block = self.next_block(doc, a.block)?;
        while block != b.block {
            if n > limit {
                return None;
            }
            n += i64::from(self.block_rows_upto(doc, block, cap(n)));
            block = self.next_block(doc, block)?;
        }
        n += i64::from(b.row);
        (n <= limit).then_some(n)
    }

    /// Fit the gutter before placing the cursor so the build uses the same row breaks.
    pub fn recenter(&mut self, doc: &Doc<'_>, pos: Pos, at: RecenterAt, margin: u32) {
        self.fit_gutter(doc);
        let above = at.rows_above(self.rows(), margin);
        let (row, _, _) = self.locate_px(doc, pos);
        let (top, _) = self.move_top(doc, row, -i64::from(above));
        self.set_top(top);
        self.fit_pixels(doc, pos);
    }

    /// Show the tail from `start` through the end, with as many preceding rows as fit.
    /// A tail taller than the window can scroll freely around `point`.
    pub fn follow_end(&mut self, doc: &Doc<'_>, start: Pos, point: Pos) {
        self.fit_gutter(doc);
        let (end, col) = self.locate_logical(doc, doc.len());
        let (top, _) = self.move_top(doc, end, -i64::from(self.rows().saturating_sub(1)));
        let row = |t: Top| (t.block, t.row);
        let at_end = point == doc.len();
        if at_end || row(top) <= row(self.top()) || row(top) <= row(self.locate_px(doc, start).0) {
            self.adjust_top(top);
            self.fit_row_pixels(doc, end);
        }
        if !at_end {
            self.ensure_visible(doc, point, ScrollPolicy::Conservative, 0);
        } else if self.layout_params().wrap == WrapMode::None {
            self.follow_horizontally(doc, point, doc.text().line_of(point), col);
        }
    }

    pub fn ensure_visible(&mut self, doc: &Doc<'_>, pos: Pos, policy: ScrollPolicy, margin: u32) {
        let cursor_line = doc.text().line_of(pos);
        self.fit_gutter(doc);
        let x = self.scroll_to(doc, pos, policy, margin);
        self.fit_pixels(doc, pos);
        if self.layout_params().wrap == WrapMode::None {
            self.follow_horizontally(doc, pos, cursor_line, x);
        }
    }

    pub(crate) fn scroll_to(&mut self, doc: &Doc<'_>, pos: Pos, policy: ScrollPolicy, margin: u32) -> u32 {
        let h = i64::from(self.rows());
        let m = i64::from(margin);
        let (row, x) = self.locate_logical(doc, pos);
        let limit = self.rows().saturating_add(1);
        let distance = self.rows_between(doc, self.top(), row, limit);
        let conservative = policy == ScrollPolicy::Conservative;
        match distance {
            Some(d) if d >= m && d < h - m => {}
            Some(d) if conservative && d < m => self.place(doc, row, m),
            Some(_) if conservative => self.place(doc, row, h - 1 - m),
            None if conservative => {
                let below = (row.block, row.row) > (self.top().block, self.top().row);
                self.place(doc, row, if below { h - 1 - m } else { m });
            }
            _ => self.place(doc, row, h / 2),
        }
        x
    }

    pub fn window_end(&mut self, doc: &Doc<'_>) -> Pos {
        let top = self.clamp_top(doc, self.top());
        let rows = i64::from(self.rows_built(doc, top).max(1));
        let (mut last, _) = self.move_top(doc, top, rows - 1);
        loop {
            let (shape, what) = self.block_row(doc, last.block, last.row);
            match what {
                BlockRow::Text(sub) => {
                    let LineAt { start, cached } = self.line_row(doc, shape.first, sub);
                    return start + cached.next_start(sub) as usize;
                }
                BlockRow::Placeholder => {
                    return shape.fold.as_ref().map_or(0, |f| self.fold_stop(doc, f));
                }
                BlockRow::Below(_) => return doc.text().line_range(shape.first).end,
                BlockRow::Above(_) => match self.row_before(doc, last) {
                    Some(prev) => last = prev,
                    None => return doc.text().line_range(shape.first).start,
                },
            }
        }
    }

    /// The flag distinguishes visible decorations, even partially visible ones, from lookahead.
    pub fn page_decorations(&mut self, doc: &Doc<'_>, ahead: u32) -> Vec<(ned_base::DecorId, bool)> {
        self.fit_gutter(doc);
        let top = self.clamp_top(doc, self.top());
        let visible = self.rows_built(doc, top);
        let mut at = Some(top);
        let mut found = Vec::new();
        for row in 0..visible.saturating_add(ahead) {
            let Some(t) = at else { break };
            if let Some((block, _, _)) = self.virtual_block_at(doc, t.block, t.row)
                && found.last().is_none_or(|&(last, _)| last != block.decor)
            {
                found.push((block.decor, row < visible));
            }
            at = self.row_after(doc, t);
        }
        found
    }

    /// Clip truncated lines to the viewport so decorators can skip offscreen bytes.
    /// Include line breaks at EOL. Virtual rows and fold placeholders contribute no bytes.
    pub fn shown_bytes(&mut self, doc: &Doc<'_>) -> Vec<Range<Pos>> {
        // The gutter's width moves the row breaks; the build fits it first too.
        self.fit_gutter(doc);
        let top = self.clamp_top(doc, self.top());
        let truncated = self.layout_params().wrap == WrapMode::None;
        let mut shown: Vec<Range<Pos>> = Vec::new();
        let mut at = Some(top);
        for _ in 0..self.rows_built(doc, top) {
            let Some(t) = at else {
                break;
            };
            if let (shape, BlockRow::Text(sub)) = self.block_row(doc, t.block, t.row) {
                let part = self.row_bytes(doc, shape.first, sub, truncated);
                match shown.last_mut() {
                    Some(last) if part.start <= last.end => last.end = last.end.max(part.end),
                    _ => shown.push(part),
                }
            }
            at = self.row_after(doc, t);
        }
        shown
    }

    fn row_bytes(&mut self, doc: &Doc<'_>, line: u32, sub: u32, truncated: bool) -> Range<Pos> {
        let next_line = if line + 1 < doc.lines() {
            doc.text().line_range(line + 1).start
        } else {
            doc.len()
        };
        if truncated {
            let (from, to) = (self.hscroll(), self.hscroll().saturating_add(self.text_cols()));
            let start = if from == 0 {
                self.line_bounds(doc, line).start
            } else {
                self.pos_on_row(doc, line, 0, Goal::Column(from))
            };
            let end = if self.extends_past(doc, line, to) {
                self.pos_on_row(doc, line, 0, Goal::Column(to))
            } else {
                next_line
            };
            return start..end.max(start);
        }
        let LineAt { start, cached } = self.line_row(doc, line, sub);
        let first = start + cached.span(sub).map_or(0, |span| span.start) as usize;
        let end = if cached.is_last(sub) {
            next_line
        } else {
            start + cached.next_start(sub) as usize
        };
        first..end.max(first)
    }

    /// A row starting inside the body counts even if only part of it fits.
    pub(crate) fn rows_built(&mut self, doc: &Doc<'_>, top: Top) -> u32 {
        let (rows, cell_h) = (self.rows(), self.layout_params().cell_h);
        if self.layout_params().sizes.classes.is_empty() {
            return rows;
        }
        let body_px = rows.saturating_mul(cell_h);
        let (mut n, mut y, mut at) = (0, 0, Some(top));
        while n < rows && y < body_px {
            y += match at {
                Some(t) => {
                    at = self.row_after(doc, t);
                    self.row_height(doc, t)
                }
                None => cell_h,
            };
            n += 1;
        }
        n
    }

    /// The row count assumes cell height. Taller rows above the cursor can push it out of view.
    fn fit_pixels(&mut self, doc: &Doc<'_>, pos: Pos) {
        if self.layout_params().sizes.classes.is_empty() {
            return;
        }
        let (row, _, _) = self.locate_px(doc, pos);
        self.fit_row_pixels(doc, row);
    }

    pub(crate) fn fit_row_pixels(&mut self, doc: &Doc<'_>, row: Top) {
        if self.layout_params().sizes.classes.is_empty() {
            return;
        }
        let body_px = self.rows().saturating_mul(self.layout_params().cell_h);
        let mut top = self.clamp_top(doc, self.top());
        let mut heights = VecDeque::new();
        let mut t = top;
        loop {
            heights.push_back(self.row_height(doc, t));
            if (t.block, t.row) == (row.block, row.row) {
                break;
            }
            match self.row_after(doc, t) {
                Some(next) if heights.len() <= self.rows() as usize => t = next,
                _ => return,
            }
        }
        let mut sum: u32 = heights.iter().sum();
        while sum > body_px && heights.len() > 1 {
            let (Some(h), Some(next)) = (heights.pop_front(), self.row_after(doc, top)) else {
                break;
            };
            sum -= h;
            top = next;
        }
        self.adjust_top(top);
    }

    fn place(&mut self, doc: &Doc<'_>, row: Top, at: i64) {
        let (top, _) = self.move_top(doc, row, -at.max(0));
        self.adjust_top(top);
    }

    fn horizontal_limits(&self) -> (u32, u32) {
        let (left, width) = (self.hscroll(), self.text_cols());
        let margin = horizontal_margin(width);
        let first = if left == 0 { 0 } else { left.saturating_add(margin) };
        (first, left.saturating_add(width - margin - 1))
    }

    /// Scrolls to `left` and returns the new cursor position if `pos` would enter a scroll margin.
    pub fn scroll_sideways(&mut self, doc: &Doc<'_>, pos: Pos, left: u32) -> Option<Pos> {
        self.set_hscroll(left);
        let (at, col) = self.locate_logical(doc, pos);
        let (first, last) = self.horizontal_limits();
        let target = col.clamp(first, last);
        if target == col {
            return None;
        }
        let to = self.pos_for_goal(doc, at.block, at.row, Goal::Column(target));
        // Once the TAB's start has scrolled out of view, its next stop is after the TAB.
        if col < first && tab_at(doc, to) && self.locate_logical(doc, to).1 < left {
            return Some(doc.text().grapheme_next(to));
        }
        Some(to)
    }

    fn follow_horizontally(&mut self, doc: &Doc<'_>, pos: Pos, line: u32, col: u32) {
        let (w, hscroll) = (self.text_cols(), self.hscroll());
        let (first, last) = self.horizontal_limits();
        if (hscroll > 0 || col > last) && col < w && !self.extends_past(doc, line, w) {
            self.set_hscroll(0);
            return;
        }
        if (first..=last).contains(&col) {
            return;
        }
        // Keep a visible TAB when the first allowed column lies inside it.
        if (hscroll..first).contains(&col)
            && tab_at(doc, pos)
            && self.pos_on_row(doc, line, 0, Goal::Column(first)) == pos
        {
            return;
        }
        let at_eol = pos >= doc.text().line_range(line).end;
        let keep = if at_eol { w.saturating_sub(EOL_ROOM) } else { w / 2 };
        self.follow_column(col.saturating_sub(keep));
    }
}

/// Rows of the previous screen a page scroll keeps in view.
pub const CONTEXT_ROWS: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PageScroll {
    pub pos: Pos,
    pub moved: i64,
    /// True if the cursor was already at the boundary. A zero scroll can still move the cursor.
    pub at_edge: bool,
}

impl ViewLayout {
    /// Keep the cursor if still visible, else move to the first text row when paging
    /// down or the last when paging up.
    pub fn scroll_page(&mut self, doc: &Doc<'_>, pos: Pos, down: bool) -> PageScroll {
        let page = i64::from(self.rows().saturating_sub(CONTEXT_ROWS).max(1));
        let end = doc.len();
        let top = self.clamp_top(doc, self.top());
        if down {
            // Reaching the end depends on the new top, even if the last row is already visible.
            let (to, moved) = self.move_top(doc, top, page);
            if moved < page || self.pos_for_goal(doc, to.block, to.row, Goal::Column(0)) >= end {
                return PageScroll {
                    pos: end,
                    moved: 0,
                    at_edge: pos >= end,
                };
            }
        } else if self.row_before(doc, top).is_none() {
            return PageScroll {
                pos: 0,
                moved: 0,
                at_edge: pos == 0,
            };
        }
        let moved = self.scroll(doc, if down { page } else { -page });
        let pos = if self.shows(doc, pos) {
            pos
        } else if down {
            self.first_shown(doc)
        } else {
            self.last_shown(doc)
        };
        PageScroll {
            pos,
            moved,
            at_edge: false,
        }
    }

    /// Half pages count logical lines, including hidden ones.
    pub fn half_page(&mut self, doc: &Doc<'_>, pos: Pos, down: bool) -> Pos {
        let pos = self.half_page_target(doc, pos, down);
        self.recenter(doc, pos, RecenterAt::Middle, 0);
        pos
    }

    pub fn half_page_target(&self, doc: &Doc<'_>, pos: Pos, down: bool) -> Pos {
        let half = (self.rows() / 2).max(1);
        let text = doc.text();
        let line = text.line_of(pos.min(doc.len()));
        let target = if down {
            line.saturating_add(half).min(doc.lines().saturating_sub(1))
        } else {
            line.saturating_sub(half)
        };
        text.line_range(target).start
    }

    fn shows(&mut self, doc: &Doc<'_>, pos: Pos) -> bool {
        let (row, _, _) = self.locate_px(doc, pos);
        self.row_is_shown(doc, row)
    }

    pub(crate) fn row_is_shown(&mut self, doc: &Doc<'_>, row: Top) -> bool {
        let top = self.clamp_top(doc, self.top());
        let rows = self.rows_built(doc, top);
        self.rows_between(doc, top, row, rows)
            .is_some_and(|d| d >= 0 && d < i64::from(rows))
    }

    fn first_shown(&mut self, doc: &Doc<'_>) -> Pos {
        match self.first_text_row(doc) {
            Some(t) => self.landing(doc, t, Goal::Column(0)),
            None => {
                let top = self.clamp_top(doc, self.top());
                self.pos_for_goal(doc, top.block, top.row, Goal::Column(0))
            }
        }
    }

    fn last_shown(&mut self, doc: &Doc<'_>) -> Pos {
        let t = self.last_text_row(doc);
        self.landing(doc, t, Goal::Column(0))
    }

    /// The first visible row with a text cursor stop, if any.
    pub fn first_text_row(&mut self, doc: &Doc<'_>) -> Option<Top> {
        let mut t = self.clamp_top(doc, self.top());
        for _ in 0..self.rows().max(1) {
            if self.is_stop_row(doc, t) {
                return Some(t);
            }
            t = self.row_after(doc, t)?;
        }
        None
    }

    fn last_text_row(&mut self, doc: &Doc<'_>) -> Top {
        let top = self.clamp_top(doc, self.top());
        let rows = i64::from(self.rows_built(doc, top).max(1));
        let (mut t, moved) = self.move_top(doc, top, rows - 1);
        for _ in 0..moved {
            if self.is_stop_row(doc, t) {
                break;
            }
            match self.row_before(doc, t) {
                Some(prev) => t = prev,
                None => break,
            }
        }
        t
    }

    /// Return `None` while the cursor stays visible. Otherwise preserve its goal column
    /// on the nearest visible text row.
    pub fn keep_shown(&mut self, doc: &Doc<'_>, pos: Pos, goal: Option<Goal>) -> Option<(Pos, Goal)> {
        if self.shows(doc, pos) {
            return None;
        }
        let (row, goal) = self.visual_goal(doc, pos, goal);
        let top = self.clamp_top(doc, self.top());
        let edge = if (row.block, row.row) < (top.block, top.row) {
            self.first_text_row(doc).unwrap_or(top)
        } else {
            self.last_text_row(doc)
        };
        Some((self.landing(doc, edge, goal), goal))
    }
}

#[cfg(test)]
mod tests {
    use ned_base::{BufferId, Version};
    use ned_text::{SelectionSet, Text};

    use super::*;
    use crate::build::gutter::LineNumbers;
    use crate::build::{Paint, TopWins};
    use crate::params::LayoutParams;

    #[test]
    fn extreme_scroll_distances_stop_at_the_document_edges() {
        let text = Text::from("first\nlast");
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let mut v = ViewLayout::default();
        assert_eq!(v.move_top(&doc, Top::at(0), i64::MAX), (Top::at(1), 1));
        assert_eq!(v.move_top(&doc, Top::at(1), i64::MIN), (Top::at(0), -1));
    }

    /// The three-digit gutter leaves exactly 16 columns, even when the cursor is on line 99.
    #[test]
    fn the_cursor_stays_on_screen_beside_the_files_gutter() {
        let s: String = (0..120).map(|_| "0123456789abcdef\n").collect();
        let text = Text::from(s.as_str());
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let head = text.line_range(98).end;
        for policy in [ScrollPolicy::Recenter, ScrollPolicy::Conservative] {
            let mut v = ViewLayout::new(LayoutParams {
                text_cols: 20,
                ..LayoutParams::default()
            });
            v.set_rows(3);
            v.set_numbers(LineNumbers::RELATIVE);
            v.set_top(Top::at(90));
            v.ensure_visible(&doc, head, policy, 0);
            let sels = SelectionSet::new(head);
            let mut merge = TopWins;
            let rows = v.build(&doc, &mut Paint::new(&sels, &mut merge));
            assert_eq!(rows.cursors.len(), 1, "{policy:?}: the cursor is on screen");
        }
        let mut v = ViewLayout::new(LayoutParams {
            text_cols: 20,
            ..LayoutParams::default()
        });
        v.set_rows(3);
        v.set_numbers(LineNumbers::RELATIVE);
        v.recenter(&doc, head, RecenterAt::Top, 0);
        let sels = SelectionSet::new(head);
        let mut merge = TopWins;
        let rows = v.build(&doc, &mut Paint::new(&sels, &mut merge));
        assert_eq!(
            (rows.gutter_cols, rows.cursors.first().map(|c| c.row)),
            (4, Some(0)),
            "120 lines: the cursor's row is placed with three digits"
        );
    }
}
