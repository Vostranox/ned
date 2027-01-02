// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Line edits and paragraph filling. Drop cloned text before editing to avoid copying rope nodes.

use std::ops::Range;

use futures_util::future::LocalBoxFuture;
use ned_base::{ColumnUnit, Pos, Prio, Version};
use ned_core::command::{Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::edit::{PASTE_ON_POOL, prepare_on_pool, prepared};
use ned_core::editor::Editor;
use ned_core::option::{OptType, OrFalse, opt};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::ops::region_lines;
use ned_core::select::{SelCx, run_each};
use ned_lang::syntax::Syntax;
use ned_text::{ChangeSet, PreparedChange, SelSnapshot, Selection, SelectionSet, Text};

use crate::help::reflow::{fenced, item_marker};
use crate::insert::{cursors, edit_error, fits, line_break};
use crate::motion::{TextSyntax, per_selection, start_of_line, text_of, text_syntax};
use crate::whitespace::derives;

ned_core::declare_options! {
    /// The column filling wraps text at; false leaves lines unbroken.
    pub FILL_COLUMN: OrFalse<u32> = "ui.fill_column", default OrFalse::Value(70), scopes GLOBAL | MODE | BUFFER,
        flags SAFE, type OptType::OrFalse(Box::new(OptType::Int { min: 1, max: 100_000 }));
}

pub(crate) fn block(text: &Text, s: &Selection, shown: bool) -> Range<u32> {
    let range = s.range().filter(|_| shown).unwrap_or(s.head..s.head);
    let (first, last) = region_lines(text, &range);
    first..last + 1
}

/// The text of lines `lines`, without the last line's break.
pub(crate) fn span(text: &Text, lines: &Range<u32>) -> Range<Pos> {
    text.line_range(lines.start).start..text.line_range(lines.end - 1).end
}

fn shown(cx: &mut Cx<'_>, inv: &Invocation) -> bool {
    cx.editor()
        .views
        .get(inv.view)
        .is_some_and(|v| v.sels.region.is_active())
}

/// Returns the start, the next line's start, and the break to add if the last line lacks one.
fn whole_lines(text: &Text, lines: &Range<u32>, eol: &'static str) -> (Pos, Pos, &'static str) {
    let start = text.line_range(lines.start).start;
    let next = start_of_line(text, i64::from(lines.end));
    let ends_with_break = next > start && next > text.line_range(lines.end - 1).end;
    (start, next, if ends_with_break { "" } else { eol })
}

/// An unterminated last line needs a break before the first copy as well as after each copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Duplication {
    lines: Range<Pos>,
    missing: &'static str,
    n: usize,
}

impl Duplication {
    fn at(&self) -> Pos {
        self.lines.end
    }

    fn copy_len(&self) -> usize {
        self.lines.len() + self.missing.len()
    }

    fn inserted_len(&self) -> usize {
        self.missing.len() + self.copy_len() * self.n
    }

    fn last(&self) -> Pos {
        self.at() + self.missing.len() + self.copy_len() * self.n.saturating_sub(1)
    }

    fn text(&self, text: &Text) -> String {
        let mut out = String::with_capacity(self.inserted_len());
        out.push_str(self.missing);
        for chunk in text.chunks(self.lines.clone()) {
            out.push_str(chunk);
        }
        out.push_str(self.missing);
        let first = self.missing.len()..out.len();
        for _ in 1..self.n {
            out.extend_from_within(first.clone());
        }
        out
    }

    fn selection(&self, sel: &Selection, shown: bool) -> Selection {
        let last = self.last();
        if shown && sel.mark.is_some_and(|mark| mark != sel.head) {
            Selection {
                head: last + self.copy_len(),
                mark: Some(last),
                goal: None,
            }
        } else {
            let mut after = Selection::at(last + (sel.head - self.lines.start));
            // An empty active region must not grow to include the original line.
            if shown && sel.mark.is_some() {
                after.mark = Some(after.head);
            }
            after
        }
    }
}

pub(crate) fn duplicate_plan(
    text: &Text,
    lines: &Range<u32>,
    n: usize,
    eol: &'static str,
) -> Result<Duplication, CmdError> {
    let (start, next, missing) = whole_lines(text, lines, eol);
    let copy_len = (next - start).saturating_add(missing.len());
    if n > 1 {
        fits(copy_len, n, 1)?;
    }
    let after = text
        .len()
        .checked_add(missing.len())
        .and_then(|len| len.checked_add(copy_len * n))
        .ok_or_else(|| edit_error(ned_core::edit::EditError::TooLarge))?;
    ned_core::edit::open_tx::check_size(after).map_err(edit_error)?;
    Ok(Duplication {
        lines: start..next,
        missing,
        n,
    })
}

struct Bulk {
    stamp: (u64, u64),
    base: Version,
    replaced: Range<Pos>,
    build: Box<dyn FnOnce(&Text) -> String + Send>,
    after: Selection,
}

async fn apply_bulk(core: &AsyncCx, inv: &Invocation, bulk: Bulk) -> CmdResult {
    let Bulk {
        stamp,
        base,
        replaced,
        build,
        after,
    } = bulk;
    let replaced_empty = replaced.is_empty();
    let change = move |text: &Text| {
        let new = build(text);
        let mut change = ChangeSet::builder(text.len());
        change.replace(replaced, &new);
        change.build()
    };
    let activity = ned_core::redisplay::modeline::RunningActivity::begin(
        core,
        "line edit",
        if replaced_empty {
            "Copying lines"
        } else {
            "Moving lines"
        }
        .into(),
    )?;
    let work = prepare_on_pool(core, inv.buffer, base, change, &inv.cancel);
    let prepared = activity.wait(inv, work).await??;
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        if !ed
            .views
            .get(inv.view)
            .is_some_and(|v| v.buffer == inv.buffer && (v.sels.generation(), v.sels.version()) == stamp)
        {
            return Err(prepared::changed());
        }
        crate::stale::apply_user_change(cx, inv.buffer, prepared, prepared::changed)?;
        let ed = cx.editor();
        ed.flush(inv.buffer);
        if let Some(v) = ed.views.get_mut(inv.view) {
            let i = v.sels.primary_index();
            v.sels.set(i, after);
        }
        Ok(())
    })?
}

fn single(ed: &mut Editor, inv: &Invocation) -> Option<(Selection, Text, Version, (u64, u64))> {
    ed.flush(inv.buffer);
    let v = ed
        .views
        .get(inv.view)
        .filter(|v| v.buffer == inv.buffer && v.sels.len() == 1)?;
    let sel = *v.sels.primary();
    let b = ed.buffers.get(inv.buffer)?;
    Some((
        sel,
        b.text().clone(),
        b.version(),
        (v.sels.generation(), v.sels.version()),
    ))
}

fn bulk_duplicate(cx: &mut Cx<'_>, inv: &Invocation, n: usize) -> Result<Option<Bulk>, CmdError> {
    cx.editor().flush(inv.buffer);
    let shown = shown(cx, inv);
    let eol = line_break(cx.editor(), inv.buffer);
    let Some((sel, text, base, stamp)) = single(cx.editor(), inv) else {
        return Ok(None);
    };
    let plan = duplicate_plan(&text, &block(&text, &sel, shown), n, eol)?;
    if plan.inserted_len() <= PASTE_ON_POOL {
        return Ok(None);
    }
    let mut after = plan.selection(&sel, shown);
    let at = plan.at();
    if !shown {
        after.mark = sel.mark.map(|p| if p > at { p + plan.inserted_len() } else { p });
    }
    Ok(Some(Bulk {
        stamp,
        base,
        replaced: at..at,
        build: Box::new(move |text| plan.text(text)),
        after,
    }))
}

fn duplicate(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let n = match usize::try_from(inv.prefix.numeric()) {
            Ok(0) | Err(_) => return Ok(()),
            Ok(n) => n,
        };
        if let Some(bulk) = core.update(|cx| bulk_duplicate(cx, &inv, n))?? {
            return apply_bulk(&core, &inv, bulk).await;
        }
        core.update(|cx| duplicate_each(cx, &inv, n))?
    })
}

