// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::cmp::Ordering;
use std::ops::Range;

use ned_base::Pos;
use ned_core::command::{Args, CmdError, CmdResult, Invocation};
use ned_core::cx::Cx;
use ned_core::prompt::buffer::input_start;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::ops::{NO_MARK_SET, SuspendedRegion};
use ned_core::select::run_each;
use smallvec::SmallVec;

use crate::insert::edit_error;
use crate::motion::{BEGINNING, END, TextSyntax};

const NOT_TWO: &str = "Don’t have two things to transpose";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unit {
    Char,
    Word,
}

impl Unit {
    fn transpose(
        self,
        syntax: &TextSyntax,
        floor: Pos,
        head: Pos,
        mark: Option<Pos>,
        n: i64,
    ) -> Result<Transpose, &'static str> {
        let end = syntax.text.len();
        match self {
            Unit::Char => {
                // At a line's end step back first, so the two characters before point change places.
                let head = syntax.with(|syn| match syn.char_at(head) {
                    None | Some('\n') if head > floor => {
                        crate::motion::clusters(&syntax.text, head, -1, floor).0
                    }
                    _ => head,
                });
                let chars = |from, n| match crate::motion::clusters(&syntax.text, from, n, floor) {
                    (to, true) => Ok(to),
                    _ => Err(if n > 0 { END } else { BEGINNING }),
                };
                transpose(chars, head, mark, n)
            }
            Unit::Word => transpose(
                |from, n| Ok(syntax.forward_word(from, n).clamp(floor, end)),
                head,
                mark,
                n,
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Things {
    first: Range<Pos>,
    second: Range<Pos>,
}

impl Things {
    fn new(a: (Pos, Pos), b: (Pos, Pos)) -> Result<Things, &'static str> {
        let range = |(x, y): (Pos, Pos)| x.min(y)..x.max(y);
        let (mut first, mut second) = (range(a), range(b));
        if first.start > second.start {
            std::mem::swap(&mut first, &mut second);
        }
        if first.end > second.start {
            return Err(NOT_TWO);
        }
        Ok(Things { first, second })
    }

    /// Where a marker at `p` is after the swap. One in the first thing goes to its start, one in
    /// the second to its end, one between them stays between them.
    fn marker(&self, p: Pos) -> Pos {
        let Things { first, second } = self;
        if p < first.start || p > second.end {
            p
        } else if p < first.end {
            first.start
        } else if p <= second.start {
            p - first.len() + second.len()
        } else {
            second.end
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Transpose {
    things: Things,
    head: Pos,
    mark: Option<Pos>,
}

fn transpose(
    forward: impl Fn(Pos, i64) -> Result<Pos, &'static str>,
    head: Pos,
    mark: Option<Pos>,
    n: i64,
) -> Result<Transpose, &'static str> {
    // The return trip finds the boundary from inside a word.
    let thing = |from: Pos, n: i64| -> Result<(Pos, Pos), &'static str> {
        let there = forward(from, n)?;
        Ok((there, forward(there, n.saturating_neg())?))
    };
    match n.cmp(&0) {
        Ordering::Equal => {
            let at_head = thing(head, 1)?;
            let mark = mark.ok_or(NO_MARK_SET)?;
            let things = Things::new(at_head, thing(mark, 1)?)?;
            // A zero count exchanges point and mark after mapping both through the swap.
            Ok(Transpose {
                head: things.marker(mark),
                mark: Some(things.marker(head)),
                things,
            })
        }
        Ordering::Greater => {
            let before = thing(head, -1)?;
            let after = thing(before.1, n)?;
            let things = Things::new(before, after)?;
            Ok(Transpose {
                head: after.0,
                mark: mark.map(|m| things.marker(m)),
                things,
            })
        }
        Ordering::Less => {
            let before = thing(head, -1)?;
            let after = thing(before.0, n)?;
            let things = Things::new(before, after)?;
            // After the dragged thing, which now starts where the other one did.
            Ok(Transpose {
                head: after.0 + (before.1 - before.0),
                mark: mark.map(|m| things.marker(m)),
                things,
            })
        }
    }
}

fn transposes(cx: &mut Cx<'_>, inv: &Invocation, unit: Unit) -> CmdResult {
    let n = inv.prefix.numeric();
    let ed = cx.editor();
    let b = ned_core::view::flushed_buffer_of(ed, inv.view)?;
    let floor = input_start(ed, inv.view).unwrap_or(0);
    let Some(syntax) = TextSyntax::of(ed, b) else {
        return Ok(());
    };
    // A swap can move an earlier head or change which cursor is at a line end.
    // Resolve both things on the original text. Each swap preserves the byte count.
    let sels = &ed.views[inv.view].sels;
    let mut planned = SmallVec::<[_; 1]>::with_capacity(sels.len());
    for sel in sels.as_slice() {
        inv.cancel.check()?;
        planned.push(unit.transpose(&syntax, floor, sel.head, sel.mark, n));
    }
    let active = if n == 0 {
        None
    } else {
        SuspendedRegion::for_heads(cx, inv)?
    };
    let result = run_each(cx, inv, |s| {
        let Transpose { things, head, mark } = planned[s.index()].clone().map_err(CmdError::user)?;
        if let Some(i) = s.last_edit_index()
            && let Ok(next) = &planned[i]
            && things.second.end > next.things.first.start
        {
            return Err(CmdError::user(ned_core::select::each::OVERLAP));
        }
        // Only a zero count uses the mark as a target. Otherwise it may have
        // followed an already completed swap at another cursor.
        let mark = if n == 0 {
            mark
        } else {
            s.selection().mark.map(|m| things.marker(m))
        };
        let first = syntax.text.slice(things.first.clone()).to_cow();
        let second = syntax.text.slice(things.second.clone()).to_cow();
        // Replace the second range first to preserve the first one's offsets.
        s.replace(things.second, &first).map_err(edit_error)?;
        s.replace(things.first, &second).map_err(edit_error)?;
        s.set_head(head);
        s.set_mark(mark);
        Ok(())
    });
    if result.is_err()
        && let Some(saved) = active
    {
        saved.restore(cx.editor(), inv.view);
    }
    result
}

fn transpose_chars(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    transposes(cx, inv, Unit::Char)
}

fn transpose_words(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    transposes(cx, inv, Unit::Word)
}

const COMMANDS: &[crate::SyncCommand] = &[
    (
        "edit.transpose_chars",
        "Interchange the characters around every cursor, moving after them; a count N drags the \
         character before it past N others.",
        transpose_chars,
    ),
    (
        "edit.transpose_words",
        "Interchange the words around every cursor, moving after them; a count N drags the word \
         before or around it past N others.",
        transpose_words,
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::install_per_selection_edits(reg, COMMANDS)
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    const ORACLE: &str = include_str!("../../../tests/data/oracles/transpose/transpose.json");

    /// The Emacs oracle counts characters. Editor positions count bytes.
    fn byte_of(text: &str, chars: &Value) -> Option<Pos> {
        let n = usize::try_from(chars.as_u64()?).ok()?;
        Some(text.char_indices().nth(n).map_or(text.len(), |(i, _)| i))
    }

    fn swapped(text: &str, things: &Things) -> String {
        let Things { first, second } = things;
        [
            &text[..first.start],
            &text[second.clone()],
            &text[first.end..second.start],
            &text[first.clone()],
            &text[second.end..],
        ]
        .concat()
    }

    #[test]
    fn the_transposes_are_emacs_transposes() {
        let cases: Vec<Value> = serde_json::from_str(ORACLE).expect("the vectors");
        assert_eq!(cases.len(), 71, "every case");
        for case in &cases {
            let name = case["name"].as_str().expect("a name");
            let input = &case["input"];
            if input["read_only"] == true {
                // The scenario checks ned's own read-only message.
                continue;
            }
            let text = input["text"].as_str().expect("a text");
            let unit = match case["command"].as_str() {
                Some("transpose-chars") => Unit::Char,
                _ => Unit::Word,
            };
            let (head, mark) = (byte_of(text, &input["point"]), byte_of(text, &input["mark"]));
            let n = input["prefix"].as_i64().unwrap_or(1);
            let got = unit.transpose(&TextSyntax::plain(text), 0, head.expect("a point"), mark, n);
            // Emacs moves the accent alone. Character motion in ned keeps the cluster intact.
            if name == "chars-combining" {
                let done = got.expect("two graphemes");
                assert_eq!(swapped(text, &done.things), "xe\u{301}");
                assert_eq!(done.head, text.len());
                continue;
            }
            let want = case["text"].as_str().expect("a text");
            if let Some(error) = case["error"].as_str() {
                assert_eq!(got, Err(error), "{name}");
                assert_eq!(want, text, "{name}: Emacs changed nothing either");
                continue;
            }
            let done = got.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(swapped(text, &done.things), want, "{name}");
            assert_eq!(Some(done.head), byte_of(want, &case["point"]), "{name}: point");
            assert_eq!(done.mark, byte_of(want, &case["mark"]), "{name}: mark");
        }
    }

    #[test]
    fn a_prompts_label_is_out_of_reach() {
        let syntax = TextSyntax::plain("Find: ab cd");
        assert_eq!(
            Unit::Char.transpose(&syntax, 6, 6, None, 1),
            Err(BEGINNING),
            "the input's start is the buffer's"
        );
        let done = Unit::Word.transpose(&syntax, 6, 6, None, 1).expect("two words");
        assert_eq!(swapped("Find: ab cd", &done.things), "Find: cd ab");
        assert_eq!(done.head, 11);
        let done = Unit::Word.transpose(&syntax, 6, 11, None, -1).expect("two words");
        assert_eq!(
            swapped("Find: ab cd", &done.things),
            "Find: cd ab",
            "not the label's word"
        );
    }
}
