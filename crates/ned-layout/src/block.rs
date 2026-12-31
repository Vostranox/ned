// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A scroll block is a visible line or a fold. The top anchor can land on virtual
//! rows above or below the text. Fillers go outside the decoration rows.

use crate::build::virt::block_rows_of;
use crate::fold::FoldSpan;
use crate::view::{Doc, Top, ViewLayout};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockInfo {
    pub first: u32,
    pub fold: Option<FoldSpan>,
    pub above: u32,
    /// Text rows (a fold's placeholder row counts here).
    pub text: u32,
    pub below: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockRow {
    Above(u32),
    Text(u32),
    Below(u32),
    Placeholder,
}

impl BlockInfo {
    pub fn rows(&self) -> u32 {
        self.above + self.text + self.below
    }

    pub fn row(&self, row: u32) -> BlockRow {
        if self.fold.is_some() {
            return BlockRow::Placeholder;
        }
        if row < self.above {
            BlockRow::Above(row)
        } else if row < self.above + self.text {
            BlockRow::Text(row - self.above)
        } else {
            BlockRow::Below(row - self.above - self.text)
        }
    }

    /// Whether `row` is a text row or a placeholder. A text row may have no cursor stop.
    pub fn is_stop(&self, row: u32) -> bool {
        matches!(self.row(row), BlockRow::Text(_) | BlockRow::Placeholder)
    }
}

/// Counting text rows separately lets the layout stop partway through a long line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Shape {
    pub(crate) first: u32,
    pub(crate) fold: Option<FoldSpan>,
    pub(crate) above: u32,
    pub(crate) below: u32,
}

impl ViewLayout {
    /// Counts the whole line, even for long lines. A line inside a fold stands for the fold.
    pub fn block_info(&mut self, doc: &Doc<'_>, block: u32) -> BlockInfo {
        let shape = self.block_shape(doc, block);
        let text = match &shape.fold {
            Some(fold) => u32::from(fold.has_row()),
            None => self.line_rows(doc, shape.first),
        };
        BlockInfo {
            first: shape.first,
            fold: shape.fold,
            above: shape.above,
            text,
            below: shape.below,
        }
    }

    pub(crate) fn block_shape(&mut self, doc: &Doc<'_>, block: u32) -> Shape {
        let plain = Shape {
            first: block,
            fold: None,
            above: 0,
            below: 0,
        };
        if doc.plain() {
            return plain;
        }
        if let Some(shape) = self.remembered_shape(doc, block) {
            return shape;
        }
        let shape = match self.fold_at(doc, block) {
            Some(fold) => Shape {
                first: fold.first,
                fold: Some(fold),
                ..plain
            },
            None => {
                let (above, below) = self.virtual_rows(doc, block);
                Shape {
                    above,
                    below,
                    ..plain
                }
            }
        };
        self.remember_shape(block, shape.clone());
        shape
    }

    pub(crate) fn block_row(&mut self, doc: &Doc<'_>, block: u32, row: u32) -> (Shape, BlockRow) {
        let shape = self.block_shape(doc, block);
        if shape.fold.is_some() {
            return (shape, BlockRow::Placeholder);
        }
        if row < shape.above {
            return (shape, BlockRow::Above(row));
        }
        let sub = row - shape.above;
        if doc.plain() {
            return (shape, BlockRow::Text(sub));
        }
        let text = self.line_rows_upto(doc, shape.first, sub + 1);
        let what = if sub < text {
            BlockRow::Text(sub)
        } else {
            BlockRow::Below(sub - text)
        };
        (shape, what)
    }

    /// Stepping in from below needs the last row. Otherwise prefer `block_rows_upto`.
    pub(crate) fn block_rows(&mut self, doc: &Doc<'_>, block: u32) -> u32 {
        self.block_rows_upto(doc, block, u32::MAX)
    }

    pub(crate) fn block_rows_upto(&mut self, doc: &Doc<'_>, block: u32, cap: u32) -> u32 {
        if doc.plain() {
            return self.line_rows_upto(doc, block, cap);
        }
        let shape = self.block_shape(doc, block);
        if let Some(fold) = &shape.fold {
            return u32::from(fold.has_row()).min(cap);
        }
        let Some(left) = cap.checked_sub(shape.above).filter(|&left| left > 0) else {
            return cap;
        };
        let text = self.line_rows_upto(doc, shape.first, left);
        if text < left {
            (shape.above + text).saturating_add(shape.below).min(cap)
        } else {
            cap
        }
    }

    pub(crate) fn has_row(&mut self, doc: &Doc<'_>, block: u32, row: u32) -> bool {
        self.block_rows_upto(doc, block, row.saturating_add(1)) > row
    }

    pub(crate) fn virtual_rows(&mut self, doc: &Doc<'_>, line: u32) -> (u32, u32) {
        let fillers = doc.filler_rows();
        let mut above = if line == 0 {
            fillers.map_or(0, |f| f.before_first())
        } else {
            0
        };
        let mut below = fillers.map_or(0, |f| f.after(line));
        if let Some(decos) = self.decos(doc, line) {
            let cols = self.text_cols();
            above += decos.above.iter().map(|b| block_rows_of(b, cols)).sum::<u32>();
            below += decos.below.iter().map(|b| block_rows_of(b, cols)).sum::<u32>();
        }
        (above, below)
    }

    pub(crate) fn rows_above(&mut self, doc: &Doc<'_>, line: u32) -> u32 {
        self.block_shape(doc, line).above
    }

    pub(crate) fn next_block(&mut self, doc: &Doc<'_>, block: u32) -> Option<u32> {
        let last = if doc.decor().is_some() {
            self.block_shape(doc, block).fold.map_or(block, |f| f.last)
        } else {
            block
        };
        let next = last.checked_add(1)?;
        (next < doc.lines()).then_some(next)
    }

    pub(crate) fn prev_block(&mut self, doc: &Doc<'_>, block: u32) -> Option<u32> {
        let prev = block.checked_sub(1)?;
        Some(self.block_of_line(doc, prev))
    }

    /// Edits can shorten the line under the scroll position. For a block without rows,
    /// prefer the next visible block, falling back to the previous one.
    pub(crate) fn clamp_top(&mut self, doc: &Doc<'_>, t: Top) -> Top {
        let last = doc.lines().saturating_sub(1);
        let mut block = self.block_of_line(doc, t.block.min(last));
        let mut rows = self.block_rows_upto(doc, block, t.row.saturating_add(1));
        if rows == 0 {
            match self.block_with_rows(doc, block) {
                Some(b) => (block, rows) = (b, self.block_rows_upto(doc, b, t.row.saturating_add(1))),
                None => return Top::at(block),
            }
        }
        Top {
            block,
            row: t.row.min(rows.saturating_sub(1)),
            px: t.px,
        }
    }

    fn block_with_rows(&mut self, doc: &Doc<'_>, block: u32) -> Option<u32> {
        let mut at = block;
        while let Some(next) = self.next_block(doc, at) {
            if self.has_row(doc, next, 0) {
                return Some(next);
            }
            at = next;
        }
        at = block;
        while let Some(prev) = self.prev_block(doc, at) {
            if self.has_row(doc, prev, 0) {
                return Some(prev);
            }
            at = prev;
        }
        None
    }
}