/// Several cursors can each copy the same line. Charge all of them before building
/// the first copy. Only the first insertion at EOF has to terminate the original line.
fn check_duplicates(text: &Text, sels: &SelectionSet, n: usize, eol: &'static str) -> CmdResult {
    if sels.len() == 1 {
        return Ok(());
    }
    let mut bytes = 0usize;
    let mut separator = 0;
    for sel in sels.as_slice() {
        let plan = duplicate_plan(text, &block(text, sel, sels.region.is_active()), n, eol)?;
        bytes = bytes.saturating_add(plan.copy_len());
        separator = separator.max(plan.missing.len());
    }
    fits(bytes, n, 1)?;
    ned_core::edit::open_tx::check_size(text.len().saturating_add(separator + bytes * n)).map_err(edit_error)
}

fn duplicate_each(cx: &mut Cx<'_>, inv: &Invocation, n: usize) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    crate::stale::check_view(ed, inv)?;
    let sels = &ed.views[inv.view].sels;
    let shown = sels.region.is_active();
    let eol = line_break(ed, inv.buffer);
    let text = ed.buffers.get(inv.buffer).ok_or_else(prepared::changed)?.text();
    check_duplicates(text, sels, n, eol)?;
    // Every cursor copies the original lines at their original boundary.
    // Adding a missing final break must not move the next insertion past it.
    let text = text.clone();
    run_each(cx, inv, |s| {
        let sel = s.selection();
        let plan = duplicate_plan(&text, &block(&text, &sel, shown), n, eol)?;
        let mut copies = plan.text(&text);
        if !plan.missing.is_empty() && s.last_edit_index().is_some() {
            // The previous insertion at EOF already begins with this break.
            copies.truncate(copies.len() - plan.missing.len());
        }
        s.replace(plan.at()..plan.at(), &copies).map_err(edit_error)?;
        let after = plan.selection(&sel, shown);
        s.set_head(after.head);
        if shown {
            s.set_mark(after.mark);
        }
        Ok(())
    })
}

#[derive(Clone, Copy)]
enum LineEdit {
    CopyUp,
    CopyDown,
    SwapUp,
    SwapDown,
    Move(i64),
    Delete,
}

fn map_cursors(group: &mut [Selection], active: bool, moved: impl Fn(Pos) -> Pos) {
    for sel in group {
        sel.head = moved(sel.head);
        sel.mark = sel.mark.filter(|_| active).map(&moved);
        sel.goal = None;
    }
}

/// Exchange the two bodies around their existing separator, even when the last line
/// has no break. An endpoint beyond the body includes its new break, if any.
fn swap_block(
    edits: &mut ned_text::ChangeSetBuilder,
    text: &Text,
    lines: &Range<u32>,
    down: bool,
    group: &mut [Selection],
    active: bool,
) {
    let count = text.line_count();
    if lines.end > count || (down && lines.end == count) {
        return;
    }
    let body = span(text, lines);
    let (upper, lower) = if down {
        (body.clone(), text.line_range(lines.end))
    } else {
        if lines.start == 0 {
            return;
        }
        (text.line_range(lines.start - 1), body.clone())
    };
    let separator = upper.end..lower.start;
    let start = if down { lower.end - body.len() } else { upper.start };
    let next = if down {
        start_of_line(text, i64::from(lines.end) + 1)
    } else {
        start + body.len() + separator.len()
    };
    let replaced = upper.start..lower.end;
    let swapped = format!(
        "{}{}{}",
        text.slice(lower),
        text.slice(separator),
        text.slice(upper)
    );
    edits.replace(replaced, &swapped);
    map_cursors(group, active, |p| {
        if p > body.end {
            next
        } else {
            start + (p - body.start)
        }
    });
}

struct LineMove {
    lines: Range<u32>,
    target: u32,
}

impl LineMove {
    fn height(&self) -> u32 {
        self.lines.end - self.lines.start
    }

    fn extent(&self) -> Range<u32> {
        self.lines.start.min(self.target)..self.lines.end.max(self.target + self.height())
    }
}

/// Each selected block passes up to `count` unselected lines. Place the leading
/// block first, then stop each following block where its neighbour will land.
fn move_blocks(
    edits: &mut ned_text::ChangeSetBuilder,
    text: &Text,
    mut moves: Vec<LineMove>,
    count: i64,
    eol: &'static str,
    cursors: &mut [Selection],
    active: bool,
) {
    let distance = u32::try_from(count.unsigned_abs()).unwrap_or(u32::MAX);
    if count > 0 {
        // A cursor after a final newline occupies an extra, empty row.
        let mut limit = text.line_count().max(moves.last().map_or(0, |m| m.lines.end));
        for m in moves.iter_mut().rev() {
            m.target = m.lines.start.saturating_add(distance).min(limit - m.height());
            limit = m.target;
        }
    } else {
        let mut limit = 0;
        for m in &mut moves {
            m.target = m.lines.start.saturating_sub(distance).max(limit);
            limit = m.target + m.height();
        }
    }
    moves.retain(|m| m.target != m.lines.start);
    // Overlapping paths form one replacement. Interleave selected blocks at
    // their destinations with runs of unselected lines in their original order.
    let last_row = text.line_of(text.len());
    let mut pieces = Vec::new();
    for group in moves.chunk_by(|a, b| a.extent().end > b.extent().start) {
        let first = group[0].extent().start;
        let end = group[group.len() - 1].extent().end;
        let (start, next, _) = whole_lines(text, &(first..end), eol);
        let mut replacement = String::with_capacity(next - start);
        let mut sources = group.iter().peekable();
        let mut targets = group.iter().peekable();
        let (mut source, mut row) = (first, first);
        while row < end {
            let lines = if let Some(m) = targets.next_if(|m| m.target == row) {
                m.lines.clone()
            } else {
                if let Some(m) = sources.next_if(|m| m.lines.start == source) {
                    source = m.lines.end;
                }
                let available = sources.peek().map_or(end, |m| m.lines.start) - source;
                let needed = targets.peek().map_or(end, |m| m.target) - row;
                let from = source;
                source += available.min(needed);
                from..source
            };
            row += lines.end - lines.start;
            let (from, to, missing) = whole_lines(text, &lines, eol);
            // EOF belongs to the final caret row, which can be a separate empty row.
            let limit = to + usize::from(lines.end > last_row);
            pieces.push((from..limit, start + replacement.len()));
            for chunk in text.chunks(from..to) {
                replacement.push_str(chunk);
            }
            replacement.push_str(missing);
        }
        edits.replace(start..next, &replacement);
    }
    // An inactive mark may belong to a different block or a line it passed.
    // Active regions travel together, including an endpoint at the next line start.
    pieces.sort_unstable_by_key(|(range, _)| range.start);
    let follow = |p: Pos| {
        let i = pieces.partition_point(|(range, _)| range.start <= p);
        if let Some((range, at)) = pieces[..i].last()
            && range.contains(&p)
        {
            *at + (p - range.start)
        } else {
            p
        }
    };
    for sel in cursors {
        let anchor = if active {
            sel.head.min(sel.mark.unwrap_or(sel.head))
        } else {
            sel.head
        };
        let at = follow(anchor);
        sel.head = at + (sel.head - anchor);
        sel.mark = sel
            .mark
            .map(|p| if active { at + (p - anchor) } else { follow(p) });
        sel.goal = None;
    }
}

