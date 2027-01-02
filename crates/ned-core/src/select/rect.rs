// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The line edits are ported from GNU Emacs's lisp/rect.el and `move-to-column` in src/indent.c
//! (Emacs 32.0.50, GPL-3.0-or-later; docs/legal/THIRD_PARTY.d/editor-ports.md).
//!
//! Rectangles span display columns. The first edit of a block makes one cursor per line.
//! Corners stop at line ends. There are no virtual columns.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{CancelToken, ColumnUnit, Pos, Prio, Version};
use ned_text::{Assoc, ChangeSet, ChangeSetBuilder, PreparedChange, SelSnapshot, Text};

use crate::command::{CmdError, CmdResult, Invocation};
use crate::cx::AsyncCx;
use crate::edit::{EditError, MAX_REPEATED, PASTE_ON_POOL, check_prepared, prepared};
use crate::kill::Cursors;
use crate::option::{INDENT_TABS, TAB_WIDTH, opt};
use crate::registry::{RegisterError, Registrar};
use crate::view::flushed_buffer_of;

/// A line too short for the left column gives an empty range at its end.
/// Edges inside a TAB or wide cluster snap past it. Ranges exclude line breaks.
pub fn ranges(text: &Text, mark: Pos, head: Pos, tab: u32) -> Vec<Range<Pos>> {
    pieces(text, Rect::of(text, mark, head, tab), tab)
        .map(|piece| piece.range)
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piece {
    pub range: Range<Pos>,
    /// The display columns between the line's end and the left column; 0 when the line reaches it.
    pub short: u32,
}

/// Replace whole bytes, retaining the columns outside the selection as spaces.
#[derive(Clone, Debug, Default)]
pub struct Replacement {
    pub range: Range<Pos>,
    pub before: usize,
    pub after: usize,
}

impl Piece {
    pub(super) fn overlaps(&self, text: &Text, rect: Rect, next: &Self, left: u32, tab: u32) -> bool {
        next.range.start < self.range.end
            || next.range.start == self.range.start
                // A partial tab can snap to the start of the next, separate selection.
                && (rect.right > left || self.replacement(text, Some((rect, tab))).range.is_empty())
    }

    pub(super) fn replacement(&self, text: &Text, block: Option<(Rect, u32)>) -> Replacement {
        let (left, right) = block
            .filter(|(block, _)| block.left < block.right)
            .map_or((0, 0), |(block, tab)| block.tab_spaces(text, &self.range, tab));
        Replacement {
            range: self.range.start - usize::from(left > 0)..self.range.end,
            before: self.short as usize + left,
            after: right,
        }
    }
}

fn piece(text: &Text, rect: Rect, line: u32, tab: u32) -> Piece {
    let unit = ColumnUnit::Display { tab };
    let start = text.from_line_col(line, rect.left, unit);
    let end = text.from_line_col(line, rect.right, unit);
    let reached = text.to_line_col(start, unit).1;
    Piece {
        range: start..end,
        short: rect.left.saturating_sub(reached),
    }
}

pub fn pieces(text: &Text, rect: Rect, tab: u32) -> impl Iterator<Item = Piece> + '_ {
    (rect.top..=rect.bottom).map(move |line| piece(text, rect, line, tab))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Indent {
    pub tab_width: u32,
    pub tabs: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub top: u32,
    pub bottom: u32,
    pub left: u32,
    pub right: u32,
}

impl Rect {
    pub fn of(text: &Text, a: Pos, b: Pos, tab_width: u32) -> Rect {
        let unit = ColumnUnit::Display { tab: tab_width };
        let (la, ca) = text.to_line_col(a, unit);
        let (lb, cb) = text.to_line_col(b, unit);
        Rect {
            top: la.min(lb),
            bottom: la.max(lb),
            left: ca.min(cb),
            right: ca.max(cb),
        }
    }

    fn width(self) -> usize {
        (self.right - self.left) as usize
    }

    fn rows(self, text: &Text, tab: u32) -> impl Iterator<Item = Arc<str>> + '_ {
        (self.top..=self.bottom).map(move |l| Line::of(text, l, tab).extract(self))
    }

    pub(crate) fn height(self) -> usize {
        (self.bottom - self.top) as usize + 1
    }

    fn check_size(self, text: &Text, indent: Indent, op: &RectangleOp, cancel: &CancelToken) -> CmdResult {
        match op {
            RectangleOp::String(s) => self.check_insert_size(text, indent, s.len(), cancel),
            RectangleOp::Delete => Ok(()),
            _ if self.width().saturating_mul(self.height()) > MAX_REPEATED => Err(too_large()),
            _ => Ok(()),
        }
    }

    /// Byte ranges snap past a tab. Retain its columns outside the rectangle,
    /// even when both edges fall inside the same tab.
    pub(super) fn tab_spaces(self, text: &Text, r: &Range<Pos>, tab: u32) -> (usize, usize) {
        let unit = ColumnUnit::Display { tab };
        let over = |p: Pos, col| {
            if p > 0 && text.rope().byte(p - 1) == b'\t' {
                text.to_line_col(p, unit).1.saturating_sub(col)
            } else {
                0
            }
        };
        let left = if over(r.start, self.left) > 0 {
            self.left - text.to_line_col(r.start - 1, unit).1
        } else {
            0
        };
        (left as usize, over(r.end, self.right) as usize)
    }

    pub(super) fn check_insert_size(
        self,
        text: &Text,
        indent: Indent,
        row_bytes: usize,
        cancel: &CancelToken,
    ) -> CmdResult {
        let mut remaining = row_bytes
            .checked_mul(self.height())
            .and_then(|n| MAX_REPEATED.checked_sub(n))
            .ok_or_else(too_large)?;
        // Padding or a split left tab uses at most `left` spaces. The right tab can add one stop.
        let extra = (self.left as usize).saturating_add(indent.tab_width as usize);
        if extra.saturating_mul(self.height()) > remaining {
            let unit = ColumnUnit::Display {
                tab: indent.tab_width,
            };
            for line in self.top..=self.bottom {
                cancel.check()?;
                let end = text.to_line_col(text.line_range(line).end, unit).1;
                let (tabs, spaces) = padding(end, self.left, indent);
                if self.left < self.right && end > self.left {
                    let range =
                        text.from_line_col(line, self.left, unit)..text.from_line_col(line, self.right, unit);
                    let (left, right) = self.tab_spaces(text, &range, indent.tab_width);
                    let right = if indent.tabs { right.min(1) } else { right };
                    remaining = remaining.checked_sub(left + right).ok_or_else(too_large)?;
                }
                remaining = remaining.checked_sub(tabs + spaces).ok_or_else(too_large)?;
            }
        }
        Ok(())
    }
}

