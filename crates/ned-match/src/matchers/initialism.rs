// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! An initialism such as `,abc` matches word initials in order, allowing intervening words.
//! The minibuffer counts `$` and `%` as word characters.

use std::cmp::Ordering;
use std::ops::Range;

use super::nonword::NON_WORD;
use super::{Matcher, byte_needle, key, letters};
use crate::arena::Chunk;
use crate::pattern::Case;

pub(crate) struct Initialism {
    letters: Box<[char]>,
    ascii: Option<Box<[u8]>>,
    case: Case,
}

impl Initialism {
    pub(crate) fn compile(text: &str, case: Case) -> Matcher {
        if !text.chars().all(is_word) {
            return Matcher::Never;
        }
        let ascii = text.is_ascii().then(|| {
            let needle = byte_needle(text, case);
            needle.into_bytes().into_boxed_slice()
        });
        Matcher::Initialism(Initialism {
            letters: letters(text, case),
            ascii,
            case,
        })
    }

    pub(crate) fn check(&self, chunk: &Chunk, i: usize) -> bool {
        match (&self.ascii, self.case) {
            (Some(needle), Case::Fold) => initials(chunk.item_lower(i), needle),
            (Some(needle), Case::Exact) => initials(chunk.item(i).as_bytes(), needle),
            (None, _) => self.walk(chunk.item(i)),
        }
    }

    pub(crate) fn is_match(&self, item: &str, lower: &[u8]) -> bool {
        match (&self.ascii, self.case) {
            (Some(needle), Case::Fold) => initials(lower, needle),
            (Some(needle), Case::Exact) => initials(item.as_bytes(), needle),
            (None, _) => self.walk(item),
        }
    }

    fn walk(&self, item: &str) -> bool {
        let mut letters = self.letters.iter().peekable();
        for (_, c) in word_starts(item) {
            if letters.peek().is_none() {
                break;
            }
            letters.next_if(|&&letter| key(c, self.case) == letter);
        }
        letters.peek().is_none()
    }

    /// Highlight the earliest matching word start for the first letter. For the remaining letters,
    /// work from last to first, choosing the rightmost word starts that keep the letters in order.
    pub(crate) fn spans(&self, item: &str, out: &mut Vec<Range<usize>>) -> bool {
        let starts: Vec<(Range<usize>, char)> = word_starts(item)
            .map(|(at, c)| (at..at + c.len_utf8(), key(c, self.case)))
            .collect();
        let Some((first, rest)) = self.letters.split_first() else {
            return true;
        };
        let Some(head) = starts.iter().position(|(_, c)| c == first) else {
            return false;
        };
        let mut picked = Vec::with_capacity(rest.len());
        let mut end = starts.len();
        for letter in rest.iter().rev() {
            let Some(at) = starts[head + 1..end].iter().rposition(|(_, c)| c == letter) else {
                return false;
            };
            end = head + 1 + at;
            picked.push(starts[end].0.clone());
        }
        out.push(starts[head].0.clone());
        out.extend(picked.into_iter().rev());
        true
    }
}

fn initials(hay: &[u8], needle: &[u8]) -> bool {
    let mut from = 0;
    'letters: for &letter in needle {
        while let Some(at) = memchr::memchr(letter, &hay[from..]) {
            let at = from + at;
            from = at + 1;
            let starts = match at.checked_sub(1).map(|before| hay[before]) {
                None => true,
                Some(before) if before.is_ascii() => !ASCII_WORD[usize::from(before)],
                Some(_) => !word_ends_at(hay, at),
            };
            if starts {
                continue 'letters;
            }
        }
        return false;
    }
    true
}

fn word_ends_at(hay: &[u8], at: usize) -> bool {
    let start = hay[..at].iter().rposition(|&b| b & 0xC0 != 0x80).unwrap_or(0);
    std::str::from_utf8(&hay[start..at])
        .ok()
        .and_then(|before| before.chars().next())
        .is_some_and(is_word)
}

const ASCII_WORD: [bool; 128] = {
    let mut table = [false; 128];
    let mut b = 0;
    while b < 128 {
        table[b] = (b as u8).is_ascii_alphanumeric() || b == b'$' as usize || b == b'%' as usize;
        b += 1;
    }
    table
};

fn word_starts(item: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    let mut after_word = false;
    item.char_indices().filter(move |&(_, c)| {
        let word = is_word(c);
        let start = word && !after_word;
        after_word = word;
        start
    })
}

/// Whether `c` is a word constituent of the minibuffer's syntax table.
pub(crate) fn is_word(c: char) -> bool {
    if c.is_ascii() {
        return ASCII_WORD[c as usize];
    }
    let c = c as u32;
    NON_WORD
        .binary_search_by(|&(low, high)| {
            if high < c {
                Ordering::Less
            } else if low > c {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        })
        .is_err()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn spans(text: &str, item: &str) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        assert!(Initialism::compile(text, Case::Fold).spans(item, &[], &mut out));
        out
    }

    #[test]
    fn spans_follow_the_greedy_regexp() {
        assert_eq!(spans("ab", "a b a b"), [0..1, 6..7]);
        assert_eq!(spans("abc", "a b c b c"), [0..1, 6..7, 8..9]);
        assert_eq!(spans("ul", "usr/lib/usr/lib"), [0..1, 12..13]);
        assert_eq!(spans("éa", "x élan an"), [2..4, 8..9]);
    }

    #[test]
    fn the_word_table_is_emacs_minibuffer_syntax() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/orderless/nonword.txt");
        let text = std::fs::read_to_string(&path).expect("the syntax oracle");
        let emacs: Vec<(u32, u32)> = text
            .lines()
            .map(|line| {
                let (low, high) = line.split_once(' ').expect("a range");
                (
                    u32::from_str_radix(low, 16).expect("hex"),
                    u32::from_str_radix(high, 16).expect("hex"),
                )
            })
            .collect();
        assert_eq!(emacs, NON_WORD);
        assert!(is_word('é') && is_word('\u{301}') && is_word('²') && is_word('$'));
        assert!(!is_word('·') && !is_word('—') && !is_word('_') && !is_word('ª'));
    }
}