/// Edit each contiguous set of selected lines once, even when several cursors share a line.
/// Insert the copy before the block in either direction: only which copy takes the cursors differs.
fn edit_blocks(
    text: &Text,
    version: Version,
    mut sels: SelSnapshot,
    action: LineEdit,
    eol: &'static str,
) -> (PreparedChange, SelSnapshot) {
    let mut edits = ChangeSet::builder(text.len());
    let active = sels.region.is_active();
    let cursors = std::sync::Arc::make_mut(&mut sels.sels);
    let mut moves = Vec::new();
    let mut offset = 0isize;
    let mut i = 0;
    while i < cursors.len() {
        let first = i;
        let mut lines = block(text, &cursors[i], active);
        i += 1;
        while let Some(sel) = cursors.get(i) {
            let next = block(text, sel, active);
            if next.start > lines.end {
                break;
            }
            lines.end = lines.end.max(next.end);
            i += 1;
        }
        let group = &mut cursors[first..i];
        match action {
            LineEdit::CopyUp | LineEdit::CopyDown => {
                let (start, end, missing) = whole_lines(text, &lines, eol);
                let mut copy = text.slice(start..end).to_string();
                copy.push_str(missing);
                edits.insert(start, &copy);
                let len = copy.len() as isize;
                let shift = offset
                    + if matches!(action, LineEdit::CopyDown) {
                        len
                    } else {
                        0
                    };
                map_cursors(group, active, |p| p.saturating_add_signed(shift));
                offset += len;
            }
            LineEdit::SwapUp | LineEdit::SwapDown => {
                let down = matches!(action, LineEdit::SwapDown);
                swap_block(&mut edits, text, &lines, down, group, active);
            }
            LineEdit::Move(_) => moves.push(LineMove { lines, target: 0 }),
            LineEdit::Delete => {
                let (start, end, _) = whole_lines(text, &lines, eol);
                // After a final newline the caret can be on an unnumbered empty row.
                // Only a block that includes the last caret row takes the preceding separator.
                let at_end = lines.end > text.line_of(text.len());
                let from = if at_end && lines.start > 0 {
                    text.line_range(lines.start - 1).end
                } else {
                    start
                };
                edits.delete(from..end);
                let after = offset - (end - from) as isize;
                for sel in group {
                    let (_, column) = text.to_line_col(sel.head, ColumnUnit::Char);
                    let dest = if !at_end {
                        text.from_line_col(lines.end, column, ColumnUnit::Char)
                            .saturating_add_signed(after)
                    } else if lines.start > 0 {
                        text.from_line_col(lines.start - 1, column, ColumnUnit::Char)
                            .saturating_add_signed(offset)
                    } else {
                        0
                    };
                    *sel = Selection::at(dest);
                }
                offset = after;
            }
        }
    }
    if let LineEdit::Move(count) = action {
        move_blocks(&mut edits, text, moves, count, eol, cursors, active);
    }
    (PreparedChange::from_edits(text, version, edits.build()), sels)
}

async fn edit_selected_lines(core: AsyncCx, inv: Invocation, action: LineEdit) -> CmdResult {
    let plan = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        let buffer = ed.buffers.get(inv.buffer)?;
        let sels = &ed.views.get(inv.view)?.sels;
        Some((
            buffer.text().clone(),
            buffer.version(),
            sels.snapshot(),
            (sels.generation(), sels.version()),
            line_break(ed, inv.buffer),
        ))
    })?;
    let Some((text, version, sels, stamp, eol)) = plan else {
        return Ok(());
    };
    let label = match action {
        LineEdit::CopyUp | LineEdit::CopyDown => "Copying lines",
        LineEdit::SwapUp | LineEdit::SwapDown | LineEdit::Move(_) => "Moving lines",
        LineEdit::Delete => "Deleting lines",
    };
    let activity = ned_core::redisplay::modeline::RunningActivity::begin(&core, "line edit", label.into())?;
    let work = core
        .services()
        .cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |_| {
            edit_blocks(&text, version, sels, action, eol)
        });
    let (change, after) = activity.wait(&inv, work).await??;
    if change.changes.is_empty() {
        return Ok(());
    }
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        if !ed
            .views
            .get(inv.view)
            .is_some_and(|v| v.buffer == inv.buffer && (v.sels.generation(), v.sels.version()) == stamp)
        {
            return Err(prepared::changed());
        }
        for edit in change.changes.edits() {
            ned_core::edit::readonly::check_edit(ed, inv.buffer, &edit.at, &edit.text).map_err(edit_error)?;
        }
        cx.edit(inv.buffer)
            .map_err(edit_error)?
            .apply_prepared(change)
            .map_err(prepared::refused)?;
        let ed = cx.editor();
        ed.flush(inv.buffer);
        ed.views[inv.view].sels.restore(&after);
        Ok(())
    })?
}

fn copy_lines_up(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(edit_selected_lines(core, inv, LineEdit::CopyUp))
}

fn copy_lines_down(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(edit_selected_lines(core, inv, LineEdit::CopyDown))
}

fn swap_lines_up(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(edit_selected_lines(core, inv, LineEdit::SwapUp))
}

fn swap_lines_down(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(edit_selected_lines(core, inv, LineEdit::SwapDown))
}

fn delete_lines(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(edit_selected_lines(core, inv, LineEdit::Delete))
}

/// A missing final break goes in `missing` for moved lines or `gap` for lines they pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Moved {
    from: Range<Pos>,
    missing: &'static str,
    passed: Range<Pos>,
    gap: &'static str,
    down: bool,
}

impl Moved {
    fn replaced(&self) -> Range<Pos> {
        if self.down {
            self.from.start..self.passed.end
        } else {
            self.passed.start..self.from.end
        }
    }

    fn new_start(&self) -> Pos {
        if self.down {
            self.from.start + self.passed.len() + self.gap.len()
        } else {
            self.passed.start
        }
    }

    fn text(&self, text: &Text) -> String {
        let (moved, passed) = (text.slice(self.from.clone()), text.slice(self.passed.clone()));
        if self.down {
            format!("{passed}{}{moved}{}", self.gap, self.missing)
        } else {
            format!("{moved}{}{passed}", self.missing)
        }
    }

    /// Include the end position so a selection ending at the next line's start follows the move.
    fn follow(&self, p: Pos) -> Pos {
        let replaced = self.replaced();
        let grown = self.missing.len() + self.gap.len();
        if (self.from.start..=self.from.end).contains(&p) {
            self.new_start() + (p - self.from.start)
        } else if p < replaced.start {
            p
        } else if p > replaced.end {
            p + grown
        } else if self.down {
            p - self.from.len()
        } else {
            p + self.from.len() + self.missing.len()
        }
    }

    fn selection(&self, sel: &Selection) -> Selection {
        Selection {
            head: self.follow(sel.head),
            mark: sel.mark.map(|m| self.follow(m)),
            goal: None,
        }
    }
}

/// A final line without a break gets `eol` whether it moves or another line passes it.
pub(crate) fn moved_lines(text: &Text, lines: &Range<u32>, n: i64, eol: &'static str) -> Option<Moved> {
    if n == 0 {
        return None;
    }
    let (start, next, missing) = whole_lines(text, lines, eol);
    let (passed, gap) = if n > 0 {
        let to = start_of_line(text, i64::from(lines.end).saturating_add(n));
        let ends_with_break = to > next && text.line_range(text.line_of(to - 1)).end < to;
        (next..to, if to > next && !ends_with_break { eol } else { "" })
    } else {
        (
            start_of_line(text, i64::from(lines.start).saturating_add(n))..start,
            "",
        )
    };
    (!passed.is_empty()).then_some(Moved {
        from: start..next,
        missing,
        passed,
        gap,
        down: n > 0,
    })
}

fn bulk_move(cx: &mut Cx<'_>, inv: &Invocation, n: i64) -> Option<Bulk> {
    cx.editor().flush(inv.buffer);
    let shown = shown(cx, inv);
    let eol = line_break(cx.editor(), inv.buffer);
    let (sel, text, base, stamp) = single(cx.editor(), inv)?;
    let moved = moved_lines(&text, &block(&text, &sel, shown), n, eol)?;
    let replaced = moved.replaced();
    if replaced.len() <= PASTE_ON_POOL {
        return None;
    }
    let after = moved.selection(&sel);
    Some(Bulk {
        stamp,
        base,
        replaced,
        build: Box::new(move |text| moved.text(text)),
        after,
    })
}

async fn move_lines(core: AsyncCx, inv: Invocation, n: i64) -> CmdResult {
    if n == 0 {
        return Ok(());
    }
    if core.update(|cx| cursors(cx, &inv))? > 1 {
        return edit_selected_lines(core, inv, LineEdit::Move(n)).await;
    }
    if let Some(bulk) = core.update(|cx| bulk_move(cx, &inv, n))? {
        return apply_bulk(&core, &inv, bulk).await;
    }
    core.update(|cx| move_lines_each(cx, &inv, n))?
}

fn move_lines_each(cx: &mut Cx<'_>, inv: &Invocation, n: i64) -> CmdResult {
    cx.editor().flush(inv.buffer);
    let shown = shown(cx, inv);
    let eol = line_break(cx.editor(), inv.buffer);
    run_each(cx, inv, |s| {
        let sel = s.selection();
        let edit = {
            let Some(text) = text_of(s) else {
                return Ok(());
            };
            moved_lines(&text, &block(&text, &sel, shown), n, eol).map(|m| {
                let new = m.text(&text);
                (m, new)
            })
        };
        let Some((moved, new)) = edit else {
            return Ok(());
        };
        s.replace(moved.replaced(), &new).map_err(edit_error)?;
        let after = moved.selection(&sel);
        s.set_head(after.head);
        s.set_mark(after.mark);
        Ok(())
    })
}

