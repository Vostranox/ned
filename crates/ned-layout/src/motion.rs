// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Visual motion keeps the goal column across virtual rows and stops only on text
//! rows and fold placeholders.

use ned_base::{ColumnUnit, Pos};
use ned_display::HitTarget;
use ned_text::{CursorRel, Goal};
use smallvec::SmallVec;

use crate::block::BlockRow;
use crate::breaks::{Measure, Placed};
use crate::build::runs::guides;
use crate::build::virt::text_cells;
use crate::cache::{CachedLine, LineAt, Want};
use crate::conv::u32_of;
use crate::elements::{Elem, ElemKind};
use crate::params::WrapMode;
use crate::view::{Doc, Top, ViewLayout};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VisualMove {
    pub pos: Pos,
    /// Carry this goal into the next move even if the current row fell short.
    pub goal: Goal,
    /// Signed distance travelled, in rows for visual motion or lines for logical motion.
    pub moved: i32,
}

impl ViewLayout {
    /// The column counts cells from the row start, or the line start for truncated lines.
    pub fn locate(&mut self, doc: &Doc<'_>, pos: Pos) -> (Top, u32) {
        let (at, col, span) = self.locate_px(doc, pos);
        let grid = self.layout_params().grid();
        let offset = self.hscroll();
        // Snapping after a scroll can move a fractional advance across a cell edge.
        let col = if offset > 0 && col >= offset && col - offset <= self.text_cols() {
            offset.saturating_add(grid.col_at(span.0))
        } else {
            col
        };
        if self.layout_params().wrap == WrapMode::None
            && !(offset..offset.saturating_add(self.text_cols())).contains(&col)
        {
            return (at, col);
        }
        if guides::is_rtl(doc.text(), at.block)
            && let (shape, BlockRow::Text(sub)) = self.block_row(doc, at.block, at.row)
        {
            let (_, placement) = self.rtl_map(doc, shape.first, sub);
            return (at, placement.column(grid, span, offset));
        }
        (at, col)
    }

    /// Row and column before bidi reordering and alignment, for measuring and scrolling the line.
    pub fn locate_logical(&mut self, doc: &Doc<'_>, pos: Pos) -> (Top, u32) {
        let (at, col, _) = self.locate_px(doc, pos);
        (at, col)
    }

    /// The cursor spans at least one cell, and exactly one on a TAB or at line end.
    pub(crate) fn locate_px(&mut self, doc: &Doc<'_>, pos: Pos) -> (Top, u32, (u32, u32)) {
        let text = doc.text();
        let pos = pos.min(doc.len());
        let line = text.line_of(pos);
        if !doc.plain()
            && let Some(fold) = self.fold_at(doc, line)
        {
            let col = fold.placeholder.as_ref().map_or(0, |p| text_cells(&p.text));
            let span = self
                .layout_params()
                .grid()
                .span(col.saturating_sub(self.hscroll()), 1);
            return (Top::at(fold.first), col, span);
        }
        let LineAt { start, cached } = self.line_holding(doc, line, pos);
        let rel = u32_of(pos.saturating_sub(start)).min(cached.len());
        let m = cached.measure(self.layout_params());
        let (sub, x, w) = cursor_place(&cached, rel, &m);
        let col = m.column(x);
        let left = m.line_units(self.hscroll());
        let span = m.span(u32::try_from(x.saturating_sub(left)).unwrap_or(u32::MAX), w);
        let above = self.rows_above(doc, line);
        let at = Top {
            block: line,
            row: above + sub,
            px: 0,
        };
        (at, col, span)
    }

    /// A goal in a split TAB's remainder selects the row's first element. Beyond the row,
    /// use the last character on a continued row and EOL on the final row.
    /// On a truncated line, `goal_x` counts from the line start even after scrolling.
    pub fn pos_at(&mut self, doc: &Doc<'_>, line: u32, row: u32, goal_x: u32) -> Pos {
        self.pos_for_goal(doc, line, row, Goal::Visual { x_cells: goal_x })
    }

    pub fn pos_for_goal(&mut self, doc: &Doc<'_>, line: u32, row: u32, goal: Goal) -> Pos {
        if doc.plain() {
            return self.pos_on_row(doc, line, row, goal);
        }
        let (shape, what) = self.block_row(doc, line, row);
        if let Some(fold) = &shape.fold {
            return if fold.has_row() {
                self.fold_stop(doc, fold)
            } else {
                self.after_fold(doc, fold.last)
            };
        }
        let sub = match what {
            BlockRow::Text(sub) => sub,
            BlockRow::Above(_) | BlockRow::Placeholder => 0,
            BlockRow::Below(_) => self.line_rows(doc, shape.first).saturating_sub(1),
        };
        self.pos_on_row(doc, shape.first, sub, goal)
    }

