// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Outside prompts, a cluster deletion past an edge deletes nothing. Inside a prompt,
//! clip silently to the available input so the label stays intact.

use std::ops::Range;

use futures_util::future::LocalBoxFuture;
use ned_base::case::{downcase, is_upper};
use ned_base::{BufferId, Pos, ViewId};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, DelSel, Handler, Invocation,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::prompt::buffer::{in_secret, input_start};
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::{ops, run_each};
use ned_lang::syntax::CharCursor;
use ned_text::{ChangeSet, Text};

use crate::insert::{edit_error, repeated};
use crate::motion::{BEGINNING, END, TextSyntax, clusters, per_selection, text_of};
use crate::words::{self, Kind, WordScan};

pub(crate) fn blanks_before(text: &Text, head: Pos) -> Pos {
    let chars = CharCursor::new(text);
    chars.skip_blanks_back(head, chars.line_start(head))
}

pub(crate) fn blanks_after(text: &Text, head: Pos) -> Pos {
    CharCursor::new(text).skip_blanks(head)
}

fn whitespace_around(text: &Text, head: Pos, lines: bool) -> Range<Pos> {
    if !lines {
        return blanks_before(text, head)..blanks_after(text, head);
    }
    let chars = CharCursor::new(text);
    let mut start = head;
    while matches!(chars.before(start), Some(' ' | '\t' | '\n' | '\r')) {
        start = chars.prev(start);
    }
    let mut end = head;
    while matches!(chars.at(end), Some(' ' | '\t' | '\n' | '\r')) {
        end = chars.next(end);
    }
    start..end
}

/// Carry the partial range so a prompt can still delete it.
#[derive(Clone, Debug)]
pub(crate) struct Edge {
    reached: Range<Pos>,
    report: &'static str,
}

impl Edge {
    pub(crate) fn at(head: Pos, report: &'static str) -> Self {
        Self {
            reached: head..head,
            report,
        }
    }
}

