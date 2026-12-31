// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Count on the CPU pool over a text snapshot so large buffers leave the core responsive.

use futures_util::future::LocalBoxFuture;
use ned_base::{CancelToken, Cancelled, Pos, Prio};
use ned_core::command::{Args, CmdError, CmdResult, CommandDef, Handler, Invocation, Prefix};
use ned_core::cx::AsyncCx;
use ned_core::registry::{RegisterError, Registrar};
use ned_lang::syntax::CharCursor;

use crate::motion::TextSyntax;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    lines: usize,
    sentences: usize,
    words: usize,
    chars: usize,
}

const ENDS: [char; 5] = ['.', '?', '!', '…', '‽'];

const CLOSERS: [char; 9] = [']', '"', '\'', '”', '’', ')', '}', '»', '›'];

const ENDS_WITHOUT_SPACE: [char; 4] = ['。', '．', '？', '！'];

const AFTER: [char; 5] = [' ', '\u{a0}', '\t', '\r', '\n'];

const BLANKS: [char; 4] = [' ', '\t', '\r', '\n'];

fn counts(syntax: &TextSyntax, cancel: &CancelToken) -> Result<Counts, Cancelled> {
    let text = syntax.text.slice(0..syntax.text.len()).to_cow();
    let breaks = text.matches('\n').count();
    Ok(Counts {
        lines: breaks + usize::from(!text.is_empty() && !text.ends_with('\n')),
        sentences: sentences(syntax, &text, cancel)?,
        words: syntax.with(|syn| -> Result<usize, Cancelled> {
            let (mut at, mut words) = (0, 0);
            while let Some(next) = syn.scan_words(at, 1) {
                cancel.check()?;
                (at, words) = (next, words + 1);
            }
            Ok(words)
        })?,
        chars: text.chars().count(),
    })
}

/// Trailing spaces and a paragraph break can each take a separate step.
fn sentences(syntax: &TextSyntax, text: &str, cancel: &CancelToken) -> Result<usize, Cancelled> {
    if text.is_empty() {
        return Ok(0);
    }
    let (mut at, mut sentences) = (0, 0);
    // Cache the paragraph boundary to avoid rescanning it for every sentence.
    let mut par_end = 0;
    loop {
        cancel.check()?;
        if at >= par_end {
            match end_of_paragraph_text(syntax, at) {
                Some(end) => par_end = end,
                None => break,
            }
        }
        let next = forward_sentence(text, par_end, at);
        if next == at {
            break;
        }
        if !text[at..next].trim_start_matches(AFTER).is_empty() {
            sentences += 1;
        }
        at = next;
    }
    Ok(sentences)
}

fn forward_sentence(text: &str, par_end: Pos, from: Pos) -> Pos {
    match sentence_end(&text[..par_end], from) {
        Some(end) => text[..end].trim_end_matches(BLANKS).len(),
        None => par_end,
    }
}

fn end_of_paragraph_text(syntax: &TextSyntax, mut from: Pos) -> Option<Pos> {
    let chars = CharCursor::new(&syntax.text);
    loop {
        let mut at = syntax.forward_paragraph(from, 1);
        if chars.before(at) == Some('\n') {
            at = chars.prev(at);
        }
        if at > from {
            return Some(at);
        }
        at = chars.at_and_next(at)?.1;
        if at == chars.len() {
            return Some(at);
        }
        from = at;
    }
}

/// The first sentence end at or after `from`, including trailing blanks. `text` ends at a line boundary.
fn sentence_end(text: &str, from: Pos) -> Option<Pos> {
    text[from..].char_indices().find_map(|(i, c)| {
        let rest = &text[from + i + c.len_utf8()..];
        let after = if ENDS.contains(&c) {
            let closed = rest.trim_start_matches(CLOSERS);
            let mut next = closed.chars();
            let blank = |c: char| c == ' ' || c == '\u{a0}';
            // A single space counts only at line end. Within a line require a tab or two spaces.
            let taken = match (next.next(), next.next()) {
                (None | Some('\n'), _) | (Some('\r'), Some('\n')) => 0,
                (Some(c), None | Some('\n')) if blank(c) => c.len_utf8(),
                (Some(c), Some('\r')) if blank(c) && next.as_str().starts_with('\n') => c.len_utf8(),
                (Some('\t'), _) => 1,
                (Some(c), Some(d)) if blank(c) && blank(d) => c.len_utf8() + d.len_utf8(),
                _ => return None,
            };
            &closed[taken..]
        } else if ENDS_WITHOUT_SPACE.contains(&c) {
            rest.trim_start_matches(ENDS_WITHOUT_SPACE)
        } else {
            return None;
        };
        Some(text.len() - after.trim_start_matches(AFTER).len())
    })
}

fn report(what: &str, counts: Counts) -> String {
    let n = |n: usize, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    format!(
        "{what} has {}, {}, {}, and {}",
        n(counts.lines, "line"),
        n(counts.sentences, "sentence"),
        n(counts.words, "word"),
        n(counts.chars, "character")
    )
}

fn count_words(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (whole, regions) = core.update(|cx| {
            let ed = cx.editor();
            crate::stale::check_view(ed, &inv)?;
            ed.flush(inv.buffer);
            let selected = inv.prefix == Prefix::None
                && (crate::mark::has_active_region(ed, inv.view) || ed.views[inv.view].sels.rect);
            let regions = selected
                .then(|| crate::tabify::region_plan(ed, &inv))
                .transpose()?;
            let whole = TextSyntax::of(ed, inv.buffer).ok_or_else(ned_core::edit::prepared::changed)?;
            Ok::<_, CmdError>((whole, regions))
        })??;
        let what = if regions.is_some() { "Region" } else { "Buffer" };
        let counted = core
            .services()
            .cpu
            .run(Prio::Interactive, inv.cancel.clone(), move |cancel| {
                if let Some((sels, _, tab)) = regions {
                    let mut total = Counts::default();
                    for range in crate::tabify::regions_or_buffer(&sels, &whole.text, tab, cancel) {
                        let row = counts(&whole.narrowed(range), cancel)?;
                        total.lines += row.lines;
                        total.sentences += row.sentences;
                        total.words += row.words;
                        total.chars += row.chars;
                    }
                    cancel.check()?;
                    return Ok(total);
                }
                counts(&whole, cancel)
            })
            .await??;
        core.update(|cx| cx.editor().message(report(what, counted)))?;
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "edit.count_words",
            "Say how many lines, sentences, words and characters the region has, else the buffer.",
            Handler::Async(count_words),
        )
        .on_text(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentence_boundaries_match_across_line_endings() {
        for (text, expected) in [
            ("Eins.\nZwei.", 2),
            ("Eins.\r\nZwei.", 2),
            ("Eins. \r\nZwei.\r\n", 2),
            ("Eins. \r\n\r\nZwei. \r\n", 2),
            ("Eins. \r\n", 1),
            ("Eins. \n", 1),
            ("Eins \r\n", 1),
            (" \r\n", 0),
        ] {
            let syntax = TextSyntax::plain(text);
            assert_eq!(
                sentences(&syntax, text, &CancelToken::never()),
                Ok(expected),
                "{text:?}"
            );
        }
    }
}