    fn after_fold(&self, doc: &Doc<'_>, last: u32) -> Pos {
        if last + 1 < doc.lines() {
            doc.text().line_range(last + 1).start
        } else {
            doc.len()
        }
    }

    pub(crate) fn pos_on_row(&mut self, doc: &Doc<'_>, line: u32, sub: u32, goal: Goal) -> Pos {
        let goal_x = goal_column(goal);
        let truncated = self.layout_params().wrap == WrapMode::None;
        let LineAt { start, cached } = if truncated {
            self.line_part(doc, line, Want::Span(goal_x, goal_x.saturating_add(1)))
        } else {
            self.line_row(doc, line, sub)
        };
        let eol = start + cached.len() as usize;
        if matches!(goal, Goal::Visual { .. })
            && let Some(col) = goal_x
                .checked_sub(self.hscroll())
                .filter(|x| *x < self.text_cols())
            && cached
                .rtl_hint()
                .unwrap_or_else(|| guides::is_rtl(doc.text(), line))
        {
            let (map, _) = self.rtl_map(doc, line, sub);
            // Reordered clusters keep their pixel widths. Their edges can be a pixel off the grid.
            let grid = self.layout_params().grid();
            let (x, w) = grid.span(col, 1);
            if let HitTarget::Pos(pos) = map.target_at(x + w / 2) {
                return pos;
            }
        }
        if cached.ascii && !truncated {
            let Some(span) = cached.span(sub) else {
                return eol;
            };
            return if goal_x < span.cells {
                start + (span.start + goal_x) as usize
            } else if cached.is_last(sub) {
                eol
            } else {
                start + (span.start + span.cells.saturating_sub(1)) as usize
            };
        }
        let m = cached.measure(self.layout_params());
        let goal = m.line_units(goal_x);
        let mut placed = Vec::new();
        if truncated {
            cached.place_span(&m, goal, goal + 1, &mut placed);
        } else {
            cached.place(sub, &m, &mut placed);
        }
        for pl in &placed {
            if goal < pl.x + u64::from(pl.w.max(1)) {
                return start + cached.elem(pl.index as usize).start as usize;
            }
        }
        match placed.last() {
            _ if cached.is_last(sub) => eol,
            Some(pl) => start + cached.elem(pl.index as usize).start as usize,
            // A row holding only the rest of a TAB gets the position after the TAB, as its lead does.
            None => start + cached.row_start(sub) as usize,
        }
    }

    /// [`Goal::Eol`] sticks to row ends. Truncated and horizontally scrolled views
    /// move by logical lines instead.
    pub fn move_visual(&mut self, doc: &Doc<'_>, pos: Pos, goal: Option<Goal>, n: i32) -> VisualMove {
        if self.layout_params().wrap == WrapMode::None {
            return self.move_logical(doc, pos, goal, n);
        }
        let (mut at, goal) = self.visual_goal(doc, pos, goal);
        let mut moved = 0;
        while moved < n.unsigned_abs() {
            match self.stop_beside(doc, at, n > 0) {
                Some(next) => {
                    at = next;
                    moved += 1;
                }
                None => break,
            }
        }
        VisualMove {
            pos: self.landing(doc, at, goal),
            goal,
            moved: signed(moved, n),
        }
    }

    pub(crate) fn visual_goal(&mut self, doc: &Doc<'_>, pos: Pos, goal: Option<Goal>) -> (Top, Goal) {
        if let Some(goal) = goal {
            return (self.locate_px(doc, pos).0, goal);
        }
        let (at, x_cells) = self.locate(doc, pos);
        (at, Goal::Visual { x_cells })
    }