impl From<Edge> for CmdError {
    fn from(edge: Edge) -> Self {
        CmdError::user(edge.report)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Floor(Option<Pos>);

impl Floor {
    pub(crate) fn of(ed: &Editor, view: ViewId) -> Self {
        Self(input_start(ed, view))
    }

    pub(crate) fn holds(self, at: Pos) -> bool {
        self.0.is_none_or(|floor| at >= floor)
    }

    pub(crate) fn raise(self, at: Pos) -> Pos {
        self.0.map_or(at, |floor| at.max(floor))
    }

    pub(crate) fn within(self, range: Range<Pos>) -> Range<Pos> {
        self.raise(range.start)..self.raise(range.end)
    }

    /// In a prompt, the part of `range` in the input, or `None` when that part is empty.
    /// Outside a prompt, the full range, even when empty.
    pub(crate) fn cut(self, range: Range<Pos>) -> Option<Range<Pos>> {
        let range = self.within(range);
        (self.0.is_none() || !range.is_empty()).then_some(range)
    }

    pub(crate) fn bound(self, found: Result<Range<Pos>, Edge>) -> Result<Option<Range<Pos>>, CmdError> {
        match found {
            Ok(range) => Ok(self.cut(range)),
            Err(edge) if self.0.is_some() => Ok(self.cut(edge.reached)),
            Err(edge) => Err(edge.into()),
        }
    }
}

/// From inside a CRLF either deletion direction takes the entire break.
pub(crate) fn deletion_head(text: &Text, head: Pos, n: i64) -> Pos {
    let start = CharCursor::new(text).snap(head);
    if n < 0 && start < head { head + 1 } else { start }
}

fn cluster_range(text: &Text, head: Pos, n: i64) -> Result<Range<Pos>, Edge> {
    let head = deletion_head(text, head, n);
    let (to, all) = clusters(text, head, n, 0);
    let reached = head.min(to)..head.max(to);
    if all {
        return Ok(reached);
    }
    Err(Edge {
        reached,
        report: if n > 0 { END } else { BEGINNING },
    })
}

fn delete_clusters(cx: &mut Cx<'_>, inv: &Invocation, n: i64, kill: bool) -> CmdResult {
    if kill {
        let floor = Floor::of(cx.editor(), inv.view);
        return crate::kill::kill_from_point(cx, inv, n < 0, |ed, b, head| {
            let Some(buf) = ed.buffers.get(b) else {
                return Ok(None);
            };
            Ok(floor
                .bound(cluster_range(buf.text(), head, n))?
                .filter(|r| !r.is_empty()))
        });
    }
    // A cursor inside a grapheme can be swallowed by the next cursor's
    // backspace. Rescanning from there would delete the preceding grapheme.
    delete_original_ranges(cx, inv, |syntax, head| cluster_range(&syntax.text, head, n))
}

fn delete_char(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    delete_clusters(cx, inv, inv.prefix.numeric(), inv.prefix.is_given())
}

pub(crate) fn delete_backward_char(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    delete_clusters(
        cx,
        inv,
        inv.prefix.numeric().saturating_neg(),
        inv.prefix.is_given(),
    )
}

fn delete_backward_dwim(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    delete_clusters(cx, inv, -1, false)
}

fn delete_forward_dwim(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    delete_clusters(cx, inv, 1, false)
}

pub(crate) fn merged_ranges(mut ranges: Vec<Range<Pos>>) -> Vec<Range<Pos>> {
    ranges.sort_by_key(|r| r.start);
    let mut out: Vec<Range<Pos>> = Vec::with_capacity(ranges.len());
    for r in ranges {
        match out.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

/// Resolve targets before deleting any text. Joining two words or exposing
/// a matching delimiter must not change the next cursor's target.
pub(crate) fn delete_original_ranges(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    target: impl Fn(&TextSyntax, Pos) -> Result<Range<Pos>, Edge>,
) -> CmdResult {
    let ed = cx.editor();
    let b = ned_core::view::flushed_buffer_of(ed, inv.view)?;
    let floor = Floor::of(ed, inv.view);
    let sels = &ed.views[inv.view].sels;
    // Rectangle rows acquire their cursor indices and padding inside run_each.
    if sels.len() == 1 || (sels.rect && sels.region.is_active()) {
        return run_each(cx, inv, |s| {
            let Some(syntax) = crate::motion::text_syntax(s) else {
                return Ok(());
            };
            let Some(range) = floor.bound(target(&syntax, s.selection().head))? else {
                return Ok(());
            };
            drop(syntax);
            s.replace(range, "").map_err(edit_error)
        });
    }

    let syntax = TextSyntax::of(ed, b).ok_or_else(ned_core::edit::prepared::changed)?;
    let total = sels.len();
    let guarded = ed.buffers.get(b).is_some_and(|buf| buf.spans().has_guards());
    let mut ranges = Vec::with_capacity(total);
    let mut refused = None;
    for i in 0..total {
        inv.cancel.check()?;
        let sels = &ed.views[inv.view].sels;
        let sel = &sels.as_slice()[i];
        let original = ops::active_region(sels, sel).map_or_else(|| target(&syntax, sel.head), Ok);
        let range = match floor.bound(original) {
            Ok(Some(range)) => range,
            Ok(None) => sel.head..sel.head,
            Err(err) => {
                refused = Some(err);
                continue;
            }
        };
        // Check the entire original target. An inner selection can be writable
        // even when the word containing it crosses protected text.
        if guarded
            && !range.is_empty()
            && let Err(err) = ned_core::edit::readonly::user_range(ed, b, &range)
        {
            refused = Some(edit_error(err));
            continue;
        }
        ranges.push(range);
    }
    if let Some(err) = refused {
        let failed = total - ranges.len();
        let message = format!("{failed} of {total} cursors failed: {err}");
        if failed == total {
            return Err(CmdError::user(message));
        }
        ed.message(message);
    }
    let mut edits = ChangeSet::builder(syntax.text.len());
    drop(syntax);
    // A word can contain another cursor's entire selection. Delete their
    // union in one transaction, including the tail past that selection.
    for range in merged_ranges(ranges) {
        edits.delete(range);
    }
    let edits = edits.build();
    cx.edit(b)
        .and_then(|mut tx| tx.apply_user_changes(&edits))
        .map_err(edit_error)
}

/// Forward deletion on spaces or tabs stops after the blanks. At a line boundary it
/// can take the line break.
fn delete_word(cx: &mut Cx<'_>, inv: &Invocation, direction: i64) -> CmdResult {
    delete_original_ranges(cx, inv, |syntax, head| {
        let head = deletion_head(&syntax.text, head, direction);
        let chars = CharCursor::new(&syntax.text);
        let line = syntax.text.line_range(syntax.text.line_of(head));
        let to = if direction < 0 && head == line.start {
            crate::motion::prev_cluster(&chars, head)
        } else if direction > 0 && head == line.end {
            crate::motion::next_cluster(&chars, head)
        } else if direction > 0 && matches!(chars.at(head), Some(' ' | '\t')) {
            chars.skip_blanks(head)
        } else {
            WordScan::new(syntax, Kind::Word).seek_within(
                head,
                direction,
                words::Edge::along(direction),
                line,
            )
        };
        Ok(to.min(head)..to.max(head))
    })
}

fn delete_word_backward(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    delete_word(cx, inv, -1)
}

fn delete_word_forward(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    delete_word(cx, inv, 1)
}

fn delete_horizontal_space(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let backward_only = inv.prefix.is_given();
    let floor = Floor::of(cx.editor(), inv.view);
    run_each(cx, inv, |s| {
        let blanks = {
            let Some(text) = text_of(s) else {
                return Ok(());
            };
            let head = CharCursor::new(&text).snap(s.selection().head);
            let end = if backward_only {
                head
            } else {
                blanks_after(&text, head)
            };
            floor.cut(blanks_before(&text, head)..end)
        };
        match blanks {
            Some(blanks) => s.delete(blanks).map(drop).map_err(edit_error),
            None => Ok(()),
        }
    })
}

/// One cursor's whitespace before `edit.cycle_spacing` touched it, so the third press can put it back.
#[derive(Debug)]
struct Original {
    text: String,
    /// The cursor's byte offset within the whitespace.
    head: usize,
}

#[derive(Debug, Default)]
struct Spacing {
    at: (BufferId, u64, u64, u64),
    step: u8,
    /// A failed cursor keeps an empty slot. Merged cursors share a slot.
    originals: Vec<Option<Original>>,
}

/// Between keys a hook can move the cursors, switch files or edit a gap.
/// The text stamp already reflects changes before the transaction commits.
fn spacing_at(ed: &Editor, view: ViewId) -> Option<(BufferId, u64, u64, u64)> {
    let v = ed.views.get(view)?;
    let text = ed.buffers.get(v.buffer)?.text();
    Some((v.buffer, text.stamp(), v.sels.generation(), v.sels.writes()))
}

/// Recompute whitespace around each cursor on every step because other edits can shift it.
fn cycle_spacing(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let n = inv.prefix.numeric();
    let ed = cx.editor();
    ned_core::view::flushed_buffer_of(ed, inv.view)?;
    let floor = Floor::of(ed, inv.view);
    let mut state = ed
        .ext
        .remove::<Spacing>()
        .filter(|s| inv.last == Some(inv.command) && Some(s.at) == spacing_at(ed, inv.view))
        .unwrap_or_default();
    let step = state.step;
    let count = ed.views[inv.view].sels.len();
    let spaces = if step == 0 {
        repeated(
            " ",
            usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX),
            count,
        )?
    } else {
        String::new()
    };
    let mut previous = None;
    let result = run_each(cx, inv, |s| {
        let Some(text) = text_of(s) else {
            return Ok(());
        };
        let head = floor.raise(CharCursor::new(&text).snap(s.selection().head));
        // A rejected replacement leaves both cursors in place. Merge their
        // slots only when the later cursor actually replaced the shared run.
        if let Some(i) = s.last_edit_index()
            && previous == Some((i, head))
        {
            s.set_head(head + spaces.len());
            return Ok(());
        }
        if step == 0 {
            // Reserve the slot before editing, but only save a restorable gap on success.
            let index = state.originals.len();
            state.originals.push(None);
            let range = floor.within(whitespace_around(&text, head, n < 0));
            let start = range.start;
            let original = Original {
                text: text.slice(range.clone()).to_string(),
                head: head - start,
            };
            s.replace(range, &spaces).map_err(edit_error)?;
            state.originals[index] = Some(original);
            previous = Some((s.index(), start));
            s.set_head(start + spaces.len());
        } else {
            let Some(slot) = state.originals.get_mut(s.index()) else {
                return Ok(());
            };
            let Some(original) = slot.take() else {
                return Ok(());
            };
            let blanks = floor.within(blanks_before(&text, head)..blanks_after(&text, head));
            let start = blanks.start;
            if step == 1 {
                s.replace(blanks, "").map_err(edit_error)?;
                s.set_head(start);
                *slot = Some(original);
            } else {
                s.replace(blanks, &original.text).map_err(edit_error)?;
                s.set_head(start + original.head);
            }
        }
        Ok(())
    });
    if step == 0 {
        // The visit collected slots from the last cursor to the first.
        state.originals.reverse();
    }
    result?;
    if step < 2
        && let Some(at) = spacing_at(cx.editor(), inv.view)
    {
        state.step += 1;
        state.at = at;
        cx.editor().ext.insert(state);
    }
    Ok(())
}

/// Return the far edge of the match in the search direction. Uppercase forces exact case.
pub(crate) fn zap_end(text: &Text, head: Pos, c: char, n: i64) -> Option<Pos> {
    let chars = CharCursor::new(text);
    let exact = is_upper(c);
    let same = |x: char| x == c || (!exact && downcase(x) == downcase(c));
    let mut at = head;
    let mut left = n.unsigned_abs();
    while left > 0 {
        if n > 0 {
            let found = chars.at(at)?;
            at = chars.next(at);
            if same(found) {
                left -= 1;
            }
        } else {
            let found = chars.before(at)?;
            at = chars.prev(at);
            if same(found) {
                left -= 1;
            }
        }
    }
    Some(at)
}

fn zap_to_char(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        // Asked first: the prompt can be gone once the character is read.
        let secret = core.read(|r| in_secret(r.editor(), &inv))?;
        let c = if let Some(ArgValue::Char(c)) = args.get(0) {
            *c
        } else {
            let answer = ask(&core, Asker::of(&inv), &ArgSpec::Char, Some("Zap to char: ")).await?;
            let ArgValue::Char(c) = answer else {
                return Err(CmdError::user("No character"));
            };
            if !secret {
                crate::insert::remember_char(&core, &inv, c)?;
            }
            c
        };
        let n = inv.prefix.numeric();
        core.update(|cx| {
            let floor = Floor::of(cx.editor(), inv.view);
            crate::kill::kill_from_point(cx, &inv, n < 0, |ed, b, head| {
                let Some(buf) = ed.buffers.get(b) else {
                    return Ok(None);
                };
                let head = floor.raise(deletion_head(buf.text(), head, n));
                let end = zap_end(buf.text(), head, c, n)
                    .filter(|&end| floor.holds(end))
                    .ok_or_else(|| {
                        // `Messages` keeps it, and no key of a secret belongs there.
                        CmdError::user(if secret {
                            "Search failed".to_owned()
                        } else {
                            format!("Search failed: \"{c}\"")
                        })
                    })?;
                Ok(floor.cut(head.min(end)..head.max(end)))
            })
        })?
    })
}

type Deletion = (&'static str, &'static str, Handler, CmdFlags, Option<DelSel>);

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [Deletion; 9] = [
        (
            "edit.delete_char",
            "Delete the selection or the character after every cursor. With a prefix, kill N characters.",
            Handler::Sync(delete_char),
            CmdFlags::AMALGAMATE,
            Some(DelSel::Supersede),
        ),
        (
            "edit.delete_backward_char",
            "Delete the selection or the character before every cursor. With a prefix, kill N characters.",
            Handler::Sync(delete_backward_char),
            CmdFlags::AMALGAMATE,
            Some(DelSel::Supersede),
        ),
        (
            "edit.delete_backward_dwim",
            "Delete the selection or one grapheme before each cursor, leaving the clipboard alone.",
            Handler::Sync(delete_backward_dwim),
            CmdFlags::AMALGAMATE,
            Some(DelSel::Supersede),
        ),
        (
            "edit.delete_forward_dwim",
            "Delete the selection or one grapheme after each cursor, leaving the clipboard alone.",
            Handler::Sync(delete_forward_dwim),
            CmdFlags::AMALGAMATE,
            Some(DelSel::Supersede),
        ),
        (
            "edit.delete_word_backward",
            "Delete the selection or the word before each cursor, leaving the clipboard alone.",
            Handler::Sync(delete_word_backward),
            CmdFlags::empty(),
            Some(DelSel::Supersede),
        ),
        (
            "edit.delete_word_forward",
            "Delete the selection or the word after each cursor, leaving the clipboard alone.",
            Handler::Sync(delete_word_forward),
            CmdFlags::empty(),
            Some(DelSel::Supersede),
        ),
        (
            "edit.delete_horizontal_space",
            "Delete the spaces and tabs around every cursor (with a prefix, only those before it).",
            Handler::Sync(delete_horizontal_space),
            CmdFlags::empty(),
            None,
        ),
        (
            "edit.cycle_spacing",
            "Leave one space around every cursor (N with a count), then none, then the original.",
            Handler::Sync(cycle_spacing),
            CmdFlags::empty(),
            None,
        ),
        (
            "edit.zap_to_char",
            "Kill from every cursor up to and including the Nth occurrence of a character.",
            Handler::Async(zap_to_char),
            CmdFlags::KILL,
            None,
        ),
    ];
    for (name, doc, handler, flags, delsel) in commands {
        let def = CommandDef::anywhere(name, doc, handler).with_flags(flags | CmdFlags::REQUIRES_WRITABLE);
        reg.command(per_selection(CommandDef { delsel, ..def }))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_cuts_deletions_to_its_input_and_quiets_its_edges() {
        let prompt = Floor(Some(4));
        assert_eq!(prompt.cut(2..6), Some(4..6), "the label stays");
        assert_eq!(prompt.cut(1..4), None, "nothing of the input");
        assert_eq!(prompt.within(1..3), 4..4);
        assert!(
            matches!(prompt.bound(Err(Edge::at(6, END))), Ok(None)),
            "the input's end"
        );
        let past = Edge {
            reached: 0..6,
            report: BEGINNING,
        };
        assert_eq!(
            prompt.bound(Err(past)).ok(),
            Some(Some(4..6)),
            "a count past the label"
        );
        assert!(!prompt.holds(3) && prompt.holds(4));
        assert_eq!(prompt.raise(0), 4);
        let buffer = Floor(None);
        assert_eq!(buffer.cut(2..2), Some(2..2), "an empty kill still kills");
        assert!(
            buffer.bound(Err(Edge::at(0, BEGINNING))).is_err(),
            "elsewhere the edge reports"
        );
    }
}