fn move_lines_down(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    let n = inv.prefix.numeric();
    Box::pin(move_lines(core, inv, n))
}

fn move_lines_up(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    let n = inv.prefix.numeric().saturating_neg();
    Box::pin(move_lines(core, inv, n))
}

fn join(s: &mut SelCx<'_, '_>, line: u32) -> Result<Option<Pos>, CmdError> {
    let join = {
        let Some(syntax) = text_syntax(s) else {
            return Ok(None);
        };
        syntax.with(|syntax| syntax.join_line(line))
    };
    let Some(join) = join else {
        return Ok(None);
    };
    s.replace(join.edit.range, &join.edit.text).map_err(edit_error)?;
    Ok(Some(join.point))
}

fn join_previous(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    join_lines(cx, inv, true)
}

fn join_next(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    join_lines(cx, inv, false)
}

/// Resolve breaks before editing. Otherwise merging a line moves other
/// cursors on it up a row and a second join takes an unrelated line.
fn join_lines(cx: &mut Cx<'_>, inv: &Invocation, previous: bool) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    crate::stale::check_view(ed, inv)?;
    let sels = &ed.views[inv.view].sels;
    let text = ed.buffers.get(inv.buffer).ok_or_else(prepared::changed)?.text();
    let following = !previous || inv.prefix.is_given();
    let targets: Vec<_> = sels
        .as_slice()
        .iter()
        .map(|sel| {
            if previous && sels.region.is_active() && sel.range().is_some_and(|r| !r.is_empty()) {
                let lines = block(text, sel, true);
                lines.start + 1..lines.end
            } else {
                let line = text.line_of(sel.head) + u32::from(following);
                line..line + 1
            }
        })
        .collect();

    // Visits and joins both run bottom-up. Only the last break can be
    // shared with the next selection, which should land at the same point.
    let mut last = None;
    run_each(cx, inv, |s| {
        let lines = targets[s.index()].clone();
        if lines.is_empty() {
            return Ok(());
        }
        let first = lines.start;
        let mut at = None;
        for line in lines.rev() {
            let point = match last {
                Some((done, pos, owner)) if line == done && s.last_edit_index() == Some(owner) => {
                    Some((pos, owner))
                }
                _ => join(s, line)?.map(|pos| (pos, s.index())),
            };
            at = point.or(at);
        }
        if let Some((pos, owner)) = at {
            last = Some((first, pos, owner));
            s.set_head(pos);
        } else if let Some(text) = text_of(s) {
            s.set_head(text.line_range(first).start);
        }
        Ok(())
    })
}

/// In CRLF buffers, strip `\r` so lines compare like the last line, whose break `span` omits.
fn sorted_lines(text: &str, unique: bool, eol: &str) -> String {
    let crlf = eol == "\r\n";
    let mut lines: Vec<&str> = text
        .split('\n')
        .map(|l| {
            if crlf {
                l.strip_suffix('\r').unwrap_or(l)
            } else {
                l
            }
        })
        .collect();
    lines.sort_unstable();
    if unique {
        lines.dedup();
    }
    lines.join(eol)
}

/// Walk left through selections that touch a common line. An endpoint at
/// the next line's start includes the break, but leaves that line separate.
fn sort_group(text: &Text, cursors: &[Selection], last: usize) -> (usize, Range<u32>, Option<Pos>) {
    let mut first = last;
    let mut lines = block(text, &cursors[last], true);
    while first > 0 {
        let previous = block(text, &cursors[first - 1], true);
        if previous.end <= lines.start {
            break;
        }
        lines.start = previous.start;
        first -= 1;
    }
    let end = cursors[first..=last]
        .iter()
        .rev()
        .filter_map(Selection::range)
        .find(|r| !r.is_empty())
        .map(|r| r.end);
    (first, lines, end)
}

fn select_sorted(s: &mut SelCx<'_, '_>, before: Selection, range: Range<Pos>) {
    if let Some(mark) = before.mark.filter(|&m| m != before.head) {
        let (head, mark) = if before.head > mark {
            (range.end, range.start)
        } else {
            (range.start, range.end)
        };
        s.set_head(head);
        s.set_mark(Some(mark));
    }
}

/// Sort the whole buffer on the first visit, before any cursor limits the editable range.
fn sort_lines(cx: &mut Cx<'_>, inv: &Invocation, unique: bool) -> CmdResult {
    cx.editor().flush(inv.buffer);
    let shown = crate::mark::has_active_region(cx.editor(), inv.view);
    let mut whole = !shown;
    let mut cursors = cx.editor().views[inv.view].sels.clone();
    let restore = whole && cursors.len() > 1;
    // A replacement maps other endpoints inside it to its start. Remember
    // the result for the rest of the group, including a read-only refusal.
    let mut first = cursors.len();
    let mut shared: Result<Option<Range<Pos>>, CmdError> = Ok(None);
    let eol = line_break(cx.editor(), inv.buffer);
    run_each(cx, inv, |s| {
        let i = s.index();
        if i >= first {
            if let Some(range) = shared.clone()? {
                select_sorted(s, cursors.as_slice()[i], range);
            }
            return Ok(());
        }
        let Some(text) = text_of(s) else {
            return Ok(());
        };
        let (rows, selected_end) = if shown {
            let (from, rows, end) = sort_group(&text, cursors.as_slice(), i);
            first = from;
            if end.is_none() {
                shared = Ok(None);
                return Ok(());
            }
            (rows, end)
        } else if std::mem::take(&mut whole) {
            (0..text.line_count().max(1), None)
        } else {
            return Ok(());
        };
        let mut range = span(&text, &rows);
        // In a mixed file the CR travels with its row, including the last row of the sort.
        if eol == "\n" && range.end < text.len() && text.rope().byte(range.end) == b'\r' {
            range.end += 1;
        }
        let has_break = range.end < text.len();
        let lines = text.slice(range.clone()).to_cow().into_owned();
        let sorted = sorted_lines(&lines, unique, eol);
        if sorted != lines {
            if let Err(err) = s.replace(range.clone(), &sorted).map_err(edit_error) {
                shared = Err(err.clone());
                return Err(err);
            }
            if restore {
                s.cx().editor().flush(inv.buffer);
                let after = text_of(s).ok_or_else(prepared::changed)?;
                cursors.map_with(ned_text::Assoc::Before, |p, _| {
                    let (line, col) = text.to_line_col(p, ColumnUnit::Char);
                    after.from_line_col(line, col, ColumnUnit::Char)
                });
            }
        }
        if let Some(selected_end) = selected_end {
            let start = range.start;
            let mut end = start + sorted.len();
            if selected_end > range.end {
                end += selected_end - range.end;
            } else if has_break && sorted.ends_with('\r') && eol == "\n" {
                end -= 1;
            }
            select_sorted(s, cursors.as_slice()[i], start..end);
            shared = Ok(Some(start..end));
        }
        Ok(())
    })?;
    if restore {
        cx.editor().views[inv.view].sels = cursors;
    }
    Ok(())
}

fn sort(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    sort_lines(cx, inv, false)
}

fn sort_unique(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    sort_lines(cx, inv, true)
}

fn ends_sentence(word: &str) -> bool {
    word.trim_end_matches(['"', '\'', ')', ']', '}'])
        .ends_with(['.', '?', '!'])
}

fn blank(c: char) -> bool {
    matches!(c, ' ' | '\t')
}

fn indentation(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches(blank).len()]
}

fn quote_prefix(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches(|c| blank(c) || c == '>').len()]
}

fn list_prefix(line: &str) -> Option<&str> {
    let body = &line[quote_prefix(line).len()..];
    let marker = item_marker(body)?;
    // A year followed by a period usually belongs to the sentence.
    let rest = &body[marker.len()..];
    if marker.len() > 4 || (!rest.is_empty() && !rest.starts_with(blank)) {
        return None;
    }
    Some(&line[..line.len() - rest.trim_start_matches(blank).len()])
}

fn item_indent(item: &str) -> String {
    let quote = quote_prefix(item);
    format!("{quote}{}", " ".repeat(item.len() - quote.len()))
}

fn adaptive_prefix(line: &str) -> &str {
    let marks = |c: char| {
        blank(c)
            || matches!(
                c,
                '-' | '–' | '!' | '|' | '#' | '%' | ';' | '>' | '*' | '·' | '•' | '‣' | '⁃' | '◦'
            )
    };
    &line[..line.find(|c: char| !marks(c)).unwrap_or(line.len())]
}