pub fn too_large() -> CmdError {
    CmdError::user(format!(
        "Rectangle requires more than {} MiB of text",
        MAX_REPEATED >> 20
    ))
}

/// `head` and `mark` refer to the changed text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RectEdit {
    pub change: ChangeSet,
    pub head: Pos,
    pub mark: Pos,
}

/// Wide clusters can make the returned rows differ in width. With `fill`,
/// a line too short for the left column is padded to it.
pub fn kill(text: &Text, head: Pos, mark: Pos, tab_width: u32, fill: bool) -> (RectEdit, Vec<Arc<str>>) {
    let mut killed = Vec::new();
    let Ok(edit) = on_lines(text, head, mark, tab_width, |line, _, rect| {
        killed.push(kill_line(line, rect, tab_width, fill));
        Ok::<(), std::convert::Infallible>(())
    });
    (edit, killed)
}

fn kill_line(line: &mut Line, rect: Rect, tab_width: u32, fill: bool) -> Arc<str> {
    let indent = Indent {
        tab_width,
        tabs: false,
    };
    let start = if fill { Force::Pad } else { Force::Coerce };
    let part = if line.move_to_column(rect.left, start, indent) < rect.left {
        " ".repeat(rect.width())
    } else {
        let from = line.point;
        line.move_to_column(rect.right, Force::Pad, indent);
        line.delete(from..line.point)
    };
    Arc::from(part)
}

pub enum RectangleOp {
    Kill,
    /// Save the columns and leave insertion cursors where the rectangle started.
    KillToEdge,
    /// Save the columns even when read-only text prevents removal.
    KillOrCopy,
    Delete,
    /// Shift the text to the right by the rectangle's width.
    Open,
    Clear,
    String(Arc<str>),
}

impl RectangleOp {
    // Check the input first: even finding the corners' display columns can scan a long line.
    pub(crate) fn on_pool(&self, text: &Text, head: Pos, mark: Pos, tab: u32) -> bool {
        let input = text.line_range(text.line_of(head.max(mark))).end
            - text.line_range(text.line_of(head.min(mark))).start;
        if input > PASTE_ON_POOL {
            return true;
        }
        let rect = Rect::of(text, head, mark, tab);
        let per_row = match self {
            Self::String(s) => s.len().saturating_add(rect.left as usize),
            Self::Delete => 0,
            _ => rect.width(),
        };
        input.saturating_add(per_row.saturating_mul(rect.height())) > PASTE_ON_POOL
    }
}

fn edit_line(line: &mut Line, rect: Rect, indent: Indent, op: &RectangleOp) {
    let force = if matches!(op, RectangleOp::String(_)) {
        Force::Pad
    } else {
        Force::Coerce
    };
    let col = line.move_to_column(rect.left, force, indent);
    let start = line.point;
    match op {
        RectangleOp::Open if col == rect.left && start < line.text.len() => {
            line.indent_to(rect.right, indent);
        }
        RectangleOp::Clear if col == rect.left => {
            if line.col(line.text.len()) <= rect.right {
                line.delete(start..line.text.len());
            } else {
                let end = line.move_to_column(rect.right, Force::Pad, indent);
                line.delete(start..line.point);
                line.indent_to(end, indent);
            }
        }
        RectangleOp::Delete | RectangleOp::String(_) if col >= rect.left => {
            line.move_to_column(rect.right, Force::Coerce, indent);
            line.replace(start..line.point, "");
            if let RectangleOp::String(s) = op {
                line.insert(s);
            }
        }
        _ => {}
    }
}

pub(crate) struct Edited {
    pub change: ChangeSet,
    pub killed: Vec<Arc<str>>,
    pub edges: super::ops::BlockRows,
}

/// Share the paste targets' order and overlap rule. A merged span is
/// handled at its leftmost block when cutting from right to left.
fn row_parts(
    text: &Text,
    blocks: &[Rect],
    group: &[(u32, usize)],
    tab: u32,
) -> smallvec::SmallVec<[(usize, Rect); 1]> {
    let mut parts = smallvec::SmallVec::<[(usize, Rect); 1]>::new();
    for (k, &(row, i)) in group.iter().enumerate() {
        let block = blocks[i];
        if let Some((_, last)) = parts.last_mut()
            && piece(text, *last, row, tab).overlaps(
                text,
                *last,
                &piece(text, block, row, tab),
                block.left,
                tab,
            )
        {
            last.right = last.right.max(block.right);
        } else {
            parts.push((k, block));
        }
    }
    parts
}

