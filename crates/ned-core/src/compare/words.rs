// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Run the line diff on one token per line. Unequal line counts can pair unrelated words,
//! and tinting every word in a rewrite adds nothing to the line tint. Skip both cases.

use std::ops::Range;

use ned_base::{CancelToken, Cancelled};
use ned_text::Text;
use ned_text::diff::words_of;

use super::model::{Hunk, hunks};

/// Beyond either limit, keep the line tint and skip the word diff.
const REFINE_LINES: u32 = 400;

const REFINE_BYTES: usize = 64 << 10;

/// The changed words of a hunk: byte ranges of each side's text, ascending and apart.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Words {
    pub a: Box<[Range<usize>]>,
    pub b: Box<[Range<usize>]>,
}

impl Words {
    pub fn is_empty(&self) -> bool {
        self.a.is_empty() && self.b.is_empty()
    }
}

pub fn of(a: &Text, b: &Text, hunk: &Hunk, cancel: &CancelToken) -> Result<Words, Cancelled> {
    if hunk.a.len() != hunk.b.len() || !refined(a, &hunk.a) || !refined(b, &hunk.b) {
        return Ok(Words::default());
    }
    let (old, new) = (Tokens::of(a, &hunk.a), Tokens::of(b, &hunk.b));
    let changed = hunks(&old.text(), &new.text(), cancel)?;
    let (mut words_a, mut words_b) = (Vec::new(), Vec::new());
    let (mut marked_a, mut marked_b) = (0, 0);
    for change in &changed {
        marked_a += old.mark(&change.a, &mut words_a);
        marked_b += new.mark(&change.b, &mut words_b);
    }
    if marked_a == old.unblank() && marked_b == new.unblank() {
        return Ok(Words::default());
    }
    Ok(Words {
        a: words_a.into_boxed_slice(),
        b: words_b.into_boxed_slice(),
    })
}

/// When [`of`] finds no words, pair lines that match without whitespace to catch changes
/// such as tabs replaced by spaces.
pub fn blank_changes(a: &Text, b: &Text, hunk: &Hunk, cancel: &CancelToken) -> Result<Words, Cancelled> {
    if !refined(a, &hunk.a) || !refined(b, &hunk.b) {
        return Ok(Words::default());
    }
    let unblanked = |text: &Text, lines: &Range<u32>| -> Text {
        let mut out = String::new();
        for line in lines.clone() {
            let content = text.slice(text.line_range(line)).to_cow();
            out.extend(content.chars().filter(|c| !c.is_whitespace()));
            out.push('\n');
        }
        Text::from(out.as_str())
    };
    let apart = hunks(&unblanked(a, &hunk.a), &unblanked(b, &hunk.b), cancel)?;
    let (mut words_a, mut words_b) = (Vec::new(), Vec::new());
    let mut pair = |i: u32, j: u32| -> Result<(), Cancelled> {
        let (old, new) = (
            Tokens::of(a, &(hunk.a.start + i..hunk.a.start + i + 1)),
            Tokens::of(b, &(hunk.b.start + j..hunk.b.start + j + 1)),
        );
        for change in hunks(&old.text(), &new.text(), cancel)? {
            old.mark(&change.a, &mut words_a);
            new.mark(&change.b, &mut words_b);
        }
        Ok(())
    };
    // The sentinel includes the final run of lines matching without whitespace.
    let ends = Hunk {
        a: hunk.a.len() as u32..hunk.a.len() as u32,
        b: hunk.b.len() as u32..hunk.b.len() as u32,
    };
    let (mut i, mut j) = (0, 0);
    for apart in apart.iter().chain([&ends]) {
        while i < apart.a.start && j < apart.b.start {
            pair(i, j)?;
            (i, j) = (i + 1, j + 1);
        }
        (i, j) = (apart.a.end, apart.b.end);
    }
    Ok(Words {
        a: words_a.into_boxed_slice(),
        b: words_b.into_boxed_slice(),
    })
}

fn refined(text: &Text, lines: &Range<u32>) -> bool {
    !lines.is_empty()
        && lines.len() as u32 <= REFINE_LINES
        && super::model::line_bytes(text, lines).len() <= REFINE_BYTES
}

/// Include trailing blanks even when the changed range also contains visible text.
pub fn blanks(text: &Text, words: &[Range<usize>]) -> Vec<Range<usize>> {
    words
        .iter()
        .filter_map(|word| {
            let shown = text.slice(word.clone()).to_cow();
            let kept = shown.trim_end_matches(char::is_whitespace).len();
            let ends_line = word.end == text.line_range(text.line_of(word.start)).end;
            (kept < shown.len() && (kept == 0 || ends_line)).then(|| word.start + kept..word.end)
        })
        .collect()
}