fn runs(prefix: &str) -> impl Iterator<Item = &str> {
    prefix.split(blank).filter(|run| !run.is_empty())
}

/// Use the second line's prefix if its marks appear in order in the first. Otherwise
/// keep their common prefix. A lone line's marks become spaces on continuation lines.
fn continuation_prefix(first: &str, second: Option<&str>) -> String {
    let Some(second) = second else {
        return if first.chars().all(blank) {
            first.to_owned()
        } else {
            " ".repeat(first.chars().count())
        };
    };
    let mut rest = first;
    let in_order = runs(second).all(|run| match rest.find(run) {
        Some(at) => {
            rest = &rest[at + run.len()..];
            true
        }
        None => false,
    });
    if in_order {
        return second.to_owned();
    }
    first
        .chars()
        .zip(second.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a)
        .collect()
}

/// `wide` keeps two spaces after a sentence, even when the sentence ends at a line break.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Word {
    start: usize,
    end: usize,
    wide: bool,
}

fn words_of_line(text: &str, from: usize, line_end: usize, out: &mut Vec<Word>) {
    let mut at = from;
    while at < line_end {
        let rest = &text[at..line_end];
        let start = at + (rest.len() - rest.trim_start().len());
        if start >= line_end {
            break;
        }
        let end = start
            + text[start..line_end]
                .find(char::is_whitespace)
                .unwrap_or(line_end - start);
        let gap = &text[end..line_end];
        let wide = ends_sentence(&text[start..end]) && (gap.starts_with("  ") || gap.trim().is_empty());
        out.push(Word { start, end, wide });
        at = end;
    }
}

#[derive(Debug)]
pub(crate) struct Filled {
    range: Range<Pos>,
    text: String,
    /// The words' starts and ends in the replaced text, with their starts in the new one.
    words: Vec<(usize, usize, usize)>,
}

impl Filled {
    /// Stay on the same character within a word. Between words, follow the next word.
    pub(crate) fn follow(&self, p: Pos) -> Pos {
        if p < self.range.start {
            return p;
        }
        if p > self.range.end {
            return p - self.range.len() + self.text.len();
        }
        let at = p - self.range.start;
        let to = match self
            .words
            .get(self.words.partition_point(|&(_, end, _)| end < at))
        {
            Some(&(start, _, new)) if at >= start => new + (at - start),
            Some(&(_, _, new)) if at >= self.words.first().map_or(0, |w| w.0) => new,
            Some(_) => at.min(self.words.first().map_or(0, |w| w.2)),
            None => self.text.len(),
        };
        self.range.start + to
    }
}

fn fill_range(
    text: &Text,
    range: Range<Pos>,
    (width, tab): (usize, u32),
    eol: &str,
    (rest, git_comment): (&str, Option<&str>),
    prefix_of: impl Fn(usize, &str) -> usize,
    justify: bool,
) -> Option<Filled> {
    let original = text.slice(range.clone()).to_string();
    let mut words = Vec::new();
    let mut first_prefix = "";
    let mut start = 0;
    for (i, raw) in original.split_inclusive('\n').enumerate() {
        let line = raw
            .strip_suffix('\n')
            .map_or(raw, |l| l.strip_suffix('\r').unwrap_or(l));
        let skip = prefix_of(i, line);
        if i == 0 {
            first_prefix = &line[..skip];
        }
        words_of_line(&original, start + skip, start + line.len(), &mut words);
        start += raw.len();
    }
    if words.is_empty() {
        return None;
    }
    let gap_after = |i: usize| if words[i].wide { 2 } else { 1 };
    let unit = ColumnUnit::Display { tab };
    let continuation = Text::from(rest).to_line_col(rest.len(), unit).1 as usize;
    // The filled lines: their words' indices and the column each ends at.
    let mut lines: Vec<(Range<usize>, usize)> = Vec::new();
    let (_, left) = text.to_line_col(range.start + first_prefix.len(), unit);
    let (mut first, mut column) = (0, left as usize);
    // Git strips a line starting with its comment prefix. Keep such words with their predecessor.
    let word_text = |w: &Word| &original[w.start..w.end];
    let git_comment = git_comment.filter(|_| rest.is_empty());
    let mut i = 0;
    for group in words.chunk_by(|_, next| git_comment.is_some_and(|p| word_text(next).starts_with(p))) {
        let len = group
            .iter()
            .enumerate()
            .map(|(j, word)| {
                let gap = if j == 0 { 0 } else { gap_after(i + j - 1) };
                gap + ned_core::prompt::annotation::cells(word_text(word))
            })
            .sum::<usize>();
        if i > 0 && column + gap_after(i - 1) + len > width {
            lines.push((first..i, column));
            (first, column) = (i, continuation);
        } else if i > 0 {
            column += gap_after(i - 1);
        }
        column += len;
        i += group.len();
    }
    lines.push((first..words.len(), column));
    let mut out = String::with_capacity(original.len());
    let mut placed = Vec::with_capacity(words.len());
    let last = lines.len() - 1;
    for (n, (line, end)) in lines.into_iter().enumerate() {
        if n == 0 {
            out.push_str(first_prefix);
        } else {
            out.push_str(eol);
            out.push_str(rest);
        }
        let stretch = if justify && n < last {
            width.saturating_sub(end)
        } else {
            0
        };
        let mut extra = spread(line.len().saturating_sub(1), stretch);
        for i in line.clone() {
            if i > line.start {
                out.extend(std::iter::repeat_n(
                    ' ',
                    gap_after(i - 1) + extra.next().unwrap_or(0),
                ));
            }
            let word = &words[i];
            placed.push((word.start, word.end, out.len()));
            out.push_str(&original[word.start..word.end]);
        }
    }
    (out != original).then_some(Filled {
        range,
        text: out,
        words: placed,
    })
}

/// Start at half a gap to round the cumulative share of extra spaces to the nearest column.
fn spread(gaps: usize, ncols: usize) -> impl Iterator<Item = usize> {
    let mut fraction = ncols + gaps / 2;
    (0..gaps).map(move |_| {
        let add = fraction / gaps;
        fraction = fraction % gaps + ncols;
        add
    })
}

fn paragraph_lines(syntax: &TextSyntax, head: Pos) -> Option<Range<u32>> {
    let text = &syntax.text;
    let (start, end) = syntax.lang().paragraphs.mark(text, head);
    let filled = |l: &u32| !text.slice(text.line_range(*l)).to_string().trim().is_empty();
    let first = (text.line_of(start)..=text.line_of(end)).find(filled)?;
    let last = (first..=text.line_of(end)).rev().find(filled)?;
    Some(first..last + 1)
}

fn fill_text_lines(
    text: &Text,
    range: Range<Pos>,
    width: (usize, u32),
    eol: &str,
    justify: bool,
    mode: &FillMode,
) -> Option<Filled> {
    let code = matches!(mode, FillMode::Code);
    let start = text.line_of(range.start);
    let first = text
        .slice(range.start..text.line_range(start).end.min(range.end))
        .to_string();
    // A bullet belongs only to the first line. A dash in a continuation can
    // be the sign of a number or part of a command option.
    let item = if code { None } else { list_prefix(&first) };
    let prefix: fn(&str) -> &str = if code {
        indentation
    } else if item.is_some() {
        quote_prefix
    } else {
        adaptive_prefix
    };
    let first_prefix = item.unwrap_or_else(|| prefix(&first));
    let rest = if let Some(item) = item {
        item_indent(item)
    } else {
        let second = (text.line_of(range.end) > start).then(|| {
            let line = text.line_range(start + 1);
            text.slice(line.start..line.end.min(range.end)).to_string()
        });
        continuation_prefix(first_prefix, second.as_deref().map(prefix))
    };
    let strip = |i: usize, line: &str| {
        if i == 0 {
            return first_prefix.len();
        }
        let own = prefix(line);
        if runs(own).eq(runs(&rest)) {
            own.len()
        } else {
            indentation(line).len()
        }
    };
    let git_comment = match mode {
        FillMode::Git(prefix) => Some(prefix.as_str()),
        _ => None,
    };
    fill_range(text, range, width, eol, (&rest, git_comment), strip, justify)
}