/// Corners and row numbers belong to the input. On a shared line the rightmost edit
/// goes first, so it cannot change the display columns used by its neighbours.
pub(crate) fn edit(
    text: &Text,
    selections: &mut SelSnapshot,
    indent: Indent,
    op: &RectangleOp,
    cancel: &CancelToken,
) -> Result<Edited, CmdError> {
    let indent = Indent {
        tabs: indent.tabs && !matches!(op, RectangleOp::Delete),
        ..indent
    };
    let tab = indent.tab_width;
    let kill = matches!(
        op,
        RectangleOp::Kill | RectangleOp::KillToEdge | RectangleOp::KillOrCopy
    );
    let edges = matches!(op, RectangleOp::KillToEdge | RectangleOp::Delete);
    let mut blocks = Vec::new();
    let mut rows = Vec::new();
    for (i, s) in selections.sels.iter().enumerate() {
        cancel.check()?;
        let block = Rect::of(text, s.head, s.mark.unwrap_or(s.head), tab);
        blocks.push(block);
        if s.mark.is_some() || matches!(op, RectangleOp::KillToEdge) {
            block.check_size(text, indent, op, cancel)?;
            rows.extend((block.top..=block.bottom).map(|row| (row, i)));
        }
    }
    rows.sort_unstable_by_key(|&(row, i)| (row, blocks[i].left, i));
    let mut removed = Vec::new();
    let mut remaining = MAX_REPEATED;
    let mut cursors = super::ops::BlockRows::default();
    let mut builder = ChangeSet::builder(text.len());
    let mut length = text.len();
    let mut result = selections.sels.to_vec();
    for group in rows.chunk_by(|a, b| a.0 == b.0) {
        cancel.check()?;
        let row = group[0].0;
        let range = text.line_range(row);
        let start = range.start;
        let after = start + length - text.len();
        let mut line = Line::of(text, row, tab);
        line.markers.resize(group.len(), [None; 3]);
        let mut shared = (group.len() > 1).then(|| ChangeSet::empty(range.len()));
        for (k, &(_, i)) in group.iter().enumerate() {
            let s = selections.sels[i];
            if text.line_of(s.head) == row {
                line.markers[k][HEAD] = Some(s.head - start);
            }
            if let Some(mark) = s.mark.filter(|&m| text.line_of(m) == row) {
                line.markers[k][MARK] = Some(mark - start);
            }
        }
        let first_part = removed.len();
        let mut parts = if kill {
            row_parts(text, &blocks, group, tab)
        } else {
            smallvec::SmallVec::new()
        };
        let mut right = u32::MAX;
        for (k, &(_, i)) in group.iter().enumerate().rev() {
            cancel.check()?;
            let mut rect = blocks[i];
            rect.right = rect.right.min(right);
            right = rect.left;
            if let Some(&(_, span)) = parts.last().filter(|(index, _)| *index == k) {
                parts.pop();
                let part = kill_line(&mut line, span, tab, false);
                remaining = remaining.checked_sub(part.len()).ok_or_else(too_large)?;
                removed.push(part);
            } else if !kill {
                edit_line(&mut line, rect, indent, op);
            }
            if let Some(changes) = &mut shared {
                // Keep untouched gaps out of the change, including their anchors and spans.
                let mut part = ChangeSet::builder(line.old.len());
                line.record(&mut part, 0);
                *changes = changes.compose(&part.build());
                line.old.clone_from(&line.text);
                line.touched = None;
            }
            if edges {
                let at = line.seek(rect.left).0;
                line.markers[k][EDGE] = Some(at);
            }
            if row == rect.bottom && matches!(op, RectangleOp::String(_)) {
                line.markers[k][HEAD] = Some(line.point);
            } else if row == rect.top && matches!(op, RectangleOp::Open) {
                // Open returns to the original character position even if a tab expanded.
                let s = selections.sels[i];
                let (_, col) = text.to_line_col(s.head.min(s.mark.unwrap_or(s.head)), ColumnUnit::Char);
                line.markers[k][HEAD] = Some(line.cols.from_line_col(0, col, ColumnUnit::Char));
            }
        }
        removed[first_part..].reverse();
        for (k, &(_, i)) in group.iter().enumerate() {
            let block = blocks[i];
            let s = &mut result[i];
            s.goal = None;
            if let Some(offset) = line.markers[k][HEAD]
                && (!matches!(op, RectangleOp::Open) || row == block.top)
            {
                s.head = after + offset;
            }
            if let Some(offset) = line.markers[k][MARK] {
                s.mark = Some(after + offset);
            }
            if let Some(offset) = line.markers[k][EDGE] {
                let at = after + offset;
                let short = if offset == line.text.len() {
                    block
                        .left
                        .saturating_sub(text.to_line_col(range.end, ColumnUnit::Display { tab }).1)
                } else {
                    0
                };
                if i == selections.primary && row == text.line_of(selections.sels[i].head) {
                    cursors.primary = cursors.pieces.len();
                }
                cursors.pieces.push(Piece { range: at..at, short });
            }
        }
        length = length - range.len() + line.text.len();
        if let Some(changes) = shared {
            for edit in changes.edits() {
                builder.replace_shared(start + edit.at.start..start + edit.at.end, &edit.text);
            }
        } else {
            line.record(&mut builder, start);
        }
    }
    let change = builder.build();
    for s in &mut result {
        if s.mark.is_none() && !matches!(op, RectangleOp::KillToEdge) {
            s.head = change.map(s.head, Assoc::Before);
        }
    }
    selections.sels = result.into();
    selections.region = ned_text::RegionState::Inactive;
    selections.rect = false;
    Ok(Edited {
        change,
        killed: removed,
        edges: cursors,
    })
}

pub struct Region {
    text: Text,
    base: Version,
    cursors: Cursors,
    selections: ned_text::SelSnapshot,
    indent: Indent,
}

impl Region {
    /// Read the corners before prompting, so a failed or cancelled prompt cannot change the region.
    pub fn snapshot(core: &AsyncCx, inv: &Invocation) -> Result<Self, CmdError> {
        core.update(|cx| {
            let ed = cx.editor();
            let b = flushed_buffer_of(ed, inv.view)?;
            if b != inv.buffer {
                return Err(prepared::changed());
            }
            if let Some(refusal) = crate::view::rows::rectangle_refusal(ed, inv.view) {
                return Err(CmdError::user(refusal));
            }
            let sels = &ed.views[inv.view].sels;
            super::ops::region_or_mark(sels.primary())?;
            let indent = Indent {
                tab_width: opt(ed, TAB_WIDTH, b, inv.view),
                tabs: opt(ed, INDENT_TABS, b, inv.view),
            };
            let buffer = ed.buffers.get(b).ok_or_else(prepared::changed)?;
            Ok(Self {
                text: buffer.text().clone(),
                base: buffer.version(),
                cursors: Cursors::of(&ed.views[inv.view]),
                selections: sels.snapshot(),
                indent,
            })
        })?
    }