    /// An inline anchor's cursor can be drawn on the row we just left. If so, prefer
    /// the next stop at or right of the goal, falling back to the row's last stop.
    pub(crate) fn landing(&mut self, doc: &Doc<'_>, t: Top, goal: Goal) -> Pos {
        let pos = self.pos_for_goal(doc, t.block, t.row, goal);
        if doc.plain() {
            return pos;
        }
        let (shape, what) = self.block_row(doc, t.block, t.row);
        let BlockRow::Text(sub) = what else {
            return pos;
        };
        let Some(mut stops) = self.row_stops(doc, t, shape.first, sub) else {
            return pos;
        };
        if stops.iter().any(|&(_, p)| p == pos) {
            return pos;
        }
        let LineAt { cached, .. } = self.line_row(doc, shape.first, sub);
        let m = cached.measure(self.layout_params());
        let goal = if let Goal::Visual { x_cells } = goal
            && cached
                .rtl_hint()
                .unwrap_or_else(|| guides::is_rtl(doc.text(), shape.first))
        {
            let (_, placement) = self.rtl_map(doc, shape.first, sub);
            for (x, _) in &mut stops {
                *x = placement.column(m.grid(), m.span(*x, m.units(1)), 0);
            }
            stops.sort_by_key(|&(x, _)| x);
            x_cells
        } else {
            m.units(goal_column(goal))
        };
        stops
            .iter()
            .find(|&&(x, _)| x >= goal)
            .or(stops.last())
            .map_or(pos, |&(_, p)| p)
    }

    /// `None` allows ordinary motion. An empty list means no cursor can land on this row.
    fn row_stops(&mut self, doc: &Doc<'_>, t: Top, line: u32, sub: u32) -> Option<SmallVec<[(u32, Pos); 8]>> {
        if self.layout_params().wrap == WrapMode::None {
            return None;
        }
        let LineAt { start, cached } = self.line_row(doc, line, sub);
        // A wide character may not fit beside the rest of a TAB. Only the last row can hold EOL.
        if sub > 0 && !cached.ascii && !cached.is_last(sub) && cached.elem_range(sub).is_empty() {
            return Some(SmallVec::new());
        }
        if cached.pieces().is_empty() {
            return None;
        }
        let mut placed = Vec::new();
        cached.place(sub, &cached.measure(self.layout_params()), &mut placed);
        let mut candidates: SmallVec<[(u32, u32); 8]> = SmallVec::new();
        for pl in &placed {
            let rel = cached.elem(pl.index as usize).start;
            if candidates.last().is_none_or(|&(_, last)| last != rel) {
                candidates.push((pl.row_x(), rel));
            }
        }
        if cached.is_last(sub) && candidates.last().is_none_or(|&(_, last)| last != cached.len()) {
            let end = placed.last().map_or(0, |pl| pl.row_x() + pl.w);
            candidates.push((end, cached.len()));
        }
        // Inline text anchored inside concealed bytes marks no stop: the head leaves them.
        let concealed: SmallVec<[(u32, u32); 2]> = self.decos(doc, line).map_or_else(SmallVec::new, |d| {
            d.layout.conceal.iter().map(|c| (c.start, c.end)).collect()
        });
        let mut stops = SmallVec::new();
        for (x, rel) in candidates {
            if concealed.iter().any(|&(from, to)| from < rel && rel < to) {
                continue;
            }
            let pos = start + rel as usize;
            // Only an anchor can be drawn off the row holding its cluster.
            let anchor = cached.pieces().iter().any(|piece| piece.start == rel);
            if !anchor || self.drawn_on(doc, pos, t) {
                stops.push((x, pos));
            }
        }
        Some(stops)
    }

    fn drawn_on(&mut self, doc: &Doc<'_>, pos: Pos, t: Top) -> bool {
        let (at, _, _) = self.locate_px(doc, pos);
        (at.block, at.row) == (t.block, t.row)
    }

    /// End a continued row at its last character so repeated motion stays on the row.
    pub fn visual_bounds(&mut self, doc: &Doc<'_>, pos: Pos) -> (Pos, Pos) {
        let (row, _, _) = self.locate_px(doc, pos);
        let (shape, what) = self.block_row(doc, row.block, row.row);
        if let Some(fold) = &shape.fold {
            let stop = self.fold_stop(doc, fold);
            return (stop, stop);
        }
        if self.layout_params().wrap == WrapMode::None {
            let line = self.line_bounds(doc, shape.first);
            return (line.start, line.end);
        }
        let sub = match what {
            BlockRow::Text(sub) => sub,
            _ => 0,
        };
        let LineAt { start, cached } = self.line_row(doc, shape.first, sub);
        if !cached.pieces().is_empty()
            && let Some(stops) = self.row_stops(doc, row, shape.first, sub)
        {
            return (
                stops.first().map_or(pos, |s| s.1),
                stops.last().map_or(pos, |s| s.1),
            );
        }
        let first = start + cached.span(sub).map_or(0, |r| r.start) as usize;
        let last = if cached.is_last(sub) {
            start + cached.len() as usize
        } else {
            cached
                .last_elem_start(sub)
                .map_or(first, |at| start + at as usize)
        };
        (first, last)
    }

