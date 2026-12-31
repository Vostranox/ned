// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! No non-ASCII character folds to ASCII under literal case folding, so folded ASCII needles
//! can search the ASCII-lowercased shadow.

use std::ops::Range;
use std::sync::Arc;

use memchr::memmem;
use regex_syntax::hir::{Hir, Look};

use super::{Matcher, byte_needle, canon, haystack, literal_hir, regex_matcher, scan_hits};
use crate::arena::Chunk;
use crate::pattern::{Case, ItemMatcher};

/// Fallback for a folded literal too large for the regexp engine. A character's canonical
/// form can have a different UTF-8 width, so translate highlights back by character count.
struct FoldedLiteral {
    text: String,
    chars: usize,
    prefix: bool,
}

impl FoldedLiteral {
    fn matcher(text: &str, prefix: bool) -> Matcher {
        Matcher::Item(Arc::new(Self {
            text: text.chars().map(canon).collect(),
            chars: text.chars().count(),
            prefix,
        }))
    }

    fn find(&self, item: &str) -> Option<usize> {
        if item.len() < self.chars {
            return None;
        }
        let folded: String = item.chars().map(canon).collect();
        if self.prefix {
            folded.starts_with(&self.text).then_some(0)
        } else {
            let byte = folded.find(&self.text)?;
            Some(folded[..byte].chars().count())
        }
    }
}

impl ItemMatcher for FoldedLiteral {
    fn is_match(&self, item: &str) -> bool {
        self.find(item).is_some()
    }

    fn spans(&self, item: &str, out: &mut Vec<Range<usize>>) -> bool {
        let Some(start) = self.find(item) else {
            return false;
        };
        let byte = |n| item.char_indices().nth(n).map_or(item.len(), |(at, _)| at);
        out.push(byte(start)..byte(start + self.chars));
        true
    }
}

pub(crate) struct Literal {
    finder: memmem::Finder<'static>,
    folded: bool,
}

impl Literal {
    pub(crate) fn compile(text: &str, case: Case) -> Matcher {
        if text.contains('\n') {
            return Matcher::Never;
        }
        if case == Case::Fold && !text.is_ascii() {
            return regex_matcher(&literal_hir(text, case), || FoldedLiteral::matcher(text, false));
        }
        Self::on_shadow(text, case)
    }

    fn on_shadow(text: &str, case: Case) -> Matcher {
        let folded = case == Case::Fold;
        let needle = byte_needle(text, case);
        Matcher::Literal(Box::new(Literal {
            finder: memmem::Finder::new(needle.as_bytes()).into_owned(),
            folded,
        }))
    }

    pub(crate) fn len(&self) -> usize {
        self.finder.needle().len()
    }

    pub(crate) fn scan(&self, chunk: &Chunk, out: &mut Vec<u32>) {
        let hay = if self.folded { chunk.lower() } else { chunk.text() };
        scan_hits(
            chunk,
            hay,
            |from| self.finder.find(&hay[from..]).map(|at| from + at),
            out,
        );
    }

    pub(crate) fn check(&self, chunk: &Chunk, i: usize) -> bool {
        self.is_match(chunk.item(i), chunk.item_lower(i))
    }

    pub(crate) fn is_match(&self, item: &str, lower: &[u8]) -> bool {
        self.finder.find(haystack(item, lower, self.folded)).is_some()
    }

    pub(crate) fn spans(&self, item: &str, lower: &[u8], out: &mut Vec<Range<usize>>) -> bool {
        self.finder
            .find(haystack(item, lower, self.folded))
            .map(|at| out.push(at..at + self.len()))
            .is_some()
    }
}

pub(crate) struct Prefix {
    needle: Box<[u8]>,
    folded: bool,
}

impl Prefix {
    pub(crate) fn compile(text: &str, case: Case) -> Matcher {
        if text.contains('\n') {
            return Matcher::Never;
        }
        if case == Case::Fold && !text.is_ascii() {
            let hir = Hir::concat(vec![Hir::look(Look::StartLF), literal_hir(text, case)]);
            return regex_matcher(&hir, || FoldedLiteral::matcher(text, true));
        }
        Self::on_shadow(text, case)
    }

    fn on_shadow(text: &str, case: Case) -> Matcher {
        let folded = case == Case::Fold;
        let needle = byte_needle(text, case);
        Matcher::Prefix(Prefix {
            needle: needle.into_bytes().into_boxed_slice(),
            folded,
        })
    }

    pub(crate) fn is_match(&self, item: &str, lower: &[u8]) -> bool {
        haystack(item, lower, self.folded).starts_with(&self.needle)
    }

    pub(crate) fn spans(&self, item: &str, lower: &[u8], out: &mut Vec<Range<usize>>) -> bool {
        let found = self.is_match(item, lower);
        if found {
            out.push(0..self.needle.len());
        }
        found
    }
}