    pub async fn apply(self, core: &AsyncCx, inv: &Invocation, op: RectangleOp) -> CmdResult {
        let Self {
            text,
            base,
            cursors,
            mut selections,
            indent,
        } = self;
        let large = selections.sels.iter().any(|s| {
            s.mark
                .is_some_and(|m| op.on_pool(&text, s.head, m, indent.tab_width))
        });
        let copy_on_refusal = matches!(op, RectangleOp::KillOrCopy);
        let build = move |cancel: &CancelToken| {
            let edited = edit(&text, &mut selections, indent, &op, cancel)?;
            cancel.check()?;
            let edge = matches!(op, RectangleOp::KillToEdge).then_some(edited.edges);
            let change = PreparedChange::from_edits(&text, base, edited.change);
            Ok((change, selections, edited.killed, edge))
        };
        let (change, selections, killed, edge) = prepare(core, inv, large, build).await?;
        let refused = core.update(|cx| {
            if let Some(error) = refusal(cx.editor(), inv, &change)? {
                return Ok::<_, CmdError>(Some(error));
            }
            let stayed = cursors.stayed(cx.editor(), inv);
            cx.edit(inv.buffer)
                .map_err(|e| CmdError::user(e.to_string()))?
                .apply_prepared(change)
                .map_err(prepared::refused)?;
            if stayed {
                if let Some(edge) = edge {
                    edge.place_edge(cx.editor(), inv.view)?;
                } else {
                    cx.editor().flush(inv.buffer);
                    cx.editor().views[inv.view].sels.restore(&selections);
                }
            }
            Ok(None)
        })??;
        if let Some(error) = refused {
            if copy_on_refusal {
                crate::kill::save_refused_rectangle(core, inv).await?;
            }
            return Err(error);
        }
        if !killed.is_empty() {
            core.update(|cx| crate::kill::record_rectangle(cx, inv, killed))?;
        }
        Ok(())
    }
}

/// Read-only text permits copying on refusal. A stale snapshot does not.
pub(crate) fn refusal(
    ed: &mut crate::editor::Editor,
    inv: &Invocation,
    change: &PreparedChange,
) -> Result<Option<CmdError>, CmdError> {
    if flushed_buffer_of(ed, inv.view)? != inv.buffer {
        return Err(prepared::changed());
    }
    match check_prepared(ed, inv.buffer, change) {
        Ok(()) => Ok(None),
        Err(err @ EditError::ReadOnly(_)) => Ok(Some(prepared::refused(err))),
        Err(err) => Err(prepared::refused(err)),
    }
}

pub(crate) async fn prepare<T: Send + 'static>(
    core: &AsyncCx,
    inv: &Invocation,
    large: bool,
    build: impl FnOnce(&CancelToken) -> Result<T, CmdError> + Send + 'static,
) -> Result<T, CmdError> {
    let result = if large {
        let _activity = crate::redisplay::modeline::RunningActivity::begin(
            core,
            "rectangle",
            "Editing rectangle".into(),
        )?;
        core.services()
            .cpu
            .run(Prio::Interactive, inv.cancel.clone(), build)
            .await??
    } else {
        build(&inv.cancel)?
    };
    inv.cancel.check()?;
    Ok(result)
}

pub fn extract(text: &Text, a: Pos, b: Pos, tab_width: u32) -> Vec<Arc<str>> {
    let rect = Rect::of(text, a, b, tab_width);
    rect.rows(text, tab_width).collect()
}

/// A short line can yield a full row of spaces, so copies need the same size limit as kills.
pub fn copy_rows(
    text: &Text,
    a: Pos,
    b: Pos,
    tab_width: u32,
    cancel: &CancelToken,
) -> Result<Vec<Arc<str>>, CmdError> {
    let rect = Rect::of(text, a, b, tab_width);
    rect.check_size(
        text,
        Indent {
            tab_width,
            tabs: false,
        },
        &RectangleOp::Kill,
        cancel,
    )?;
    let mut remaining = MAX_REPEATED;
    rect.rows(text, tab_width)
        .map(|row| {
            cancel.check()?;
            remaining = remaining.checked_sub(row.len()).ok_or_else(too_large)?;
            Ok(row)
        })
        .collect()
}

/// Emit one clipboard part per paste destination, including when two
/// rectangles meet in reverse column order on the same line.
pub(crate) fn copy_blocks(
    text: &Text,
    ranges: &[Range<Pos>],
    tab: u32,
    cancel: &CancelToken,
) -> Result<Vec<Arc<str>>, CmdError> {
    if let [one] = ranges {
        return copy_rows(text, one.start, one.end, tab, cancel);
    }
    let mut blocks = Vec::with_capacity(ranges.len());
    let mut rows = Vec::new();
    let indent = Indent {
        tab_width: tab,
        tabs: false,
    };
    for (i, range) in ranges.iter().enumerate() {
        cancel.check()?;
        let rect = Rect::of(text, range.start, range.end, tab);
        rect.check_size(text, indent, &RectangleOp::Kill, cancel)?;
        rows.extend((rect.top..=rect.bottom).map(|row| (row, i)));
        blocks.push(rect);
    }
    rows.sort_unstable_by_key(|&(row, i)| (row, blocks[i].left, i));
    let mut parts = Vec::with_capacity(rows.len());
    let mut remaining = MAX_REPEATED;
    for group in rows.chunk_by(|a, b| a.0 == b.0) {
        cancel.check()?;
        let line = Line::of(text, group[0].0, tab);
        for (_, rect) in row_parts(text, &blocks, group, tab) {
            let part = line.extract(rect);
            remaining = remaining.checked_sub(part.len()).ok_or_else(too_large)?;
            parts.push(part);
        }
    }
    Ok(parts)
}