    fn stop_beside(&mut self, doc: &Doc<'_>, t: Top, down: bool) -> Option<Top> {
        let mut t = t;
        loop {
            t = self.row_beside(doc, t, down)?;
            if self.is_stop_row(doc, t) {
                return Some(t);
            }
        }
    }

    /// Skip rows whose only cursor would appear elsewhere, or motion can get stuck.
    pub(crate) fn is_stop_row(&mut self, doc: &Doc<'_>, t: Top) -> bool {
        // A split TAB leaves at most tab_width - 1 cells. In plain text even a C1 escape fits in four.
        let p = self.layout_params();
        if doc.plain() && (t.row == 0 || p.tab_width.saturating_add(3) <= p.text_cols) {
            return true;
        }
        let (shape, what) = self.block_row(doc, t.block, t.row);
        match what {
            BlockRow::Placeholder => true,
            BlockRow::Text(sub) => self
                .row_stops(doc, t, shape.first, sub)
                .is_none_or(|stops| !stops.is_empty()),
            BlockRow::Above(_) | BlockRow::Below(_) => false,
        }
    }

    pub(crate) fn row_beside(&mut self, doc: &Doc<'_>, t: Top, down: bool) -> Option<Top> {
        if down {
            self.row_after(doc, t)
        } else {
            self.row_before(doc, t)
        }
    }

    pub(crate) fn row_before(&mut self, doc: &Doc<'_>, t: Top) -> Option<Top> {
        if t.row > 0 {
            return Some(Top { row: t.row - 1, ..t });
        }
        let mut block = t.block;
        loop {
            block = self.prev_block(doc, block)?;
            let rows = self.block_rows(doc, block);
            if rows > 0 {
                return Some(Top {
                    block,
                    row: rows - 1,
                    px: 0,
                });
            }
        }
    }

    /// Logical motion lands after a TAB or wide glyph spanning the goal column.
    fn move_logical(&mut self, doc: &Doc<'_>, pos: Pos, goal: Option<Goal>, n: i32) -> VisualMove {
        let text = doc.text();
        let unit = ColumnUnit::Display {
            tab: self.layout_params().tab_width,
        };
        let (line, column) = text.to_line_col(pos, unit);
        let (target, moved) = if doc.decor().is_none() {
            let last = doc.lines().saturating_sub(1);
            let target = line.saturating_add_signed(n).min(last);
            (target, i64::from(target) - i64::from(line))
        } else {
            self.blocks_from(doc, line, n)
        };
        let fold = if doc.decor().is_some() {
            self.fold_at(doc, target)
        } else {
            None
        };
        let pos = match (fold, goal) {
            (Some(fold), _) => self.fold_stop(doc, &fold),
            (None, Some(Goal::Eol)) => text.line_range(target).end,
            (None, Some(Goal::Column(c) | Goal::Visual { x_cells: c } | Goal::Side { column: c, .. })) => {
                text.from_line_col(target, c, unit)
            }
            (None, None) => text.from_line_col(target, column, unit),
        };
        VisualMove {
            pos,
            goal: goal.unwrap_or(Goal::Column(column)),
            moved: i32::try_from(moved).unwrap_or(n),
        }
    }

    fn blocks_from(&mut self, doc: &Doc<'_>, line: u32, n: i32) -> (u32, i64) {
        let mut block = self.block_of_line(doc, line);
        let mut moved = 0;
        while moved < n.unsigned_abs() {
            let mut next = block;
            let found = loop {
                let step = if n > 0 {
                    self.next_block(doc, next)
                } else {
                    self.prev_block(doc, next)
                };
                match step {
                    Some(b) if self.fold_at(doc, b).is_some_and(|f| !f.has_row()) => next = b,
                    other => break other,
                }
            };
            let Some(b) = found else { break };
            block = b;
            moved += 1;
        }
        (block, i64::from(signed(moved, n)))
    }
}

