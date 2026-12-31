// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `wordcount.count`: the buffer's lines, words and characters in the echo area, and the option
//! `wordcount.words_only`, which leaves the lines and characters out.

use ned_core::command::Args;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CmdError, CmdResult, CommandDef, Cx, Handler, Invocation};

ned_core::declare_options! {
    /// Whether `wordcount.count` says only how many words the buffer has.
    pub WORDS_ONLY: bool = "wordcount.words_only", default false, scopes GLOBAL, example true;
}

/// What a text holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Its lines.
    pub lines: usize,
    /// Its words: runs of characters that are not whitespace.
    pub words: usize,
    /// Its characters.
    pub chars: usize,
}

impl Counts {
    /// Adds `chunk`, the text after what was counted; `in_word` says whether that text ended in a word.
    fn add(&mut self, chunk: &str, in_word: &mut bool) {
        for c in chunk.chars() {
            self.chars += 1;
            if c == '\n' {
                self.lines += 1;
            }
            let word = !c.is_whitespace();
            if word && !*in_word {
                self.words += 1;
            }
            *in_word = word;
        }
    }

    /// The counts of `chunks`, a text in pieces; a last line without a newline counts.
    pub fn of<'a>(chunks: impl IntoIterator<Item = &'a str>) -> Counts {
        let mut counts = Counts::default();
        let mut in_word = false;
        let mut last = '\n';
        for chunk in chunks {
            counts.add(chunk, &mut in_word);
            last = chunk.chars().next_back().unwrap_or(last);
        }
        if last != '\n' {
            counts.lines += 1;
        }
        counts
    }
}

/// `wordcount.count`.
fn count(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let text = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(|| CmdError::user("No buffer"))?
        .text();
    let counts = Counts::of(text.chunks(0..text.len()));
    let words_only = opt(ed, WORDS_ONLY, inv.buffer, inv.view);
    let message = if words_only {
        format!("{} words", counts.words)
    } else {
        format!(
            "{} lines, {} words, {} characters",
            counts.lines, counts.words, counts.chars
        )
    };
    ed.message(message);
    Ok(())
}

/// Registers `wordcount.count` and its option.
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::anywhere(
        "wordcount.count",
        "Says how many lines, words and characters the buffer has.\n\n\
         With `wordcount.words_only` on, only the words.",
        Handler::Sync(count),
    ))
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_runs_of_non_whitespace_across_chunks() {
        let counts = Counts::of(["one tw", "o  three\nfour"]);
        assert_eq!(
            counts,
            Counts {
                lines: 2,
                words: 4,
                chars: 19,
            }
        );
        assert_eq!(Counts::of([""]), Counts::default());
    }
}