/// Yanking over a block inserts once at its upper-left corner, padding short lines.
pub(crate) fn clear_for_yank(
    text: &Text,
    sels: &ned_text::SelectionSet,
    tab: u32,
    cancel: &CancelToken,
) -> Result<(ChangeSet, Pos), CmdError> {
    let primary = *sels.primary();
    let mut builder = ChangeSet::builder(text.len());
    let mut at = primary.head;
    let mut offset = 0;
    if sels.rect
        && let Some(mark) = primary.mark
    {
        let block = Rect::of(text, primary.head, mark, tab);
        let mut remaining = MAX_REPEATED;
        for (i, piece) in pieces(text, block, tab).enumerate() {
            cancel.check()?;
            let row = piece.replacement(text, Some((block, tab)));
            if i == 0 {
                at = row.range.start;
                offset = row.before;
            }
            let spaces = row.before + row.after;
            remaining = remaining.checked_sub(spaces).ok_or_else(too_large)?;
            builder.replace(row.range, &" ".repeat(spaces));
        }
    } else {
        for selection in sels.as_slice() {
            cancel.check()?;
            if let Some(range) = selection.range() {
                builder.replace(range, "");
            }
        }
    }
    let change = builder.build();
    let start = change.map(at, Assoc::Before) + offset;
    Ok((change, start))
}

/// Bound the work before computing a display column. Even a small register can
/// require many new lines, each padded all the way to the insertion column.
pub(crate) fn yank_on_pool(text: &Text, at: Pos, rows: usize, bytes: usize, tab: u32) -> bool {
    let first = text.line_of(at);
    let last = first.saturating_add(u32::try_from(rows.saturating_sub(1)).unwrap_or(u32::MAX));
    let end = text.line_range(last.min(text.line_of(text.len()))).end;
    let input = end - text.line_range(first).start;
    let work = input.saturating_add(bytes);
    if work > PASTE_ON_POOL {
        return true;
    }
    let col = text.to_line_col(at, ColumnUnit::Display { tab }).1;
    work.saturating_add((col.max(tab) as usize).saturating_mul(rows.saturating_sub(1))) > PASTE_ON_POOL
}

/// Count actual padding bytes before allocating. Existing text and TABs can save most of them.
fn check_yank_size(
    text: &Text,
    first: u32,
    col: u32,
    lines: &[Arc<str>],
    indent: Indent,
    eol: &str,
    cancel: &CancelToken,
) -> CmdResult {
    let unit = ColumnUnit::Display {
        tab: indent.tab_width,
    };
    let last = text.line_of(text.len());
    let (tabs, spaces) = padding(0, col, indent);
    let mut remaining = MAX_REPEATED;
    for (k, part) in lines.iter().enumerate() {
        cancel.check()?;
        let line = first.saturating_add(u32::try_from(k).unwrap_or(u32::MAX));
        let extra = if line > last {
            tabs + spaces + eol.len()
        } else if k == 0 {
            0
        } else {
            let at = text.from_line_col(line, col, unit);
            let reached = text.to_line_col(at, unit).1;
            if reached > col && text.rope().byte(at - 1) == b'\t' {
                // A split TAB becomes spaces up to the insertion and indentation after it.
                let before = text.to_line_col(at - 1, unit).1;
                let (tabs, spaces) = padding(col, reached, indent);
                (col - before) as usize + tabs + spaces
            } else {
                let (tabs, spaces) = padding(reached, col, indent);
                tabs + spaces
            }
        };
        remaining = remaining
            .checked_sub(part.len())
            .and_then(|n| n.checked_sub(extra))
            .ok_or_else(too_large)?;
    }
    Ok(())
}

/// The mark stays at `at` and point follows the last inserted row.
/// Padding counts toward the rectangle size limit.
pub fn yank(
    text: &Text,
    at: Pos,
    lines: &[Arc<str>],
    indent: Indent,
    eol: &str,
    cancel: &CancelToken,
) -> Result<RectEdit, CmdError> {
    cancel.check()?;
    let first = text.line_of(at);
    // A line's text ends before its line break, so a point between a CR and its LF counts as the end.
    let at = at.min(text.line_range(first).end);
    let (_, col) = text.to_line_col(
        at,
        ColumnUnit::Display {
            tab: indent.tab_width,
        },
    );
    check_yank_size(text, first, col, lines, indent, eol, cancel)?;
    let last = text.line_of(text.len());
    let mut builder = ChangeSet::builder(text.len());
    let mut tail = String::new();
    let mut pad = None;
    let mut head = Placed::Line(first, at - text.line_range(first).start);
    let mut mark = head;
    for (k, part) in lines.iter().enumerate() {
        cancel.check()?;
        let line = u32::try_from(k).map_or(u32::MAX, |k| first.saturating_add(k));
        if line > last {
            tail.push_str(eol);
            let pad = pad.get_or_insert_with(|| whitespace(0, col, indent));
            tail.push_str(pad);
            tail.push_str(part);
            head = Placed::End;
            continue;
        }
        let start = text.line_range(line).start;
        let mut edited = Line::of(text, line, indent.tab_width);
        if k == 0 {
            edited.point = at - start;
            edited.markers[0][MARK] = Some(edited.point);
        } else {
            edited.move_to_column(col, Force::Pad, indent);
        }
        edited.insert(part);
        edited.record(&mut builder, start);
        head = Placed::Line(line, edited.point);
        if let Some(offset) = edited.markers[0][MARK] {
            mark = Placed::Line(line, offset);
        }
    }
    if !tail.is_empty() {
        builder.insert(text.len(), &tail);
    }
    let change = builder.build();
    let place = |p: Placed| match p {
        Placed::Line(line, offset) => change.map(text.line_range(line).start, Assoc::Before) + offset,
        Placed::End => change.len_after(),
    };
    let (head, mark) = (place(head), place(mark));
    Ok(RectEdit { change, head, mark })
}

/// A repeated exchange switches diagonals, keeping each corner's column where possible.
pub fn corners(text: &Text, head: Pos, mark: Pos, tab_width: u32, repeated: bool) -> (Pos, Pos) {
    if !repeated {
        return (mark, head);
    }
    let unit = ColumnUnit::Display { tab: tab_width };
    let (lp, cp) = text.to_line_col(head, unit);
    let (lm, cm) = text.to_line_col(mark, unit);
    (text.from_line_col(lm, cp, unit), text.from_line_col(lp, cm, unit))
}

