// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A flex pattern such as `~abc` matches its letters in order anywhere in the candidate.

use std::ops::Range;

use regex_syntax::hir::{self, Hir};

use super::regex::{self as rx, Regex, Scratch};
use super::{Matcher, byte_needle, haystack, key, letter_hir, letters};
use crate::arena::{Chunk, index};
use crate::pattern::Case;

pub(crate) struct Flex {
    letters: Box<[char]>,
    needle: Needle,
    case: Case,
}

enum Needle {
    Ascii(Box<[u8]>),
    Unicode(Regex),
    /// The needle exceeds the regexp compiler's size limit.
    Letters,
}

impl Flex {
    pub(crate) fn compile(text: &str, case: Case) -> Matcher {
        let needle = if text.is_ascii() {
            let bytes = byte_needle(text, case);
            Needle::Ascii(bytes.into_bytes().into_boxed_slice())
        } else {
            rx::build(&hir(text, case)).map_or(Needle::Letters, |re| Needle::Unicode(Regex::new(re)))
        };
        Matcher::Flex(Flex {
            letters: letters(text, case),
            needle,
            case,
        })
    }

    pub(crate) fn scans_text(&self) -> bool {
        matches!(self.needle, Needle::Unicode(_))
    }

    pub(crate) fn scan(&self, chunk: &Chunk, out: &mut Vec<u32>, scratch: &mut Scratch) {
        match &self.needle {
            Needle::Unicode(regex) => regex.scan(chunk, out, scratch),
            Needle::Ascii(_) | Needle::Letters => out.extend(
                (0..chunk.len())
                    .filter(|&i| self.check(chunk, i, scratch))
                    .map(index),
            ),
        }
    }

    pub(crate) fn check(&self, chunk: &Chunk, i: usize, scratch: &mut Scratch) -> bool {
        match &self.needle {
            Needle::Ascii(needle) => {
                let hay = haystack(chunk.item(i), chunk.item_lower(i), self.case == Case::Fold);
                subsequence(hay, needle)
            }
            Needle::Unicode(regex) => regex.check(chunk.item(i), scratch),
            Needle::Letters => self.walk(chunk.item(i), |_| {}),
        }
    }

    pub(crate) fn is_match(&self, item: &str, lower: &[u8]) -> bool {
        match &self.needle {
            Needle::Ascii(needle) => subsequence(haystack(item, lower, self.case == Case::Fold), needle),
            Needle::Unicode(regex) => regex.is_match(item),
            Needle::Letters => self.walk(item, |_| {}),
        }
    }

    fn walk(&self, item: &str, mut matched: impl FnMut(Range<usize>)) -> bool {
        let mut chars = item.char_indices();
        for &letter in &self.letters {
            let Some((at, c)) = chars.find(|&(_, c)| key(c, self.case) == letter) else {
                return false;
            };
            matched(at..at + c.len_utf8());
        }
        true
    }

    pub(crate) fn spans(&self, item: &str, out: &mut Vec<Range<usize>>) -> bool {
        let start = out.len();
        let found = self.walk(item, |span| out.push(span));
        if !found {
            out.truncate(start);
        }
        found
    }
}

fn subsequence(hay: &[u8], needle: &[u8]) -> bool {
    let mut from = 0;
    for &b in needle {
        match memchr::memchr(b, &hay[from..]) {
            Some(at) => from += at + 1,
            None => return false,
        }
    }
    true
}

/// A gap never crosses the line feed that ends an item.
fn hir(text: &str, case: Case) -> Hir {
    let gap = Hir::repetition(hir::Repetition {
        min: 0,
        max: None,
        greedy: true,
        sub: Box::new(Hir::dot(hir::Dot::AnyCharExceptLF)),
    });
    let mut parts = Vec::new();
    for (i, c) in text.chars().enumerate() {
        if i > 0 {
            parts.push(gap.clone());
        }
        parts.push(letter_hir(c, case));
    }
    Hir::concat(parts)
}
