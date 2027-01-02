// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Region and cursor rules around commands. Edits deactivate the region unless the
//! command has `KEEP_SELECTION`. After commands and clicks, move heads out of hidden text.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, ColumnUnit, CommandId, InvocationId, Pos, Version, ViewId};
use ned_lang::syntax::CharCursor;
use ned_layout::{Doc, StoreDecor};
use ned_text::{ChangeSet, Gravity, RegionState, SelSnapshot, Selection, SelectionSet, SpanTree, Text};
use smallvec::SmallVec;

use super::each::SelCx;
use super::{SELECT_ON_MOVE, listed_motion, rect};
use crate::buffer::{BufferKind, lifecycle::DEFAULT_STATE};
use crate::command::def::{CmdError, CmdFlags, CmdResult, DelSel};
use crate::command::dispatch::{CommandEnd, PostInvocationHook};
use crate::command::invocation::Invocation;
use crate::cx::Cx;
use crate::decor::lines;
use crate::edit::EditError;
use crate::editor::Editor;
use crate::list::align::{self, Aligned};
use crate::list::{editable, look};
use crate::option::{TAB_WIDTH, opt};
use crate::registry::{RegisterError, Registrar};
use crate::view;
use crate::view::rows::Follow;

pub const NO_MARK: &str = "The mark is not set now, so there is no region";

pub const NO_MARK_SET: &str = "No mark set in this buffer";

/// Inclusive line numbers. Exclude a final line reached only at its start.
pub fn region_lines(text: &Text, region: &Range<Pos>) -> (u32, u32) {
    let first = text.line_of(region.start);
    let mut last = text.line_of(region.end);
    if last > first && text.line_range(last).start == region.end {
        last -= 1;
    }
    (first, last)
}

pub fn keep_primary(sels: &mut SelectionSet) {
    for i in (0..sels.len()).rev() {
        if i != sels.primary_index() {
            sels.remove(i);
        }
    }
}

pub fn active_region(sels: &SelectionSet, s: &Selection) -> Option<Range<Pos>> {
    if !sels.region.is_active() {
        return None;
    }
    s.range().filter(|r| !r.is_empty())
}

/// A command that reads the prefix at point must see the same position
/// where typing would insert. Keep coincident marks and heads together.
pub fn align_insertion_heads(text: &Text, sels: &mut SelectionSet) {
    let chars = CharCursor::new(text);
    if sels.as_slice().iter().any(|s| chars.snap(s.head) != s.head) {
        sels.update(|_, s| {
            let at = chars.snap(s.head);
            if s.mark == Some(s.head) {
                s.mark = Some(at);
            }
            s.head = at;
        });
    }
}

/// A point between CR and LF belongs before the whole break.
/// Resolve insertions before deleting any regions. A deletion can itself bring a CR and LF together.
pub fn insertion_ranges<'a>(
    text: &'a Text,
    sels: &'a SelectionSet,
    replaces: bool,
) -> impl Iterator<Item = Range<Pos>> + 'a {
    let chars = CharCursor::new(text);
    let mut region_end = 0;
    sels.as_slice().iter().map(move |s| {
        if replaces && let Some(range) = active_region(sels, s) {
            region_end = range.end;
            return range;
        }
        // A preceding region may already include the CR.
        let at = chars.snap(s.head).max(region_end);
        at..at
    })
}

/// Commands taking one region prefer the primary cursor, then the first with text.
/// Callers that require an active mark must also check the region state.
pub fn nonempty_region(sels: &SelectionSet) -> Option<(usize, Range<Pos>)> {
    std::iter::once(sels.primary_index())
        .chain(0..sels.len())
        .find_map(|i| Some((i, sels.region(i).filter(|r| !r.is_empty())?)))
}

/// The range between mark and head, even when inactive (`edit.copy_region`, `edit.indent_region`).
pub fn region_or_mark(s: &Selection) -> Result<Range<Pos>, CmdError> {
    s.range().ok_or_else(|| CmdError::user(NO_MARK))
}

/// Repeating toggles the region. A primary mark already at point leaves both rings alone.
pub fn set_mark(cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
    let repeated = inv.last == Some(inv.command);
    let ed = cx.editor();
    let b = view::buffer_of(ed, inv.view)?;
    ed.flush(b);
    let sels = &mut ed.views[inv.view].sels;
    if sels.region == RegionState::Temporary {
        sels.set_region(RegionState::Inactive);
    }
    if repeated {
        let active = sels.region.is_active();
        sels.set_region(if active {
            RegionState::Inactive
        } else {
            RegionState::Active
        });
        ed.message(if active {
            "Mark deactivated"
        } else {
            "Mark activated"
        });
        return Ok(());
    }
    let primary = *sels.primary();
    if primary.mark == Some(primary.head) {
        anchor_heads(ed, inv.view, RegionState::Active);
        ed.message("Mark activated");
        return Ok(());
    }
    mark_heads(ed, inv.view, b, RegionState::Active);
    ed.message("Mark set");
    Ok(())
}

fn mark_heads(ed: &mut Editor, view: ViewId, b: BufferId, state: RegionState) {
    let primary = *ed.views[view].sels.primary();
    push_mark(ed, b, primary.mark, primary.head);
    anchor_heads(ed, view, state);
}

