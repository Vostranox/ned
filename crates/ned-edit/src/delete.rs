// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Outside prompts, a cluster deletion past an edge deletes nothing. Inside a prompt,
//! clip silently to the available input so the label stays intact.

use std::ops::Range;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::case::{downcase, is_upper};
use ned_base::{Pos, ViewId};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, DelSel, Handler, Invocation,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::kill::kill_each;
use ned_core::prompt::buffer::{in_secret, input_start};
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::{SelCx, run_each};
use ned_lang::syntax::CharCursor;
use ned_text::Text;

use crate::insert::{edit_error, repeated};
use crate::motion::{BEGINNING, END, clusters, per_selection, text_of};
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

fn cluster_range(text: &Text, head: Pos, n: i64) -> Result<Range<Pos>, Edge> {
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

fn clusters_at(s: &mut SelCx<'_, '_>, floor: Floor, n: i64) -> Result<Option<Range<Pos>>, CmdError> {
    let Some(text) = text_of(s) else {
        return Ok(None);
    };
    floor.bound(cluster_range(&text, s.selection().head, n))
}

fn delete_clusters(cx: &mut Cx<'_>, inv: &Invocation, n: i64, kill: bool) -> CmdResult {
    let floor = Floor::of(cx.editor(), inv.view);
    if kill {
        return kill_each(cx, inv, n < 0, |s| {
            Ok(clusters_at(s, floor, n)?.filter(|r| !r.is_empty()))
        });
    }
    run_each(cx, inv, |s| match clusters_at(s, floor, n)? {
        Some(range) => s.delete(range).map(drop).map_err(edit_error),
        None => Ok(()),
    })
}

fn delete_char(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    delete_clusters(cx, inv, inv.prefix.numeric(), inv.prefix.is_given())
}

fn delete_backward_char(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    delete_clusters(
        cx,
        inv,
        inv.prefix.numeric().saturating_neg(),
        inv.prefix.is_given(),
    )
}

/// For both DWIM commands, `DelSel::Supersede` handles nonempty regions before the handler runs.
fn delete_backward_dwim(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    delete_clusters(cx, inv, -1, false)
}

fn delete_forward_dwim(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    delete_clusters(cx, inv, 1, false)
}

/// Forward deletion on spaces or tabs stops after the blanks. At a line boundary it
/// can take the line break.
fn delete_word(cx: &mut Cx<'_>, inv: &Invocation, direction: i64) -> CmdResult {
    let floor = Floor::of(cx.editor(), inv.view);
    run_each(cx, inv, |s| {
        let Some(syntax) = crate::motion::text_syntax(s) else {
            return Ok(());
        };
        let head = s.selection().head;
        let chars = CharCursor::new(&syntax.text);
        let line = syntax.text.line_range(syntax.text.line_of(head));
        let to = if direction < 0 && head == line.start {
            crate::motion::prev_cluster(&chars, head)
        } else if direction > 0 && head == line.end {
            crate::motion::next_cluster(&chars, head)
        } else if direction > 0 && matches!(chars.at(head), Some(' ' | '\t')) {
            chars.skip_blanks(head)
        } else {
            WordScan::new(&syntax, Kind::Word).seek_within(
                head,
                direction,
                words::Edge::along(direction),
                line,
            )
        };
        if let Some(range) = floor.cut(to.min(head)..to.max(head)) {
            s.replace(range, "").map_err(edit_error)?;
        }
        Ok(())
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
        let head = s.selection().head;
        let blanks = {
            let Some(text) = text_of(s) else {
                return Ok(());
            };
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
#[derive(Clone, Debug)]
struct Original {
    text: Arc<str>,
    /// The cursor's byte offset within the whitespace.
    head: usize,
}

#[derive(Debug, Default)]
struct Spacing {
    step: u8,
    /// Keep slots in selection order so each cursor restores its own whitespace.
    originals: Vec<Option<Original>>,
}

/// Recompute whitespace around each cursor on every step because other edits can shift it.
fn cycle_spacing(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let n = inv.prefix.numeric();
    let again = inv.last == Some(inv.command);
    let ed = cx.editor();
    let floor = Floor::of(ed, inv.view);
    let mut state = ed.ext.remove::<Spacing>().filter(|_| again).unwrap_or_default();
    let step = if again { (state.step + 1) % 3 } else { 0 };
    let count = ed.views.get(inv.view).map_or(0, |v| v.sels.len());
    if step == 0 {
        state.originals = vec![None; count];
    }
    let spaces: Arc<str> = if step == 0 {
        Arc::from(repeated(
            " ",
            usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX),
            count,
        )?)
    } else {
        Arc::from("")
    };
    let mut previous = None;
    let result = run_each(cx, inv, |s| {
        let Some(slot) = state.originals.get_mut(s.index()) else {
            return Ok(());
        };
        let head = floor.raise(s.selection().head);
        // The later cursor already replaced this run and mapped this head to its start.
        if previous == Some(head) {
            s.set_head(head + spaces.len());
            return Ok(());
        }
        let (range, put, cursor) = {
            let Some(text) = text_of(s) else {
                return Ok(());
            };
            let blanks = floor.within(blanks_before(&text, head)..blanks_after(&text, head));
            match (step, slot.as_ref()) {
                (0, _) => {
                    let range = floor.within(whitespace_around(&text, head, n < 0));
                    previous = Some(range.start);
                    *slot = Some(Original {
                        text: Arc::from(text.slice(range.clone()).to_string()),
                        head: head - range.start,
                    });
                    (range, Arc::clone(&spaces), spaces.len())
                }
                (1, Some(_)) => (blanks, Arc::clone(&spaces), 0),
                (_, Some(original)) => (blanks, Arc::clone(&original.text), original.head),
                (_, None) => return Ok(()),
            }
        };
        s.replace(range.clone(), &put).map_err(edit_error)?;
        s.set_head(range.start + cursor);
        Ok(())
    });
    state.originals.retain(Option::is_some);
    state.step = step;
    cx.editor().ext.insert(state);
    result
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
            kill_each(cx, &inv, n < 0, |s| {
                let Some(text) = text_of(s) else {
                    return Ok(None);
                };
                let head = floor.raise(s.selection().head);
                let end = zap_end(&text, head, c, n)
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