/// Several wrapped rows can start at `rel` when inline text or replacements wrap.
/// Use the first row holding the element selected by the cursor rule.
fn cursor_place(cached: &CachedLine, rel: u32, m: &Measure) -> (u32, u64, u32) {
    let last = cached.row_of(rel);
    let wraps = m.wrap() != WrapMode::None;
    let Some(span) = cached.span(last).copied() else {
        return (last, 0, m.units(1));
    };
    if cached.ascii {
        let from_row = u64::from(rel.saturating_sub(span.start));
        let x = if wraps { from_row } else { span.start_lx + from_row };
        return (last, x, 1);
    }
    let mut first = last;
    while first > cached.held().start
        && cached.span(first).is_some_and(|s| s.start == rel)
        && cached.last_elem_start(first - 1) == Some(rel)
    {
        first -= 1;
    }
    let mut placed: Vec<Placed> = Vec::new();
    for sub in first..=last {
        if wraps {
            cached.place(sub, m, &mut placed);
        } else {
            cached.place_near(m, rel, &mut placed);
        }
        if let Some((x, w)) = holder(cached, &placed, rel, m) {
            return (sub, x, w);
        }
    }
    let row_start = if wraps {
        u64::from(span.lead)
    } else {
        span.first_lx()
    };
    let x = placed.last().map_or(row_start, Placed::end);
    (last, x, m.units(1))
}

fn holder(cached: &CachedLine, placed: &[Placed], rel: u32, m: &Measure) -> Option<(u64, u32)> {
    placed.iter().find_map(|pl| {
        let e = cached.elem(pl.index as usize);
        let holds = match e.kind {
            ElemKind::Virtual => virtual_holds(cached, &e, rel),
            _ => rel < e.end || e.start == rel,
        };
        holds.then(|| {
            let cells = if e.kind == ElemKind::Tab {
                m.units(1)
            } else {
                pl.w.max(m.units(1))
            };
            (pl.x, cells)
        })
    })
}

fn virtual_holds(cached: &CachedLine, e: &Elem, rel: u32) -> bool {
    let Some(piece) = cached.pieces().get(usize::from(e.piece)) else {
        return false;
    };
    match piece.cursor {
        None => piece.start <= rel && rel < piece.end,
        Some(CursorRel::BeforeText) => piece.start == rel && e.offset == 0,
        Some(CursorRel::Inside(k)) => piece.start == rel && e.offset >= k,
        Some(CursorRel::AfterText) => false,
    }
}

pub(crate) fn goal_column(goal: Goal) -> u32 {
    match goal {
        Goal::Visual { x_cells } => x_cells,
        Goal::Column(column) | Goal::Side { column, .. } => column,
        Goal::Eol => u32::MAX,
    }
}

pub(crate) fn signed(count: u32, like: i32) -> i32 {
    let count = i32::try_from(count).unwrap_or(i32::MAX);
    if like < 0 { -count } else { count }
}

#[cfg(test)]
mod tests {
    use ned_base::{BufferId, Version};
    use ned_text::Text;

    use super::*;
    use crate::params::LayoutParams;

    #[test]
    fn moving_up_skips_a_tab_remainder_before_a_wide_character() {
        let text = Text::from(" abcdefg\t界");
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let mut v = ViewLayout::new(LayoutParams {
            text_cols: 8,
            tab_width: 8,
            wrap: WrapMode::Word,
            ..LayoutParams::default()
        });
        // The letters leave one cell for the TAB. Its other seven leave no room for 界.
        assert_eq!(v.move_visual(&doc, 9, None, -1).pos, 1);
        assert_eq!(v.move_visual(&doc, 1, None, 1).pos, 9);
    }

    #[test]
    fn visual_motion_passes_a_row_of_only_a_tabs_rest() {
        let text = Text::from("ab\t世\nc\n");
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let mut v = ViewLayout::new(LayoutParams {
            text_cols: 3,
            tab_width: 8,
            wrap: WrapMode::Char,
            ..LayoutParams::default()
        });
        v.set_rows(10);
        assert_eq!(
            v.move_visual(&doc, 0, None, 1).pos,
            3,
            "down from the a to the 世"
        );
        assert_eq!(v.move_visual(&doc, 3, None, -1).pos, 0, "up from the 世 to the a");
        assert_eq!(
            v.move_visual(&doc, 3, None, 1).pos,
            7,
            "down from the 世 to the next line"
        );
        for x in 0..3 {
            assert_eq!(
                v.pos_at(&doc, 0, 1, x),
                3,
                "a click at {x} on the rest of the TAB"
            );
        }
    }
}