/// Anchors a region at the heads without adding a jump to either mark ring.
fn anchor_heads(ed: &mut Editor, view: ViewId, state: RegionState) {
    crate::view::rows::follow(ed, view, Follow::MarkAtHead, |sels| {
        sels.update(|_, s| s.mark = Some(s.head));
        sels.set_region(state);
    });
}

/// A prefix deactivates the region. Otherwise repeated exchanges on a block alternate
/// between swapping ends and changing diagonals to visit all four corners.
pub fn exchange(cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
    let ed = cx.editor();
    let b = view::buffer_of(ed, inv.view)?;
    ed.flush(b);
    let sels = &ed.views[inv.view].sels;
    let (primary, block) = (*sels.primary(), sels.rect && sels.region.is_active());
    if primary.mark.is_none() && (block || sels.as_slice().iter().all(|s| s.mark.is_none())) {
        return Err(CmdError::user(NO_MARK_SET));
    }
    if block
        && let Some(mark) = primary.mark
        && !inv.prefix.is_given()
        && diagonal_press(ed, inv)
    {
        let tab = opt(ed, TAB_WIDTH, b, inv.view);
        let head = primary.head;
        let text = ed.buffers.get(b).map(|buffer| buffer.text().clone());
        if let Some(text) = text {
            let (head, mark) = rect::corners(&text, head, mark, tab, true);
            let sels = &mut ed.views[inv.view].sels;
            let primary = sels.primary_index();
            sels.set(
                primary,
                Selection {
                    head,
                    mark: Some(mark),
                    goal: None,
                },
            );
            let version = sels.version();
            ed.ext.insert(Diagonal(Some((inv.view, version))));
            return Ok(());
        }
    }
    crate::view::rows::follow(ed, inv.view, Follow::Exchange, |sels| {
        sels.update(|_, s| {
            if let Some(mark) = s.mark {
                s.mark = Some(s.head);
                s.head = mark;
            }
        });
    });
    let sels = &mut ed.views[inv.view].sels;
    sels.set_region(if inv.prefix.is_given() {
        RegionState::Inactive
    } else {
        RegionState::Active
    });
    Ok(())
}

pub fn deactivate(ed: &mut Editor, view: ViewId) {
    if let Some(v) = ed.views.get_mut(view) {
        v.sels.set_region(RegionState::Inactive);
        v.sels.set_rect(false);
    }
}

/// A point-based edit can cross another cursor's mark, but not its head or edit.
pub struct SuspendedRegion {
    state: RegionState,
    rect: bool,
}

impl SuspendedRegion {
    /// Save the active selections for undo before hiding marks from the
    /// overlap check. Restore the region if the command does nothing.
    pub fn for_heads(cx: &mut Cx<'_>, inv: &Invocation) -> Result<Option<Self>, CmdError> {
        let ed = cx.editor();
        if view::flushed_buffer_of(ed, inv.view)? != inv.buffer {
            return Err(crate::edit::prepared::changed());
        }
        let sels = &ed.views[inv.view].sels;
        if sels.len() == 1 || !sels.region.is_active() {
            return Ok(None);
        }
        let saved = Self {
            state: sels.region,
            rect: sels.rect,
        };
        cx.edit(inv.buffer)
            .map_err(|err| CmdError::user(err.to_string()))?;
        deactivate(cx.editor(), inv.view);
        Ok(Some(saved))
    }

    pub fn restore(self, ed: &mut Editor, view: ViewId) {
        let sels = &mut ed.views[view].sels;
        sels.set_region(self.state);
        sels.set_rect(self.rect);
    }
}

/// Save the old mark locally and the new one globally unless the newest jump is already in this buffer.
pub fn push_mark(ed: &mut Editor, b: BufferId, old: Option<Pos>, at: Pos) {
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    if let Some(old) = old {
        let anchor = buffer.derived().anchors.create(old, Gravity::Left);
        if let Some(gone) = buffer.marks.push(anchor) {
            buffer.derived().anchors.release(gone);
        }
    }
    if ed.jumps.iter().next().is_some_and(|(newest, _)| newest == b) {
        return;
    }
    let anchor = buffer.derived().anchors.create(at, Gravity::Left);
    if let Some((gone_buffer, gone)) = ed.jumps.push(b, anchor)
        && let Some(owner) = ed.buffers.get_mut(gone_buffer)
    {
        owner.derived().anchors.release(gone);
    }
}

pub fn pop_to_mark(cx: &mut Cx<'_>, view: ViewId) -> CmdResult {
    let ed = cx.editor();
    let b = view::buffer_of(ed, view)?;
    ed.flush(b);
    let primary = *ed.views[view].sels.primary();
    let mark = primary.mark.ok_or_else(|| CmdError::user(NO_MARK_SET))?;
    if primary.head == mark {
        ed.message("Mark popped");
    }
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return Ok(());
    };
    let new_mark = if buffer.marks.is_empty() {
        mark
    } else {
        let current = buffer.derived().anchors.create(mark, Gravity::Left);
        let newest = buffer.marks.cycle(current);
        let anchors = buffer.derived().anchors;
        let at = anchors.pos(newest).unwrap_or(mark);
        anchors.release(newest);
        at
    };
    let sels = &mut ed.views[view].sels;
    let index = sels.primary_index();
    sels.set(
        index,
        Selection {
            head: mark,
            mark: Some(new_mark),
            goal: None,
        },
    );
    deactivate(ed, view);
    Ok(())
}

