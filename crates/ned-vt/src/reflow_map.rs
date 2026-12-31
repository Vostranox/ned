// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Map cells across a resize in either direction, counting rows from the oldest scrollback row.
//! Trailing blanks stay on the row where the text ends and clamp to its last column.

use crate::backend::ScreenPoint;

/// Cells from `col` to the next run map consecutively starting at `to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReflowRun {
    pub row: u32,
    pub col: u16,
    /// Where that cell went, counted before rows were removed from the top.
    pub(crate) to: ScreenPoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moved {
    /// Its row was removed from the top.
    Pruned,
    Cell(ScreenPoint),
    /// The cell fell past the new width. The point is the last column, which may hold text.
    Past(ScreenPoint),
    /// Its row was blank and cut from the end, or no such row existed.
    Dropped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Extent {
    pub(crate) rows: u32,
    pub(crate) cols: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReflowMap {
    old: Extent,
    new: Extent,
    /// Rows pruned from the top, counted after reflow if the width changed.
    removed: u32,
    /// Sorted by both old and new position. `None` without reflow.
    runs: Option<Vec<ReflowRun>>,
}

impl ReflowMap {
    pub(crate) fn new(old: Extent, new: Extent, removed: u32, runs: Option<Vec<ReflowRun>>) -> Self {
        Self {
            old,
            new,
            removed,
            runs,
        }
    }

    pub fn old_cols(&self) -> u16 {
        self.old.cols
    }

    pub fn cell(&self, at: ScreenPoint) -> Moved {
        if at.row >= self.old.rows {
            return Moved::Dropped;
        }
        let Some(runs) = &self.runs else {
            return self.placed(at);
        };
        let i = runs.partition_point(|r| (r.row, r.col) <= (at.row, at.col));
        match i.checked_sub(1).map(|i| runs[i]).filter(|r| r.row == at.row) {
            Some(run) => self.along(&run, at.col),
            // The limits removed the row before the reflow.
            None => Moved::Pruned,
        }
    }

    pub(crate) fn nearest(&self, at: ScreenPoint) -> Option<ScreenPoint> {
        match self.cell(at) {
            Moved::Pruned => None,
            Moved::Cell(now) | Moved::Past(now) => Some(now),
            Moved::Dropped => Some(ScreenPoint {
                row: self.new.rows.checked_sub(1)?,
                col: 0,
            }),
        }
    }

    /// The runs of old row `row` in order, each with its first column and where that cell is now.
    pub fn runs(&self, row: u32) -> impl Iterator<Item = (u16, Moved)> {
        let reflowed = self.runs.as_deref().map(|runs| {
            let from = runs.partition_point(|r| r.row < row);
            runs[from..]
                .iter()
                .take_while(move |r| r.row == row)
                .map(|r| (r.col, self.placed(r.to)))
        });
        // A row without a run stayed one row, or is gone.
        let whole = ScreenPoint { row, col: 0 };
        let single = match &reflowed {
            Some(runs) if runs.clone().next().is_some() => None,
            _ => Some((0, self.cell(whole))),
        };
        single.into_iter().chain(reflowed.into_iter().flatten())
    }

    /// Map back to the old grid, clamping to its last column.
    pub fn back(&self, at: ScreenPoint) -> Option<ScreenPoint> {
        let row = at.row.checked_add(self.removed)?;
        let last = self.old.cols.saturating_sub(1);
        let Some(runs) = &self.runs else {
            return (row < self.old.rows).then(|| ScreenPoint {
                row,
                col: at.col.min(last),
            });
        };
        let i = runs.partition_point(|r| (r.to.row, r.to.col) <= (row, at.col));
        let run = i.checked_sub(1).map(|i| runs[i]).filter(|r| r.to.row == row)?;
        Some(ScreenPoint {
            row: run.row,
            col: run.col.saturating_add(at.col - run.to.col).min(last),
        })
    }

    fn along(&self, run: &ReflowRun, col: u16) -> Moved {
        self.placed(ScreenPoint {
            row: run.to.row,
            col: run.to.col.saturating_add(col - run.col),
        })
    }

    fn placed(&self, to: ScreenPoint) -> Moved {
        let last = self.new.cols.saturating_sub(1);
        match to.row.checked_sub(self.removed) {
            None => Moved::Pruned,
            Some(row) if row >= self.new.rows => Moved::Dropped,
            Some(row) if to.col > last => Moved::Past(ScreenPoint { row, col: last }),
            Some(row) => Moved::Cell(ScreenPoint { row, col: to.col }),
        }
    }
}