#[derive(Clone, Copy)]
enum Placed {
    Line(u32, usize),
    End,
}

fn on_lines<E>(
    text: &Text,
    head: Pos,
    mark: Pos,
    tab_width: u32,
    mut each: impl FnMut(&mut Line, u32, Rect) -> Result<(), E>,
) -> Result<RectEdit, E> {
    let rect = Rect::of(text, head, mark, tab_width);
    let (head_line, mark_line) = (text.line_of(head), text.line_of(mark));
    let mut builder = ChangeSet::builder(text.len());
    let mut moved = [0; 2];
    for l in rect.top..=rect.bottom {
        let start = text.line_range(l).start;
        let mut line = Line::of(text, l, tab_width);
        if l == head_line {
            line.markers[0][HEAD] = Some(head - start);
        }
        if l == mark_line {
            line.markers[0][MARK] = Some(mark - start);
        }
        each(&mut line, l, rect)?;
        for (slot, offset) in moved.iter_mut().zip(line.markers[0]) {
            if let Some(offset) = offset {
                *slot = offset;
            }
        }
        line.record(&mut builder, start);
    }
    let change = builder.build();
    let after = |line: u32, offset: usize| change.map(text.line_range(line).start, Assoc::Before) + offset;
    Ok(RectEdit {
        head: after(head_line, moved[HEAD]),
        mark: after(mark_line, moved[MARK]),
        change,
    })
}

const HEAD: usize = 0;
const MARK: usize = 1;
const EDGE: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Force {
    /// A TAB that spans the column turns into spaces up to it. A short line stays short.
    Coerce,
    /// As `Coerce`, and a short line is padded to the column.
    Pad,
}

/// The command's `point` moves independently of the selection's head and mark.
struct Line {
    old: String,
    text: String,
    cols: Text,
    tab_width: u32,
    point: usize,
    markers: smallvec::SmallVec<[[Option<usize>; 3]; 1]>,
    /// Byte range in the current text, even where the replacement matches the original.
    touched: Option<Range<usize>>,
}

impl Line {
    fn of(text: &Text, l: u32, tab_width: u32) -> Line {
        let old = text.slice(text.line_range(l)).to_string();
        Line {
            cols: Text::from(old.as_str()),
            text: old.clone(),
            old,
            tab_width,
            point: 0,
            markers: smallvec::smallvec![[None; 3]],
            touched: None,
        }
    }

    fn unit(&self) -> ColumnUnit {
        ColumnUnit::Display { tab: self.tab_width }
    }

    fn col(&self, at: usize) -> u32 {
        self.cols.to_line_col(at, self.unit()).1
    }

    /// The first cluster start at or past column `goal` (the end of a short line) and its column.
    fn seek(&self, goal: u32) -> (usize, u32) {
        let at = self.cols.from_line_col(0, goal, self.unit());
        (at, self.col(at))
    }

    fn move_to_column(&mut self, goal: u32, force: Force, indent: Indent) -> u32 {
        let (at, col) = self.seek(goal);
        self.point = at;
        if col > goal && self.text[..at].ends_with('\t') {
            let tab = at - 1;
            let spaces = " ".repeat((goal - self.col(tab)) as usize);
            let goal_at = tab + spaces.len();
            self.replace(tab..at, &spaces);
            self.point = goal_at;
            self.indent_to(col, indent);
            self.point = goal_at;
            return goal;
        }
        if col < goal && force == Force::Pad {
            self.indent_to(goal, indent);
            return goal;
        }
        col
    }

    fn indent_to(&mut self, col: u32, indent: Indent) {
        let pad = whitespace(self.col(self.point), col, indent);
        self.insert(&pad);
    }

    /// Inserts `s` at point; point goes after it, markers at point stay before it.
    fn insert(&mut self, s: &str) {
        let at = self.point;
        self.replace(at..at, s);
        self.point = at + s.len();
    }

    fn delete(&mut self, r: Range<usize>) -> String {
        let removed = self.text[r.clone()].to_owned();
        self.replace(r, "");
        removed
    }

    /// Treat replacement as insertion followed by deletion so markers at the start stay put.
    fn replace(&mut self, r: Range<usize>, s: &str) {
        self.text.replace_range(r.clone(), s);
        self.cols = Text::from(self.text.as_str());
        let moved = |p: usize| {
            if p <= r.start {
                p
            } else if p <= r.end {
                r.start + s.len()
            } else {
                p - r.len() + s.len()
            }
        };
        let end = r.start + s.len();
        self.touched = Some(match self.touched.take() {
            Some(t) => t.start.min(r.start)..moved(t.end).max(end),
            None => r.start..end,
        });
        self.point = moved(self.point);
        for m in self.markers.iter_mut().flatten().flatten() {
            *m = moved(*m);
        }
    }

    fn extract(&self, rect: Rect) -> Arc<str> {
        let (start, start_col) = self.seek(rect.left);
        let (end, end_col) = self.seek(rect.right);
        // Both edges can snap past the same TAB. Only its selected columns belong to the row.
        let before = start_col.min(rect.right).saturating_sub(rect.left);
        let after = rect.right.saturating_sub(end_col.max(rect.left));
        let mut out = " ".repeat(before as usize);
        // The columns are counted on from the last TAB, so a line costs one walk however many it holds.
        let (mut from, mut from_col) = (start, start_col);
        for (i, c) in self.text[start..end].char_indices() {
            if c == '\t' {
                let at = start + i;
                let col = self.col_from(from, from_col, at);
                (from, from_col) = (at + 1, self.col_from(at, col, at + 1));
                let width = from_col.min(rect.right).saturating_sub(col);
                out.extend(std::iter::repeat_n(' ', width as usize));
            } else {
                out.push(c);
            }
        }
        out.extend(std::iter::repeat_n(' ', after as usize));
        Arc::from(out)
    }

    fn col_from(&self, from: usize, from_col: u32, at: usize) -> u32 {
        self.cols
            .display_column_from(from, from_col, at, self.tab_width, usize::MAX, |_, _| {})
    }