/// Repeats extend from the mark so each adds another object away from the head.
pub fn constructor_origin(inv: &Invocation, s: &Selection) -> Pos {
    match s.mark {
        Some(mark) if inv.last == Some(inv.command) => mark,
        _ => s.head,
    }
}

/// Remember the block after changing diagonals so the next exchange swaps ends again.
#[derive(Debug, Default)]
struct Diagonal(Option<(ViewId, u64)>);

fn diagonal_press(ed: &mut Editor, inv: &Invocation) -> bool {
    let last = ed.ext.get_mut::<Diagonal>().and_then(|d| d.0.take());
    let version = ed.views[inv.view].sels.version();
    inv.last == Some(inv.command) && last != Some((inv.view, version))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    None,
    Cursors,
    /// Spaces retained on either side of each row. A zero-width block has no deletion.
    Replace(Vec<Option<(usize, usize)>>),
    /// The block was deleted and the cursors wait at its left edge: the command is done.
    Deleted,
}

/// Delay padding short lines until insertion, and only while the cursors stay at the block edge.
#[derive(Clone, Debug)]
struct WaitingEdge {
    view: ViewId,
    cursors: crate::kill::Cursors,
    version: Version,
    short: Arc<[u32]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockEdit {
    pub(crate) block: rect::Rect,
    pub(crate) tab: u32,
    pub(crate) head_line: u32,
    pub(crate) head_right: bool,
}

impl BlockEdit {
    pub fn pieces(self, text: &Text) -> impl Iterator<Item = rect::Piece> + '_ {
        rect::pieces(text, self.block, self.tab)
    }

    pub fn primary_index(self) -> usize {
        (self.head_line - self.block.top) as usize
    }

    fn of(text: &Text, sel: &Selection, tab: u32) -> Self {
        let block = rect::Rect::of(text, sel.mark.unwrap_or(sel.head), sel.head, tab);
        let (head_line, head_col) = text.to_line_col(sel.head, ColumnUnit::Display { tab });
        Self {
            block,
            tab,
            head_line,
            head_right: head_col == block.right,
        }
    }
}

fn active_block(ed: &Editor, view: ViewId) -> Option<BlockEdit> {
    let v = ed.views.get(view)?;
    let sels = &v.sels;
    sels.primary()
        .mark
        .filter(|_| sels.rect && sels.region.is_active())?;
    Some(BlockEdit::of(
        ed.buffers.get(v.buffer)?.text(),
        sels.primary(),
        opt(ed, TAB_WIDTH, v.buffer, view),
    ))
}

/// A waiting cursor already sits at its insertion byte. Only the missing spaces are virtual.
pub(crate) fn waiting_edge(ed: &Editor, view: ViewId) -> Option<Arc<[u32]>> {
    let edge = ed.ext.get::<WaitingEdge>().filter(|edge| edge.view == view)?;
    let v = ed.views.get(view)?;
    let buffer = ed.buffers.get(v.buffer)?;
    if edge.cursors != crate::kill::Cursors::of(v) && !edge.cursors.at_destination(v, buffer, edge.version) {
        return None;
    }
    (edge.short.len() == v.sels.len()).then(|| Arc::clone(&edge.short))
}

#[derive(Default)]
pub(crate) struct BlockRows {
    pub pieces: Vec<rect::Piece>,
    pub primary: usize,
    edits: Vec<BlockEdit>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    All,
    Delete,
    Wrap,
}

impl BlockRows {
    fn active(text: &Text, sels: &SelectionSet, tab: u32, reach: Reach) -> Self {
        let mut rows = Self::default();
        for (i, s) in sels.as_slice().iter().enumerate() {
            let edit = BlockEdit::of(text, s, tab);
            let empty = edit.block.left == edit.block.right;
            let first = rows.pieces.len();
            let mut primary = None;
            for (row, piece) in edit.pieces(text).enumerate() {
                if (reach == Reach::Delete && empty && piece.short > 0)
                    || (reach == Reach::Wrap && !empty && piece.range.is_empty())
                {
                    continue;
                }
                if row >= edit.primary_index() && primary.is_none() {
                    primary = Some(rows.pieces.len());
                }
                rows.pieces.push(piece);
                rows.edits.push(edit);
            }
            // Snapping past a tab can leave even a nonzero-width block with no text.
            if reach == Reach::Wrap && rows.pieces.len() == first {
                rows.pieces.extend(edit.pieces(text));
                rows.edits.resize(rows.pieces.len(), edit);
                primary = Some(first + edit.primary_index());
            }
            if i == sels.primary_index() {
                // If the head's row was skipped, prefer the next eligible row in this block, then its last.
                rows.primary = primary.unwrap_or_else(|| rows.pieces.len().saturating_sub(1));
            }
        }
        // Adjacent pairs of corners can share a row. Order and merge the actual spans.
        if rows
            .pieces
            .windows(2)
            .any(|w| w[0].range.end > w[1].range.start || w[0].range.start == w[1].range.start)
        {
            let mut order: Vec<_> = rows.pieces.iter().enumerate().collect();
            order.sort_by_key(|(i, p)| (p.range.start, rows.edits[*i].block.left));
            let mut sorted = Self::default();
            for (i, piece) in order {
                if let (Some(last), Some(edit)) = (sorted.pieces.last_mut(), sorted.edits.last_mut())
                    && last.overlaps(text, edit.block, piece, rows.edits[i].block.left, edit.tab)
                {
                    edit.block.left = edit.block.left.min(rows.edits[i].block.left);
                    edit.block.right = edit.block.right.max(rows.edits[i].block.right);
                    if reach == Reach::Wrap && i == rows.primary {
                        edit.head_right = rows.edits[i].head_right;
                    }
                    last.short = last.short.min(piece.short);
                    last.range.end = last.range.end.max(piece.range.end);
                } else {
                    sorted.pieces.push(piece.clone());
                    sorted.edits.push(rows.edits[i]);
                }
                if i == rows.primary {
                    sorted.primary = sorted.pieces.len() - 1;
                }
            }
            return sorted;
        }
        rows
    }