/// Each token holds a byte range and a whitespace flag. `None` represents a line break.
struct Tokens {
    tokens: Vec<Option<(Range<usize>, bool)>>,
    text: String,
}

impl Tokens {
    fn of(text: &Text, lines: &Range<u32>) -> Tokens {
        let mut tokens = Vec::new();
        let mut words = String::new();
        for line in lines.clone() {
            if line > lines.start {
                tokens.push(None);
                words.push('\n');
            }
            let range = text.line_range(line);
            let content = text.slice(range.clone()).to_cow();
            for word in words_of(&content) {
                let piece = &content[word.clone()];
                words.push_str(piece);
                words.push('\n');
                let blank = piece.chars().all(char::is_whitespace);
                tokens.push(Some((range.start + word.start..range.start + word.end, blank)));
            }
        }
        Tokens { tokens, text: words }
    }

    fn text(&self) -> Text {
        Text::from(self.text.as_str())
    }

    fn unblank(&self) -> usize {
        self.tokens.iter().flatten().filter(|(_, blank)| !blank).count()
    }

    /// Merge touching ranges and return the number of nonblank tokens marked.
    fn mark(&self, range: &Range<u32>, out: &mut Vec<Range<usize>>) -> usize {
        let tokens = self
            .tokens
            .get(range.start as usize..range.end as usize)
            .unwrap_or(&[]);
        let mut marked = 0;
        for (word, blank) in tokens.iter().flatten() {
            marked += usize::from(!blank);
            match out.last_mut() {
                Some(last) if last.end == word.start => last.end = word.end,
                _ => out.push(word.clone()),
            }
        }
        marked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(a: &str, b: &str) -> (Vec<String>, Vec<String>) {
        let (a, b) = (Text::from(a), Text::from(b));
        let found = hunks(&a, &b, &CancelToken::detached()).unwrap();
        assert_eq!(found.len(), 1, "one hunk");
        let words = of(&a, &b, &found[0], &CancelToken::detached()).unwrap();
        let shown = |text: &Text, ranges: &[Range<usize>]| -> Vec<String> {
            ranges
                .iter()
                .map(|r| text.slice(r.clone()).to_cow().into_owned())
                .collect()
        };
        (shown(&a, &words.a), shown(&b, &words.b))
    }

    #[test]
    fn the_changes_of_blanks_of_a_hunk_its_words_leave_out_are_found() {
        let marked = |a: &str, b: &str| {
            let (a, b) = (Text::from(a), Text::from(b));
            let cancel = CancelToken::detached();
            let found = hunks(&a, &b, &cancel).unwrap();
            assert_eq!(found.len(), 1, "one hunk");
            assert!(of(&a, &b, &found[0], &cancel).unwrap().is_empty(), "no words");
            let words = blank_changes(&a, &b, &found[0], &cancel).unwrap();
            let shown = |text: &Text, ranges: &[Range<usize>]| -> Vec<String> {
                blanks(text, ranges)
                    .into_iter()
                    .map(|r| text.slice(r).to_cow().into_owned())
                    .collect()
            };
            (shown(&a, &words.a), shown(&b, &words.b))
        };
        let none = Vec::<String>::new();
        assert_eq!(
            marked("cmd = \"make\"\n", "cmd = \"make \"\nenv = 1\n"),
            (none.clone(), vec![" ".to_owned()]),
            "a space beside a line added"
        );
        assert_eq!(
            marked("x\n\ny\n", "x\n  \ny\n"),
            (none.clone(), vec!["  ".to_owned()]),
            "an empty line given spaces"
        );
        assert_eq!(
            marked("x\n\t\ny\n", "x\n    \ny\n"),
            (vec!["\t".to_owned()], vec!["    ".to_owned()]),
            "a blank line's TAB made spaces"
        );
        assert_eq!(
            marked("alpha beta\n", "gamma delta\nmore\n"),
            (none.clone(), none),
            "lines rewritten pair none"
        );
    }

    #[test]
    fn words_span_lines_and_a_crlf_break_is_no_word() {
        let (a, b) = words("one two\r\nthree\r\n", "one 2\r\nthree four\r\n");
        assert_eq!(a, ["two"]);
        assert_eq!(b, ["2", " four"]);
    }
}