    fn record(&self, builder: &mut ChangeSetBuilder, start: Pos) {
        if let Some(touched) = &self.touched
            && let Some((range, with)) = difference(&self.old, &self.text, touched)
        {
            builder.replace(start + range.start..start + range.end, with);
        }
    }
}

/// Trim only outside `touched` so inserting text beside an identical copy
/// moves anchors at the actual insertion point.
fn difference<'a>(old: &str, new: &'a str, touched: &Range<usize>) -> Option<(Range<usize>, &'a str)> {
    if old == new {
        return None;
    }
    let mut prefix = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count()
        .min(touched.start);
    while !old.is_char_boundary(prefix) || !new.is_char_boundary(prefix) {
        prefix -= 1;
    }
    let room = (old.len().min(new.len()) - prefix).min(new.len() - touched.end);
    let mut suffix = old
        .bytes()
        .rev()
        .zip(new.bytes().rev())
        .take(room)
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(old.len() - suffix) || !new.is_char_boundary(new.len() - suffix) {
        suffix -= 1;
    }
    Some((prefix..old.len() - suffix, &new[prefix..new.len() - suffix]))
}

pub fn whitespace(from: u32, to: u32, indent: Indent) -> String {
    let (tabs, spaces) = padding(from, to, indent);
    let mut out = "\t".repeat(tabs);
    out.push_str(&" ".repeat(spaces));
    out
}