    fn replacement(&self, text: &Text, i: usize) -> rect::Replacement {
        self.pieces[i].replacement(text, self.edits.get(i).map(|e| (e.block, e.tab)))
    }

    fn selection(&self, i: usize, range: Range<Pos>) -> Selection {
        let (head, mark) = if self.edits.get(i).is_some_and(|e| !e.head_right) {
            (range.start, range.end)
        } else {
            (range.end, range.start)
        };
        Selection {
            head,
            mark: Some(mark),
            goal: None,
        }
    }

    fn place_cursors(&self, sels: &mut SelectionSet) {
        let mut cursors: Vec<_> = self
            .pieces
            .iter()
            .enumerate()
            .map(|(i, piece)| self.selection(i, piece.range.clone()))
            .collect();
        separate_heads(&mut cursors);
        sels.assign(&cursors, self.primary, sels.region, false);
    }

    pub(crate) fn replacements(&self, text: &Text) -> Result<Vec<rect::Replacement>, CmdError> {
        let mut ranges: Vec<rect::Replacement> = Vec::with_capacity(self.pieces.len());
        for i in 0..self.pieces.len() {
            let mut row = self.replacement(text, i);
            if let Some(prev) = ranges.last_mut()
                && row.range.start < prev.range.end
            {
                // Two rectangles can split the same tab. Replace it once and keep only their gap.
                let gap = self.edits[i]
                    .block
                    .left
                    .checked_sub(self.edits[i - 1].block.right)
                    .ok_or_else(|| CmdError::user("Cannot edit overlapping rectangles"))?;
                prev.after = gap as usize;
                row.range.start = prev.range.end;
                row.before = 0;
            }
            ranges.push(row);
        }
        Ok(ranges)
    }

    fn check_insert(&self, text: &Text, bytes: usize, cancel: &CancelToken) -> CmdResult {
        let mut remaining = crate::edit::MAX_REPEATED;
        for i in 0..self.pieces.len() {
            cancel.check()?;
            let row = self.replacement(text, i);
            remaining = remaining
                .checked_sub(bytes)
                .and_then(|n| n.checked_sub(row.before + row.after))
                .ok_or_else(rect::too_large)?;
        }
        Ok(())
    }

    pub(super) fn place_edge(self, ed: &mut Editor, view: ViewId) -> CmdResult {
        view::flushed_buffer_of(ed, view)?;
        let sels = &mut ed.views[view].sels;
        let rows: Vec<_> = self
            .pieces
            .iter()
            .map(|piece| {
                let at = piece.range.start;
                Selection {
                    head: at,
                    mark: Some(at),
                    goal: None,
                }
            })
            .collect();
        let places = sels.assign(&rows, self.primary, RegionState::Inactive, false);
        let mut short = vec![0; sels.len()];
        for (i, piece) in places.into_iter().zip(self.pieces) {
            short[i] = piece.short;
        }
        if short.iter().any(|&s| s != 0) {
            wait_at_edge(ed, view, short.into());
        }
        Ok(())
    }
}

/// Resolve every destination on the flushed text before any insertion or padding.
pub(crate) fn block_rows(ed: &Editor, view: ViewId, delsel: DelSel) -> Option<BlockRows> {
    let v = ed.views.get(view)?;
    let sels = &v.sels;
    if sels.rect && sels.region.is_active() {
        let text = ed.buffers.get(v.buffer)?.text();
        let reach = if delsel == DelSel::Supersede {
            Reach::Delete
        } else {
            Reach::All
        };
        return Some(BlockRows::active(
            text,
            sels,
            opt(ed, TAB_WIDTH, v.buffer, view),
            reach,
        ));
    }
    if delsel == DelSel::Supersede {
        return None;
    }
    let short = waiting_edge(ed, view)?;
    let pieces = sels
        .as_slice()
        .iter()
        .zip(short.iter())
        .map(|(s, &short)| rect::Piece {
            range: s.head..s.head,
            short,
        })
        .collect();
    Some(BlockRows {
        pieces,
        primary: sels.primary_index(),
        edits: Vec::new(),
    })
}

/// Check the insertion including padding before consuming the block. Return the resulting cursor count.
pub fn check_block_insert(ed: &mut Editor, inv: &Invocation, row_bytes: usize) -> Result<usize, CmdError> {
    let b = view::flushed_buffer_of(ed, inv.view)?;
    let Some(rows) = block_rows(ed, inv.view, DelSel::Replace) else {
        return Ok(ed.views[inv.view].sels.len());
    };
    let text = ed
        .buffers
        .get(b)
        .ok_or_else(crate::edit::prepared::changed)?
        .text();
    rows.check_insert(text, row_bytes, &inv.cancel)?;
    Ok(rows.pieces.len())
}