/// Keep repeated comment markers and `!` in the prefix so filling preserves `///`, `//!` and `;;;`.
fn comment_prefix(line: &str) -> usize {
    let indent = indentation(line).len();
    let rest = &line[indent..];
    let Some(first) = rest.chars().next() else {
        return indent;
    };
    let marks = rest.len() - rest.trim_start_matches([first, '!']).len();
    let blanks = rest[marks..].len() - rest[marks..].trim_start_matches(blank).len();
    indent + marks + blanks
}

#[derive(PartialEq, Eq)]
enum FillLine {
    Text,
    Comment(String),
    Inline(Pos),
    Separator,
}

#[derive(Default)]
struct CommentRun<'a> {
    language: &'a str,
    marker: String,
    fence: Option<String>,
}

fn directive(body: &str) -> bool {
    let word = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    body.split_once(':').is_some_and(|(key, value)| {
        !key.is_empty() && key.bytes().all(word) && value.bytes().next().is_some_and(word)
    })
}

fn tool_directive(language: &str, marker: &str, body: &str) -> bool {
    let mut words = body.split_ascii_whitespace();
    match (language, marker, words.next()) {
        (
            "javascript" | "typescript" | "tsx",
            "//",
            Some("@ts-expect-error" | "eslint-disable-next-line"),
        ) => true,
        ("python", "#", Some("fmt:")) | ("c" | "cpp", "//", Some("clang-format")) => {
            matches!(words.next(), Some("off" | "on"))
        }
        ("bash", "#", Some("shellcheck")) => words.next().is_some_and(|s| s.starts_with("disable=")),
        _ => false,
    }
}

impl CommentRun<'_> {
    /// Empty comment lines split paragraphs but keep a fence open. A new item starts its own run.
    fn classify(&mut self, content: &str) -> (FillLine, bool) {
        let prefix = comment_prefix(content);
        let marker = content[..prefix].trim_matches(blank);
        if marker != self.marker {
            self.marker = marker.to_owned();
            self.fence = None;
        }
        let spaced = content[..prefix].ends_with(blank);
        let body = &content[prefix..];
        let item = list_prefix(body);
        if fenced(body, &mut self.fence)
            || body.trim().is_empty()
            || (!spaced && directive(body))
            || tool_directive(self.language, marker, body)
            || body.starts_with("+build ")
            || body.starts_with('|')
            || (body.starts_with('#') && marker != "#")
            || item == Some(body)
        {
            return (FillLine::Separator, false);
        }
        let mut key = marker.to_owned();
        if spaced {
            key.push(' ');
        }
        (FillLine::Comment(key), item.is_some())
    }

    fn line(&mut self, syn: &Syntax<'_>, l: u32) -> (FillLine, bool) {
        let text = syn.text();
        let range = text.line_range(l);
        let at = crate::comment::line_comment_start(syn, range.end).filter(|&at| range.contains(&at));
        if let Some(at) = at {
            let content = text.slice(range.clone()).to_cow();
            if at == 0 && content.starts_with("#!") {
                return (FillLine::Separator, false);
            }
            if at == range.start + indentation(&content).len() {
                return self.classify(&content);
            }
        }
        self.fence = None;
        (at.map_or(FillLine::Text, FillLine::Inline), false)
    }
}

fn full_comment(syn: &Syntax<'_>, line: u32) -> bool {
    let range = syn.text().line_range(line);
    let at = syn.chars().skip_blanks(range.start);
    at < range.end
        && crate::comment::may_start_comment(syn, at)
        && crate::comment::line_comment_start(syn, range.end) == Some(at)
}

fn fill_comment_lines(
    text: &Text,
    range: Range<Pos>,
    prefix_start: Pos,
    width: (usize, u32),
    eol: &str,
    justify: bool,
) -> Option<Filled> {
    let offset = range.start - prefix_start;
    let first = text
        .slice(prefix_start..text.line_range(text.line_of(prefix_start)).end)
        .to_cow();
    let prefix = &first[..comment_prefix(&first)];
    let item = list_prefix(&first[prefix.len()..]).unwrap_or_default();
    let first_len = prefix.len() + item.len();
    let rest = format!("{prefix}{}", item_indent(item));
    let strip = |i: usize, line: &str| {
        if i != 0 {
            comment_prefix(line)
        } else if offset < first_len {
            (first_len - offset).min(line.len())
        } else {
            // Keep the gap after the unselected word to the left.
            indentation(line).len()
        }
    };
    fill_range(text, range, width, eol, (&rest, None), strip, justify)
}

fn region_paragraphs(syntax: &TextSyntax, region: &Range<Pos>) -> Vec<Range<u32>> {
    let text = &syntax.text;
    let mut out: Vec<Range<u32>> = Vec::new();
    let mut at = region.start;
    while let Some(lines) = paragraph_lines(syntax, at) {
        let after_last = out.last().map_or(0, |l| l.end);
        if lines.start < after_last || text.line_range(lines.start).start >= region.end {
            break;
        }
        at = start_of_line(text, i64::from(lines.end));
        out.push(lines);
    }
    out
}

enum FillPlan {
    Text(Range<Pos>),
    Comment { range: Range<Pos>, prefix_start: Pos },
}

/// Clip a run to the selection. Keep the gap before any unselected word or trailing comment.
fn plan_run(plan: &mut Vec<FillPlan>, text: &Text, kind: FillLine, lines: Range<u32>, selected: &Range<Pos>) {
    let mut range = span(text, &lines);
    let prefix_start = range.start;
    range.start = range.start.max(selected.start);
    if range.end > selected.end {
        range.end = range.start + text.slice(range.start..selected.end).to_cow().trim_end().len();
    }
    if range.is_empty() {
        return;
    }
    match kind {
        FillLine::Text => plan.push(FillPlan::Text(range)),
        FillLine::Comment(_) => plan.push(FillPlan::Comment { range, prefix_start }),
        FillLine::Inline(at) => {
            if range.start < at {
                let code = text.slice(range.start..at.min(range.end)).to_cow();
                let end = range.start + code.trim_end().len();
                if range.start < end {
                    plan.push(FillPlan::Text(range.start..end));
                }
            }
            if range.end > at {
                let comment = text.slice(at..text.line_range(lines.start).end).to_cow();
                if matches!(CommentRun::default().classify(&comment).0, FillLine::Separator) {
                    return;
                }
                plan.push(FillPlan::Comment {
                    range: range.start.max(at)..range.end,
                    prefix_start: at,
                });
            }
        }
        FillLine::Separator => {}
    }
}

enum FillMode {
    Code,
    Markdown(Vec<Range<u32>>),
    Org,
    Data,
    Git(String),
    Text,
}

/// Scan once through the last selected paragraph. Fences can span blank lines.
fn markdown_fences(text: &Text, end: Pos) -> Vec<Range<u32>> {
    let mut blocks = Vec::new();
    let mut code = None;
    let mut start = 0;
    let mut quotes = 0;
    let mut offset = 0;
    let mut seen = 0;
    let first = text.slice(text.line_range(0)).to_cow();
    let marker = first.trim_end();
    if matches!(marker, "---" | "+++")
        && let Some(last) = (1..=text.line_of(end)).find(|&n| {
            let line = text.slice(text.line_range(n)).to_cow();
            line.trim_end() == marker || (marker == "---" && line.trim_end() == "...")
        })
    {
        blocks.push(0..last + 1);
        seen = text.line_range(last).end;
    }
    for chunk in text.chunks(0..end) {
        for i in memchr::memchr2_iter(b'`', b'~', chunk.as_bytes()) {
            if offset + i < seen {
                continue;
            }
            let n = text.line_of(offset + i);
            let range = text.line_range(n);
            seen = range.end;
            let line = text.slice(range).to_cow();
            let mut body = &*line;
            if code.is_none() {
                while let Some(item) = list_prefix(body) {
                    body = &body[item.len()..];
                }
            }
            body = &body[quote_prefix(body).len()..];
            let depth = line[..line.len() - body.len()].matches('>').count();
            if code.is_none() {
                if fenced(body, &mut code) {
                    start = n;
                    quotes = depth;
                }
            } else if depth == quotes && fenced(body, &mut code) && code.is_none() {
                blocks.push(start..n + 1);
            }
        }
        offset += chunk.len();
    }
    if code.is_some() {
        blocks.push(start..text.line_count());
    }
    blocks
}