fn padding(from: u32, to: u32, indent: Indent) -> (usize, usize) {
    let tab = indent.tab_width.max(1);
    if indent.tabs && to / tab > from / tab {
        ((to / tab - from / tab) as usize, (to % tab) as usize)
    } else {
        (0, to.saturating_sub(from) as usize)
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::DelSel;
    use crate::cx::Cx;
    use crate::select::ops::{block_edge, block_to_cursors, check_block_insert};
    use crate::server::tests::TestCore;

    const SPACES: Indent = Indent {
        tab_width: 4,
        tabs: false,
    };

    #[test]
    fn padded_rectangles_use_the_pool_and_respect_the_insertion_limit() {
        let wide = "x".repeat(16_000);
        let source = format!("{wide}{}{wide}", "\n".repeat(32_000));
        let text = Text::from(source.as_str());
        let cancel = CancelToken::detached();
        let string = RectangleOp::String(Arc::from("X"));
        assert!(text.len() < PASTE_ON_POOL);
        for (mark, op) in [(16_000, string), (0, RectangleOp::Kill)] {
            assert!(op.on_pool(&text, text.len(), mark, 4));
            let rect = Rect::of(&text, text.len(), mark, 4);
            assert!(rect.check_size(&text, SPACES, &op, &cancel).is_err());
        }
        let small = Text::from("ab\n\nab");
        assert!(!RectangleOp::Kill.on_pool(&small, small.len(), 0, 4));
        cancel.cancel();
        assert!(matches!(
            copy_rows(&small, 0, small.len(), 4, &cancel),
            Err(CmdError::Cancelled)
        ));
    }

    fn after(text: &str, change: &ChangeSet) -> String {
        let mut t = Text::from(text);
        change.apply(&mut t);
        t.slice(0..t.len()).to_string()
    }

    fn lines(parts: &[&str]) -> Vec<Arc<str>> {
        parts.iter().map(|p| Arc::from(*p)).collect()
    }

    fn select_block(cx: &mut Cx<'_>, source: &str, mark: Pos) -> Invocation {
        let inv = cx.editor().test_invocation(ned_base::CommandId(0));
        cx.edit(inv.buffer).unwrap().insert(0, source).unwrap();
        crate::edit::commit::commit_buffer(cx, inv.buffer);
        let sels = &mut cx.editor().views[inv.view].sels;
        sels.update(|_, s| {
            s.mark = Some(mark);
            s.head = source.len();
        });
        sels.set_region(ned_text::RegionState::Active);
        sels.set_rect(true);
        inv
    }

    #[test]
    fn a_block_charges_only_missing_columns_alongside_each_copy() {
        let t = TestCore::new();
        t.update(|cx| {
            let inv = select_block(cx, "\t\nabc\n\t", 1);
            let ed = cx.editor();
            // Three copies leave one byte for the space after "abc".
            let row = MAX_REPEATED / 3;
            assert_eq!(check_block_insert(ed, &inv, row).unwrap(), 3);
            assert!(check_block_insert(ed, &inv, row + 1).is_err());
            assert!(check_block_insert(ed, &inv, usize::MAX).is_err());
            assert!(ed.views[inv.view].sels.rect);
        });
    }

    #[test]
    fn typed_bytes_padding_and_retained_tab_columns_share_the_limit() {
        let t = TestCore::new();
        t.update(|cx| {
            let inv = select_block(cx, "abcd\n\t\n\t\n\nabcd", 3);
            // Each tab keeps three columns. The short row needs three more.
            let row = (MAX_REPEATED - 9) / 5;
            assert_eq!(check_block_insert(cx.editor(), &inv, row).unwrap(), 5);
            assert!(check_block_insert(cx.editor(), &inv, row + 1).is_err());
            assert!(cx.editor().views[inv.view].sels.rect);
        });
    }

    #[test]
    fn excessive_padding_leaves_the_block_or_its_waiting_edge_intact() {
        let wide = "x".repeat(16_384);
        let source = format!("{wide}{}{wide}", "\n".repeat(4098));
        let t = TestCore::new();
        t.update(|cx| {
            let inv = select_block(cx, &source, wide.len());
            for edge in [false, true] {
                if edge {
                    assert!(block_edge(cx.editor(), inv.view));
                }
                let before = cx.editor().views[inv.view].sels.clone();
                assert!(matches!(
                    block_to_cursors(cx, &inv, DelSel::Replace),
                    Err(CmdError::User(_))
                ));
                let ed = cx.editor();
                assert!(check_block_insert(ed, &inv, 1).is_err());
                assert_eq!(ed.views[inv.view].sels, before);
                assert_eq!(ed.buffers.get(inv.buffer).unwrap().text().len(), source.len());
            }
        });
    }

    #[test]
    fn killing_pads_the_lines_that_end_early_and_leaves_both_corners_at_the_left_edge() {
        let source = "abcdef\nab\nabcdef\n";
        let (edit, killed) = kill(&Text::from(source), 14, 1, 4, false);
        assert_eq!(after(source, &edit.change), "aef\na\naef\n");
        assert_eq!(killed, lines(&["bcd", "b  ", "bcd"]));
        assert_eq!((edit.head, edit.mark), (7, 1));
    }

    #[test]
    fn a_tab_across_the_left_edge_turns_into_spaces() {
        let source = "a\tbcdef\nabcdefgh\n";
        let (edit, killed) = kill(&Text::from(source), 4, 10, 4, false);
        assert_eq!(after(source, &edit.change), "a def\nabgh\n");
        assert_eq!(killed, lines(&["  bc", "cdef"]));
    }

    #[test]
    fn a_rectangle_paste_can_start_inside_a_tab() {
        let t = TestCore::new();
        t.update(|cx| {
            let source = "\t99\nabcD\na";
            let inv = select_block(cx, source, 1);
            let sels = &cx.editor().views[inv.view].sels;
            let (change, at) = clear_for_yank(&Text::from(source), sels, 4, &inv.cancel).unwrap();
            assert_eq!(after(source, &change), " 99\na\na");
            assert_eq!(at, 1, "paste after the retained first column");
        });
    }

    #[test]
    fn copying_only_expands_the_selected_columns_of_a_tab() {
        let text = Text::from("abcdef\n\tX\tZ\nabcdef");
        let bottom = text.line_range(2).start;
        for (left, right, middle) in [(1, 2, " "), (1, 1, ""), (0, 2, "  "), (1, 6, "   X ")] {
            let rows = extract(&text, left, bottom + right, 4);
            assert_eq!(&*rows[1], middle, "columns {left}..{right}");
        }
    }

    #[test]
    fn a_small_register_can_exceed_the_rectangle_budget_at_its_destination() {
        let text = Text::from("x".repeat(16_000).as_str());
        let rows = vec![Arc::from("y"); 32_768];
        let cancel = CancelToken::detached();
        assert!(yank_on_pool(&text, text.len(), rows.len(), 65_535, 4));
        assert!(matches!(
            yank(&text, text.len(), &rows, SPACES, "\n", &cancel),
            Err(CmdError::User(_))
        ));
        let permitted = &rows[..10];
        assert!(yank_on_pool(&text, text.len(), permitted.len(), 19, 4));
        let edit = yank(&text, text.len(), permitted, SPACES, "\n", &cancel).expect("fits");
        assert_eq!(edit.head, 160_019);
        cancel.cancel();
        assert!(matches!(
            yank(&text, text.len(), permitted, SPACES, "\n", &cancel),
            Err(CmdError::Cancelled)
        ));
    }

    #[test]
    fn yanking_keeps_empty_rows_past_the_last_line() {
        let rows = lines(&["X", "", "Y"]);
        let edit = yank(&Text::new(), 0, &rows, SPACES, "\n", &CancelToken::detached()).unwrap();
        assert_eq!(after("", &edit.change), "X\n\nY");
        assert_eq!((edit.head, edit.mark), (4, 0));
    }

    #[test]
    fn yanking_pads_short_lines_and_adds_missing_ones() {
        let source = "abc\nde";
        let edit = yank(
            &Text::from(source),
            1,
            &lines(&["1", "2", "3", "4"]),
            SPACES,
            "\n",
            &CancelToken::detached(),
        )
        .expect("small rectangle");
        assert_eq!(after(source, &edit.change), "a1bc\nd2e\n 3\n 4");
        assert_eq!((edit.head, edit.mark), (14, 1));
        let source = "abc\n";
        let edit = yank(
            &Text::from(source),
            2,
            &lines(&["1", "2", "3"]),
            SPACES,
            "\n",
            &CancelToken::detached(),
        )
        .expect("small rectangle");
        assert_eq!(
            after(source, &edit.change),
            "ab1c\n  2\n  3",
            "the empty last line is used"
        );
        let nothing = yank(
            &Text::from(source),
            2,
            &[],
            SPACES,
            "\n",
            &CancelToken::detached(),
        )
        .expect("small rectangle");
        assert!(nothing.change.is_empty());
        assert_eq!((nothing.head, nothing.mark), (2, 2));
    }

    fn edits(change: &ChangeSet) -> Vec<(Range<Pos>, &str)> {
        change.edits().iter().map(|e| (e.at.clone(), &*e.text)).collect()
    }

    #[test]
    fn an_insertion_beside_a_copy_of_itself_is_recorded_where_it_went_in() {
        let source = "    foo\n    bar\n";
        let edit = yank(
            &Text::from(source),
            2,
            &lines(&["  ", "  "]),
            SPACES,
            "\n",
            &CancelToken::detached(),
        )
        .expect("small rectangle");
        assert_eq!(after(source, &edit.change), "      foo\n      bar\n");
        assert_eq!(edits(&edit.change), [(2..2, "  "), (10..10, "  ")]);
        assert_eq!(
            edit.change.map(3, Assoc::After),
            5,
            "a cursor inside the rectangle moves with the text, as an Emacs marker"
        );
        let edit = yank(
            &Text::from("XYZ"),
            0,
            &lines(&["XY"]),
            SPACES,
            "\n",
            &CancelToken::detached(),
        )
        .expect("small rectangle");
        assert_eq!(edits(&edit.change), [(0..0, "XY")]);
        assert_eq!(edit.change.map(2, Assoc::After), 4);
    }

    #[test]
    fn yanking_with_point_between_a_cr_and_its_lf_inserts_before_the_line_break() {
        let source = "ab\r\ncd\r\n";
        let edit = yank(
            &Text::from(source),
            3,
            &lines(&["1", "2"]),
            SPACES,
            "\n",
            &CancelToken::detached(),
        )
        .expect("small rectangle");
        assert_eq!(after(source, &edit.change), "ab1\r\ncd2\r\n");
        assert_eq!((edit.head, edit.mark), (8, 2));
    }
}