/// Keep the primary cursor on the head's line and distinct heads on their original sides.
pub fn block_to_cursors(cx: &mut Cx<'_>, inv: &Invocation, delsel: DelSel) -> Result<Block, CmdError> {
    let ed = cx.editor();
    let Ok(b) = view::flushed_buffer_of(ed, inv.view) else {
        return Ok(Block::None);
    };
    let Some(rows) = block_rows(ed, inv.view, delsel) else {
        ed.ext.remove::<WaitingEdge>();
        return Ok(Block::None);
    };
    let text = block_text(ed, b)?;
    if delsel == DelSel::Supersede {
        if rows.pieces.is_empty() {
            return Ok(Block::Deleted);
        }
        if rows.edits.iter().all(|e| e.block.left < e.block.right) {
            let mut sels = ed.views[inv.view].sels.snapshot();
            let indent = rect::Indent {
                tab_width: rows.edits[0].tab,
                tabs: false,
            };
            let deleted = rect::edit(&text, &mut sels, indent, &rect::RectangleOp::Delete, &inv.cancel)?;
            crate::kill::apply_rect(cx, b, &deleted.change)?;
            deleted.edges.place_edge(cx.editor(), inv.view)?;
            return Ok(Block::Deleted);
        }
    } else {
        rows.check_insert(&text, 0, &inv.cancel)?;
    }
    let ranges = rows.replacements(&text)?;
    ed.ext.remove::<WaitingEdge>();
    let mut pad = ChangeSet::builder(text.len());
    let mut shift = 0;
    let mut cursors = Vec::with_capacity(rows.pieces.len());
    for (i, (piece, row)) in rows.pieces.iter().zip(&ranges).enumerate() {
        if piece.short > 0 && delsel != DelSel::Supersede {
            pad.insert(piece.range.start, &" ".repeat(piece.short as usize));
            shift += piece.short as usize;
        }
        cursors.push(rows.selection(i, row.range.start + shift..row.range.end + shift));
    }
    separate_heads(&mut cursors);
    crate::kill::apply_rect(cx, b, &pad.build())?;
    let ed = cx.editor();
    ed.flush(b);
    let sels = &mut ed.views[inv.view].sels;
    let places = sels.assign(&cursors, rows.primary, sels.region, false);
    if delsel != DelSel::Yank && rows.edits.iter().any(|e| e.block.left < e.block.right) {
        let mut edits = vec![None; sels.len()];
        for (i, at) in places.into_iter().enumerate() {
            let block = rows.edits[i].block;
            if block.left < block.right {
                let row = &ranges[i];
                edits[at] = Some((row.before - rows.pieces[i].short as usize, row.after));
            }
        }
        return Ok(Block::Replace(edits));
    }
    Ok(Block::Cursors)
}

/// Equal heads would coalesce even though the ranges only touch.
fn separate_heads(cursors: &mut [Selection]) {
    for i in (1..cursors.len()).rev() {
        let right = cursors[i].head;
        let left = &mut cursors[i - 1];
        if left.head == right
            && let Some(mark) = &mut left.mark
        {
            std::mem::swap(&mut left.head, mark);
        }
    }
}

/// Validate selections for a command that can handle several active rectangles.
pub fn checked_rectangles<'a>(ed: &'a mut Editor, inv: &Invocation) -> Result<&'a SelectionSet, CmdError> {
    if view::flushed_buffer_of(ed, inv.view)? != inv.buffer {
        return Err(crate::edit::prepared::changed());
    }
    let sels = &ed.views[inv.view].sels;
    if sels.rect && sels.region.is_active() {
        if let Some(refusal) = view::rows::rectangle_refusal(ed, inv.view) {
            return Err(CmdError::user(refusal));
        }
        let sels = &ed.views[inv.view].sels;
        if sels.len() == 1 && sels.primary().mark.is_none() {
            return Err(CmdError::user(NO_MARK));
        }
    }
    Ok(&ed.views[inv.view].sels)
}

/// Check the selection before a worker computes display columns and walks rectangle rows.
pub fn checked_selections<'a>(ed: &'a mut Editor, inv: &Invocation) -> Result<&'a SelectionSet, CmdError> {
    let sels = checked_rectangles(ed, inv)?;
    if sels.rect && sels.region.is_active() && sels.len() != 1 {
        return Err(CmdError::user("This command requires a single cursor"));
    }
    Ok(sels)
}

/// Inspect the active rectangle without consuming it or a pending insertion edge.
pub fn selected_block(ed: &mut Editor, inv: &Invocation) -> Result<Option<BlockEdit>, CmdError> {
    checked_selections(ed, inv)?;
    Ok(active_block(ed, inv.view))
}

fn selected_rows(ed: &mut Editor, inv: &Invocation, reach: Reach) -> Result<Option<BlockRows>, CmdError> {
    let sels = if reach == Reach::Wrap {
        checked_rectangles(ed, inv)?
    } else {
        checked_selections(ed, inv)?
    };
    if !sels.rect || !sels.region.is_active() {
        return Ok(None);
    }
    let buffer = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(crate::edit::prepared::changed)?;
    let tab = opt(ed, TAB_WIDTH, inv.buffer, inv.view);
    Ok(Some(BlockRows::active(
        buffer.text(),
        &ed.views[inv.view].sels,
        tab,
        reach,
    )))
}