fn fill_mode(ed: &Editor, inv: &Invocation, region: bool) -> FillMode {
    let b = inv.buffer;
    if derives(ed, b, "code") {
        FillMode::Code
    } else if derives(ed, b, "markdown")
        && let Some(syntax) = TextSyntax::of(ed, b)
        && let Some(last) = ed.views.get(inv.view).and_then(|v| v.sels.as_slice().last())
    {
        let at = last.range().filter(|_| region).map_or(last.head, |r| r.end);
        let end = syntax.forward_paragraph(at, 1);
        FillMode::Markdown(markdown_fences(&syntax.text, end))
    } else if derives(ed, b, "org") {
        FillMode::Org
    } else if derives(ed, b, "yaml") || derives(ed, b, "toml") {
        FillMode::Data
    } else if derives(ed, b, "gitcommit")
        && let Some(buffer) = ed.buffers.get(b)
    {
        FillMode::Git(ned_core::edit_session::git_comment_prefix(buffer.text()))
    } else {
        FillMode::Text
    }
}

fn org_separator(line: &str, drawer: &mut bool) -> bool {
    if let Some(directive) = line.trim_start().strip_prefix("#+") {
        let name = directive.split_whitespace().next().unwrap_or_default();
        if name.eq_ignore_ascii_case("begin_src") || name.eq_ignore_ascii_case("end_src") {
            *drawer = name.eq_ignore_ascii_case("begin_src");
        }
        return true;
    }
    if crate::fold::heading_level(line.bytes()).is_some() {
        *drawer = false;
    } else if line.trim().eq_ignore_ascii_case(":PROPERTIES:") {
        *drawer = true;
    } else if *drawer {
        *drawer = !line.trim().eq_ignore_ascii_case(":END:");
    } else {
        return false;
    }
    true
}

/// Split before stripping prefixes so a repeated marker cannot disappear on joining lines.
fn prose_plan(
    text: &Text,
    paragraphs: Vec<Range<u32>>,
    selected: Option<&Range<Pos>>,
    head: Pos,
    mode: &FillMode,
) -> Vec<FillPlan> {
    let mut plan = Vec::new();
    let Some(initial) = paragraphs.first() else {
        return plan;
    };
    let mut fences = match mode {
        FillMode::Markdown(blocks) => &blocks[blocks.partition_point(|r| r.end <= initial.start)..],
        _ => &[][..],
    };
    let (first, last) = match selected {
        Some(r) => region_lines(text, r),
        None => {
            let line = text.line_of(head).clamp(initial.start, initial.end - 1);
            (line, line)
        }
    };
    let mut add = |start, end, kind| {
        if start < end && start <= last && first < end {
            plan_run(&mut plan, text, kind, start..end, &(0..text.len()));
        }
    };
    let mut drawer = false;
    for lines in paragraphs {
        let mut comments = CommentRun::default();
        let mut start = lines.start;
        let mut current = FillLine::Text;
        for n in lines.clone() {
            while fences.first().is_some_and(|r| r.end <= n) {
                fences = &fences[1..];
            }
            let line = text.slice(text.line_range(n)).to_cow();
            let body = line.trim_start();
            let item = list_prefix(&line);
            let heading = body.trim_start_matches('#');
            let (kind, new_item) = if (matches!(mode, FillMode::Org) && org_separator(&line, &mut drawer))
                || fences.first().is_some_and(|r| r.contains(&n))
                || body.starts_with('|')
                || item == Some(&*line)
                || (matches!(mode, FillMode::Markdown(_))
                    && ((body.starts_with('#') && (heading.is_empty() || heading.starts_with(blank)))
                        || (!body.is_empty()
                            && (body.trim_end().trim_matches('=').is_empty()
                                || body.trim_end().trim_matches('-').is_empty()))))
            {
                (FillLine::Separator, false)
            } else if let FillMode::Git(prefix) = mode
                && line.starts_with(prefix.as_str())
            {
                if comment_prefix(&line) >= prefix.len() {
                    comments.classify(&line)
                } else {
                    (FillLine::Separator, false)
                }
            } else if matches!(mode, FillMode::Data) && body.starts_with('#') {
                comments.classify(&line)
            } else if matches!(mode, FillMode::Data) && selected.is_none() {
                (FillLine::Separator, false)
            } else {
                comments.fence = None;
                (FillLine::Text, item.is_some())
            };
            if kind != current || new_item {
                add(start, n, current);
                start = n;
                current = kind;
            }
        }
        add(start, lines.end, current);
    }
    plan
}

/// In code, never join an unselected line to a comment.
fn fill_plan(syntax: &TextSyntax, sel: &Selection, region: bool, mode: &FillMode) -> Vec<FillPlan> {
    let text = &syntax.text;
    let selected = sel.range().filter(|r| region && !r.is_empty());
    let paragraphs = || match &selected {
        Some(r) => region_paragraphs(syntax, r),
        None => paragraph_lines(syntax, sel.head).into_iter().collect(),
    };
    if !matches!(mode, FillMode::Code) {
        return prose_plan(text, paragraphs(), selected.as_ref(), sel.head, mode);
    }
    let line_comments = syntax
        .lang()
        .comment
        .as_ref()
        .is_some_and(|c| c.insert_end().is_empty());
    syntax.with(|syn| {
        let mut plan = Vec::new();
        let mut comments = CommentRun {
            language: syntax.language_name(),
            ..Default::default()
        };
        let cursor = text.line_of(sel.head);
        let (first, last) = selected
            .as_ref()
            .map_or((cursor, cursor), |r| region_lines(text, r));
        let mut from = first;
        if line_comments && full_comment(syn, first) {
            // A selection can start halfway through a fenced example.
            while from > 0 && full_comment(syn, from - 1) {
                from -= 1;
            }
        } else if selected.is_none() {
            return plan;
        }
        let ranges = if selected.is_some() {
            paragraphs()
        } else {
            std::iter::once(from..text.line_count()).collect()
        };
        let whole = 0..text.len();
        let bounds = selected.as_ref().unwrap_or(&whole);
        let mut scanned = from;
        for lines in ranges {
            let mut start = lines.start;
            let mut end = lines.end;
            if selected.is_some() {
                start = start.max(first);
                end = end.min(last + 1);
                if start < end && bounds.start >= text.line_range(start).end {
                    start += 1;
                }
            }
            if start >= end {
                continue;
            }
            if line_comments {
                // Include an earlier opening fence, and reset it across gaps between paragraphs.
                for line in scanned..start {
                    comments.line(syn, line);
                }
            }
            let mut current = FillLine::Separator;
            let mut run_start = start;
            for line in start..end {
                let (kind, item) = if line_comments {
                    comments.line(syn, line)
                } else {
                    (FillLine::Text, false)
                };
                if kind != current || item {
                    if run_start < line && (selected.is_some() || line > cursor) {
                        plan_run(&mut plan, text, current, run_start..line, bounds);
                        if selected.is_none() {
                            return plan;
                        }
                    }
                    run_start = line;
                    current = kind;
                }
            }
            plan_run(&mut plan, text, current, run_start..end, bounds);
            scanned = end;
        }
        plan
    })
}

fn fill_paragraph(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let width = opt(ed, FILL_COLUMN, inv.buffer, inv.view)
        .value()
        .map_or(usize::MAX, |&w| w as usize);
    let eol = line_break(ed, inv.buffer);
    ed.flush(inv.buffer);
    let region = ed.views.get(inv.view).is_some_and(|v| v.sels.region.is_active());
    let mode = fill_mode(ed, inv, region);
    // A prefix argument requests full justification. Without a fill column nothing stretches.
    let justify = inv.prefix.is_given() && width != usize::MAX;
    let width = (width, opt(ed, ned_core::option::TAB_WIDTH, inv.buffer, inv.view));
    // Only the leftmost filled run can reach an earlier selection. A replacement
    // maps both ends inside that run to its start, losing their original words.
    let before = ed.views[inv.view].sels.clone();
    let mut shared: Option<(usize, Filled)> = None;
    run_each(cx, inv, |s| {
        let sel = s.selection();
        let (mut head, mut mark) = (sel.head, sel.mark);
        if let Some((owner, filled)) = &shared
            && Some(*owner) == s.last_edit_index()
        {
            let original = before.as_slice()[s.index()];
            let inside = |p: Pos| (filled.range.start..=filled.range.end).contains(&p);
            if let Some(m) = original.mark.filter(|&m| inside(m)) {
                mark = Some(filled.follow(m));
            }
            if inside(original.head) {
                head = filled.follow(original.head);
                if !region || original.mark.is_none_or(inside) {
                    s.set_head(head);
                    s.set_mark(mark);
                    return Ok(());
                }
            }
        }
        // Plan from the mapped selection, which stops before the shared run.
        // Its other endpoint may still select several earlier paragraphs.
        let fills: Vec<Filled> = {
            let Some(syntax) = text_syntax(s) else {
                return Ok(());
            };
            let text = &syntax.text;
            fill_plan(&syntax, &sel, region, &mode)
                .into_iter()
                .filter_map(|plan| match plan {
                    FillPlan::Text(range) => fill_text_lines(text, range, width, eol, justify, &mode),
                    FillPlan::Comment { range, prefix_start } => {
                        fill_comment_lines(text, range, prefix_start, width, eol, justify)
                    }
                })
                .collect()
        };
        for filled in fills.iter().rev() {
            s.replace(filled.range.clone(), &filled.text)
                .map_err(edit_error)?;
            head = filled.follow(head);
            mark = mark.map(|m| filled.follow(m));
        }
        s.set_head(head);
        s.set_mark(mark);
        if let Some(first) = fills.into_iter().next() {
            shared = Some((s.index(), first));
        }
        Ok(())
    })
}