/// Row selections for transformations that never pad short lines.
pub fn block_selections(ed: &mut Editor, inv: &Invocation) -> Result<Option<SelectionSet>, CmdError> {
    let Some(block) = selected_rows(ed, inv, Reach::All)? else {
        return Ok(None);
    };
    let mut rows = ed.views[inv.view].sels.clone();
    block.place_cursors(&mut rows);
    Ok(Some(rows))
}

/// A skipped row must not leave a cursor that the next command would edit.
/// At zero width every row takes an empty pair.
pub fn select_wrap_rows(cx: &mut Cx<'_>, inv: &Invocation) -> Result<bool, CmdError> {
    let Some(block) = selected_rows(cx.editor(), inv, Reach::Wrap)? else {
        return Ok(false);
    };
    // Undo and rollback need the original corners, including skipped rows.
    cx.edit(inv.buffer)
        .map_err(|err| CmdError::user(err.to_string()))?;
    block.place_cursors(&mut cx.editor().views[inv.view].sels);
    Ok(true)
}

fn wait_at_edge(ed: &mut Editor, view: ViewId, short: Arc<[u32]>) {
    let v = &ed.views[view];
    let Some(buffer) = ed.buffers.get(v.buffer) else {
        return;
    };
    let mut version = buffer.version();
    if buffer.open_tx().is_some_and(|tx| !tx.is_empty()) {
        version = version.next();
    }
    ed.ext.insert(WaitingEdge {
        view,
        cursors: crate::kill::Cursors::of(v),
        version,
        short,
    });
}

/// Leave a cursor per line at the left edge. Short lines get padding on the first insertion.
pub fn block_edge(ed: &mut Editor, view: ViewId) -> bool {
    if view::flushed_buffer_of(ed, view).is_err() || !ed.views[view].sels.rect {
        return false;
    }
    block_rows(ed, view, DelSel::Replace).is_some_and(|rows| rows.place_edge(ed, view).is_ok())
}

fn block_text(ed: &mut Editor, b: BufferId) -> Result<ned_text::Text, CmdError> {
    ed.flush(b);
    ed.buffers
        .get(b)
        .map(|buffer| buffer.text().clone())
        .ok_or_else(|| CmdError::user(view::WINDOW_CLOSED))
}

/// Return whether the body should run. Only `Supersede` skips it after a deletion.
pub fn delete_selection(scx: &mut SelCx<'_, '_>, delsel: DelSel, shown: bool) -> Result<bool, EditError> {
    let s = scx.selection();
    let Some(region) = s.range().filter(|r| shown && !r.is_empty()) else {
        return Ok(true);
    };
    scx.delete(region)?;
    Ok(delsel != DelSel::Supersede)
}

/// Applies a command's selection flags once, after its arguments are ready. Returns the
/// buffer of a fresh automatic region, so a fully clamped step can end it after the motion.
pub(crate) fn before_command(ed: &mut Editor, inv: &Invocation, flags: CmdFlags) -> Option<BufferId> {
    let b = view::flushed_buffer_of(ed, inv.view).ok()?;
    let automatic = flags.contains(CmdFlags::SHIFT_SELECT) && shift_select(ed, inv, b, flags);
    if flags.contains(CmdFlags::PUSH_MARK) && !ed.views[inv.view].sels.region.is_active() {
        mark_heads(ed, inv.view, b, RegionState::Inactive);
        ed.message("Mark set");
    }
    automatic.then_some(b)
}

fn select_in_text(ed: &Editor, b: BufferId, view: ViewId) -> bool {
    opt(ed, SELECT_ON_MOVE, b, view)
        && ed.buffers.get(b).is_some_and(|buf| {
            let normal = Some(buf.modal.state) == ed.reg.states.id(crate::modal::state::NORMAL);
            match buf.kind {
                BufferKind::File | BufferKind::Scratch => normal || buf.modal.state == DEFAULT_STATE,
                BufferKind::Special => normal && Some(buf.major) == ed.reg.modes.id(crate::mode::HELP_PAGE),
                _ => false,
            }
        })
        && crate::list::behavior_of(ed, b).is_none()
}

fn shift_select(ed: &mut Editor, inv: &Invocation, b: BufferId, flags: CmdFlags) -> bool {
    let region = ed.views[inv.view].sels.region;
    let enabled = select_in_text(ed, b, inv.view);
    if enabled && ed.views[inv.view].sels.rect {
        return false;
    }
    if inv.shift_translated {
        if region == RegionState::Inactive || (region == RegionState::Active && !enabled) {
            mark_heads(ed, inv.view, b, RegionState::Temporary);
        }
    } else if region != RegionState::Active {
        if enabled && listed_motion(ed, b, inv.view, inv.command) {
            if flags.contains(CmdFlags::PUSH_MARK) {
                mark_heads(ed, inv.view, b, RegionState::Temporary);
                ed.message("Mark set");
            } else {
                anchor_heads(ed, inv.view, RegionState::Temporary);
            }
            return true;
        }
        if region == RegionState::Temporary
            && !(flags.contains(CmdFlags::HORIZONTAL) && opt(ed, super::COLLAPSE_SELECTION, b, inv.view))
        {
            deactivate(ed, inv.view);
        }
    }
    false
}

/// A motion that stopped at every cursor leaves no automatic region.
pub(crate) fn finish_motion(ed: &mut Editor, view: ViewId, buffer: BufferId) {
    if view::flushed_buffer_of(ed, view).ok() != Some(buffer) {
        return;
    }
    let sels = &mut ed.views[view].sels;
    if sels.region == RegionState::Temporary && sels.as_slice().iter().all(|s| s.mark == Some(s.head)) {
        sels.set_region(RegionState::Inactive);
    }
}

/// Capture the selection when input resumes, even if the first edit is still pending.
/// Mapping edits and clearing goals change the version but leave the write count alone.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RegionAtResume {
    input: u64,
    selection: (u64, u64, RegionState, bool),
}

impl RegionAtResume {
    pub(crate) fn of(ed: &Editor, view: ViewId) -> Option<Self> {
        let sels = &ed.views.get(view)?.sels;
        Some(Self {
            input: ed.input_generation(),
            selection: (sels.generation(), sels.writes(), sels.region, sels.rect),
        })
    }

    fn changed_by_input(self, ed: &Editor, view: ViewId) -> bool {
        self.input != ed.input_generation()
            && Self::of(ed, view).is_some_and(|now| now.selection != self.selection)
    }
}

/// An invocation can commit several times before its region rules run.
#[derive(Debug, Default)]
struct Modified(SmallVec<[(InvocationId, BufferId); 2]>);

pub(crate) fn note_modified(ed: &mut Editor, inv: InvocationId, b: BufferId) {
    let modified = &mut ed.ext.get_or_default::<Modified>().0;
    if !modified.contains(&(inv, b)) {
        modified.push((inv, b));
    }
}

/// Also clear entries for invocations dropped before their end hook.
fn take_modified(cx: &mut Cx<'_>, inv: InvocationId, b: BufferId) -> bool {
    let entries = match cx.editor().ext.get_mut::<Modified>() {
        Some(Modified(entries)) if !entries.is_empty() => std::mem::take(entries),
        _ => return false,
    };
    let hit = entries.contains(&(inv, b));
    let running = cx.runtime().running.borrow();
    let kept: SmallVec<[(InvocationId, BufferId); 2]> = entries
        .into_iter()
        .filter(|(i, _)| *i != inv && running.get(*i).is_some())
        .collect();
    drop(running);
    if let Some(Modified(entries)) = cx.editor().ext.get_mut::<Modified>() {
        *entries = kept;
    }
    hit
}

/// The selections each view ended its last command or click with, used by [`settle_heads`] to tell
/// which side each head came from.
#[derive(Debug, Default)]
struct LastHeads(SmallVec<[(ViewId, SelSnapshot); 2]>);

pub(crate) fn keeps_selection(ed: &Editor, command: CommandId) -> bool {
    ed.reg
        .commands
        .get(command)
        .is_some_and(|def| def.flags.contains(CmdFlags::KEEP_SELECTION))
}

struct RegionRules;

impl PostInvocationHook for RegionRules {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        let Some(b) = cx.editor().views.get(inv.view).map(|v| v.buffer) else {
            return;
        };
        let mut keep = false;
        if take_modified(cx, inv.id, b) {
            let before = cx.runtime().running.borrow().get(inv.id).and_then(|r| r.region);
            let ed = cx.editor();
            ed.flush(b);
            // A kill consumes the region when its deletion lands, even after movement.
            let flags = ed
                .reg
                .commands
                .get(ended.command)
                .map_or(CmdFlags::empty(), |d| d.flags);
            let changed = before.is_some_and(|at| at.changed_by_input(ed, inv.view));
            keep = flags.contains(CmdFlags::KEEP_SELECTION) && !changed;
            if !flags.contains(CmdFlags::KEEP_SELECTION) && (flags.contains(CmdFlags::KILL) || !changed) {
                deactivate(ed, inv.view);
            }
        }
        let ed = cx.editor();
        settle_view(ed, inv.view);
        if keep
            && let Some(v) = ed.views.get_mut(inv.view)
            && v.sels.region.is_active()
        {
            v.keep_selection();
        }
    }
}

pub(crate) fn settle_view(ed: &mut Editor, view: ViewId) {
    let Some(b) = ed.views.get(view).map(|v| v.buffer) else {
        return;
    };
    let before = ed.ext.get_mut::<LastHeads>().and_then(|last| {
        let at = last.0.iter().position(|(v, _)| *v == view)?;
        Some(last.0.swap_remove(at).1)
    });
    if !hides_text(ed, b) {
        return;
    }
    settle_heads(ed, view, before.as_ref());
    let now = ed.views[view].sels.snapshot();
    let views = &ed.views;
    let last = &mut ed.ext.get_or_default::<LastHeads>().0;
    last.retain(|(v, _)| views.get(*v).is_some());
    last.push((view, now));
}

/// Highlights alone cannot hide text, so they need no per-head checks.
fn hides_text(ed: &Editor, b: BufferId) -> bool {
    ed.buffers.get(b).is_some_and(|buffer| {
        buffer.has_span_guards()
            || buffer.decor().doc_epoch() > 0
            || align::draws(buffer)
            || lines::has_look(buffer)
    })
}