type LineCommand = (&'static str, &'static str, Handler, bool);

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let commands: [LineCommand; 13] = [
        (
            "edit.duplicate",
            "At each cursor, duplicate the current or selected lines N times below and move to the last copy. \
             Cursors on the same line each make their own copies.",
            Handler::Async(duplicate),
            true,
        ),
        (
            "edit.copy_lines_up",
            "Copy the current or selected lines above and keep the cursors on the upper copy.",
            Handler::Async(copy_lines_up),
            true,
        ),
        (
            "edit.copy_lines_down",
            "Copy the current or selected lines below and keep the cursors on the lower copy.",
            Handler::Async(copy_lines_down),
            true,
        ),
        (
            "edit.swap_lines_up",
            "Swap each block of selected lines with the line above, preserving the final line ending.",
            Handler::Async(swap_lines_up),
            true,
        ),
        (
            "edit.swap_lines_down",
            "Swap each block of selected lines with the line below, preserving the final line ending.",
            Handler::Async(swap_lines_down),
            true,
        ),
        (
            "edit.delete_lines",
            "Delete the current or selected lines, leaving the clipboard alone.",
            Handler::Async(delete_lines),
            false,
        ),
        (
            "edit.move_lines_up",
            "Move each block of current or selected lines up N lines, keeping cursor columns and selections. \
             Adjacent lines move together. Blocks stop at the buffer edge or another block. \
             A negative count reverses direction.",
            Handler::Async(move_lines_up),
            true,
        ),
        (
            "edit.move_lines_down",
            "Move each block of current or selected lines down N lines, keeping cursor columns and selections. \
             Adjacent lines move together. Blocks stop at the buffer edge or another block. \
             A negative count reverses direction.",
            Handler::Async(move_lines_down),
            true,
        ),
        (
            "edit.join_previous",
            "Join the cursor's line to the one above (\\[prefix.universal]: the line below to it; a region: all its lines).",
            Handler::Sync(join_previous),
            false,
        ),
        (
            "edit.join_next",
            "Join the line below to the cursor's line.",
            Handler::Sync(join_next),
            false,
        ),
        (
            "edit.fill_paragraph",
            "Fill the paragraph at every cursor (the region's paragraphs; in code, the comment) to \
             `ui.fill_column`. A region in code fills the code it selects too.",
            Handler::Sync(fill_paragraph),
            false,
        ),
        (
            "edit.sort_lines",
            "Sort the lines the region touches, else the buffer's, in byte order.",
            Handler::Sync(sort),
            true,
        ),
        (
            "edit.sort_lines_unique",
            "Sort the lines the region touches, else the buffer's, and delete the duplicates.",
            Handler::Sync(sort_unique),
            true,
        ),
    ];
    for (name, doc, handler, keeps_region) in commands {
        let keep = if keeps_region {
            CmdFlags::KEEP_SELECTION
        } else {
            CmdFlags::empty()
        };
        let def = CommandDef::anywhere(name, doc, handler).with_flags(keep | CmdFlags::REQUIRES_WRITABLE);
        reg.command(per_selection(def))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_fill_keeps_consecutive_references_with_their_word() {
        let text = Text::from("Keep these ;1 ;2\n\n; Please enter the commit message for your changes.");
        let mode = FillMode::Git(ned_core::edit_session::git_comment_prefix(&text));
        let fill = |mode| {
            fill_text_lines(&text, text.line_range(0), (11, 4), "\n", false, mode)
                .unwrap()
                .text
        };
        assert_eq!(fill(&mode), "Keep\nthese ;1 ;2");
        assert_eq!(fill(&FillMode::Text), "Keep these\n;1 ;2");
    }

    #[test]
    fn duplicating_one_line_at_several_cursors_has_one_budget() {
        let line = "x".repeat(65535) + "\n";
        let text = Text::from(line.as_str());
        let mut sels = SelectionSet::new(0);
        let count = ned_core::edit::MAX_REPEATED / line.len();
        sels.extend((1..count).map(Selection::at));
        assert!(check_duplicates(&text, &sels, 1, "\n").is_ok());
        sels.add(Selection::at(count));
        assert!(check_duplicates(&text, &sels, 1, "\n").is_err());
    }

    #[test]
    fn sorting_a_crlf_text_keeps_every_line_break_whole() {
        let crlf = "\r\n";
        assert_eq!(
            sorted_lines("pear\r\napple\r\nfig", false, crlf),
            "apple\r\nfig\r\npear"
        );
        assert_eq!(sorted_lines("a\r\nb\r\na", true, crlf), "a\r\nb");
        // A stray `\r` in a LF buffer is text, kept as it is.
        assert_eq!(sorted_lines("b\r\na", false, "\n"), "a\nb\r");
    }

    #[test]
    fn line_edits_keep_crlf_and_map_disjoint_cursors_through_the_same_change() {
        let text = Text::from("éx\r\nbb\r\nz");
        let mut sels = ned_text::SelectionSet::new(2);
        sels.add(Selection::at(3));
        sels.add(Selection::at(9));
        let cases = [
            (LineEdit::CopyDown, "éx\r\néx\r\nbb\r\nz\r\nz", [7, 8, 17]),
            (LineEdit::SwapUp, "éx\r\nz\r\nbb", [2, 3, 5]),
            (LineEdit::SwapDown, "bb\r\néx\r\nz", [6, 7, 9]),
            (LineEdit::Delete, "bb", [1, 2, 0]),
        ];
        for (action, expected, heads) in cases {
            let (change, after) = edit_blocks(&text, Version::ZERO, sels.snapshot(), action, "\r\n");
            assert_eq!(change.result.slice(0..change.result.len()).to_string(), expected);
            assert_eq!(after.sels.iter().map(|s| s.head).collect::<Vec<_>>(), heads);
        }
    }

    #[test]
    fn inactive_marks_follow_lines_moved_by_other_cursors() {
        let text = Text::from("aa\nbb\ncc\ndd");
        let sel = |head, mark| Selection {
            head,
            mark: Some(mark),
            goal: None,
        };
        let mut sels = SelectionSet::new(0);
        sels.set(0, sel(0, 7));
        sels.add(sel(6, 1));
        let (change, after) = edit_blocks(&text, Version::ZERO, sels.snapshot(), LineEdit::Move(1), "\n");
        assert_eq!(
            change.result.slice(0..change.result.len()).to_string(),
            "bb\naa\ndd\ncc\n"
        );
        assert_eq!(&*after.sels, &[sel(3, 10), sel(9, 4)]);
    }

    #[test]
    fn moving_past_the_edge_never_terminates_a_line() {
        for original in ["", "abc"] {
            for step in [-1, 1] {
                assert!(moved_lines(&Text::from(original), &(0..1), step, "\n").is_none());
            }
        }
    }

    #[test]
    fn the_empty_last_line_moves_up_without_losing_the_final_break() {
        let text = Text::from("aa\nbb\n");
        let moved = moved_lines(&text, &(2..3), -1, "\n").expect("a move");
        assert_eq!((moved.replaced(), moved.text(&text).as_str()), (3..6, "\nbb\n"));
        assert_eq!(moved.follow(6), 3, "the cursor goes with the empty line");
    }
}