/// A jump into hidden text usually returns to the side it came from. A step off a boundary
/// can cross to the other side. Edited result rows handle concealed prefixes first.
pub(crate) fn settle_heads(ed: &mut Editor, view: ViewId, before: Option<&SelSnapshot>) {
    let Some(b) = ed.views.get(view).map(|v| v.buffer) else {
        return;
    };
    if !hides_text(ed, b) {
        return;
    }
    ed.flush(b);
    let rows = align::view_look(ed, b, view);
    let edited = rows.is_some() && editable::is_editing(ed, b);
    let Editor { views, buffers, .. } = ed;
    let (Some(v), Some(buffer)) = (views.get_mut(view), buffers.get(b)) else {
        return;
    };
    let count = v.sels.len();
    let came_from = |i: usize| {
        let before = before?;
        let s = if before.sels.len() == count {
            before.sels.get(i)
        } else {
            before.sels.get(before.primary)
        };
        s.map(|s| s.head)
    };
    let decor = Aligned::new(StoreDecor::doc(buffer.decor(), Some(view)), buffer, rows.as_ref());
    let doc = Doc::new(b, buffer.text(), buffer.version()).decorations(&decor);
    let spans = buffer.has_span_guards().then(|| buffer.spans());
    let len = buffer.text().len();
    let mut moves: SmallVec<[(usize, Pos); 2]> = SmallVec::new();
    let mut last: Option<Range<Pos>> = None;
    for i in 0..count {
        let head = v.sels.as_slice()[i].head;
        let from = came_from(i);
        let edited_run = edited.then(|| look::settle_edited(buffer, from, head)).flatten();
        let mut to = edited_run.unwrap_or_else(|| v.layout.adjust_head(&doc, from.unwrap_or(0), head));
        if let Some(spans) = spans {
            let intangible = match &last {
                Some(r) if r.start < to && to < r.end => Some(r.clone()),
                _ => intangible_around(spans, len, to),
            };
            if let Some(range) = intangible {
                to = if from.is_none_or(|c| c <= range.start) {
                    range.start
                } else {
                    range.end
                };
                last = Some(range);
            }
        }
        if to != head {
            moves.push((i, to));
        }
    }
    if moves.is_empty() {
        return;
    }
    let mut moves = moves.into_iter().peekable();
    v.sels.update(|i, s| {
        if let Some((_, to)) = moves.next_if(|(at, _)| *at == i) {
            s.head = to;
        }
    });
}

fn grow(into: &mut Option<Range<Pos>>, range: Range<Pos>) -> bool {
    let merged = match into.as_ref() {
        Some(r) => r.start.min(range.start)..r.end.max(range.end),
        None => range,
    };
    let grew = into.as_ref() != Some(&merged);
    *into = Some(merged);
    grew
}

/// Touching intangible runs form one span. Only its outer boundaries can hold a head.
fn intangible_around(spans: &SpanTree, len: Pos, p: Pos) -> Option<Range<Pos>> {
    let merge = |at: Pos, into: &mut Option<Range<Pos>>| {
        if at >= len {
            return false;
        }
        let mut grew = false;
        for (range, _) in spans
            .runs(at..at + 1)
            .filter(|(_, props)| props.intangible == Some(true))
        {
            grew |= grow(into, range);
        }
        grew
    };
    let mut hidden = None;
    merge(p, &mut hidden);
    loop {
        let r = hidden.clone()?;
        let below = r.start.checked_sub(1).is_some_and(|at| merge(at, &mut hidden));
        let above = merge(r.end, &mut hidden);
        if !below && !above {
            break;
        }
    }
    hidden.filter(|r| r.start < p && p < r.end)
}

/// Use the character after `p`, or the preceding one at the end of the buffer.
pub fn field_bounds(ed: &mut Editor, b: BufferId, p: Pos) -> Range<Pos> {
    ed.flush(b);
    let Some(buffer) = ed.buffers.get(b) else {
        return p..p;
    };
    let len = buffer.text().len();
    if !buffer.has_span_guards() || len == 0 {
        return 0..len;
    }
    let spans = buffer.spans();
    let probe = if p >= len { p.saturating_sub(1) } else { p };
    let field = spans.at(probe).and_then(|props| props.field.clone());
    field_start(spans, probe, &field)..field_end(spans, probe, len, &field)
}

fn field_end(spans: &SpanTree, from: Pos, len: Pos, field: &Option<Arc<str>>) -> Pos {
    let mut end = from;
    for (range, props) in spans.runs(from..len) {
        if range.start > end {
            if field.is_some() {
                return end;
            }
            end = range.start;
        }
        if props.field != *field {
            return end;
        }
        end = range.end;
    }
    if field.is_some() { end } else { len }
}

/// Double the search window backwards to avoid scanning from the buffer start.
fn field_start(spans: &SpanTree, probe: Pos, field: &Option<Arc<str>>) -> Pos {
    let mut start = probe;
    let mut window: Pos = 64;
    while start > 0 {
        let from = start.saturating_sub(window);
        let runs: SmallVec<[(Range<Pos>, bool); 8]> = spans
            .runs(from..start)
            .map(|(range, props)| (range, props.field == *field))
            .collect();
        for (range, same) in runs.into_iter().rev() {
            if range.end < start {
                if field.is_some() {
                    return start;
                }
                start = range.end;
            }
            if !same {
                return start;
            }
            start = start.min(range.start);
        }
        if start > from {
            // No run between `from` and `start`: a gap, which has no field.
            if field.is_some() {
                return start;
            }
            start = from;
        }
        window = window.saturating_mul(2);
    }
    0
}

/// This keeps a move to line start in a prompt from crossing into the prompt text.
pub fn constrain_to_field(ed: &mut Editor, b: BufferId, new: Pos, old: Pos) -> Pos {
    let field = field_bounds(ed, b, old);
    new.clamp(field.start, field.end)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.post_invocation(Rc::new(RegionRules));
    Ok(())
}
