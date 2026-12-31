// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Arena regexps must never consume the line feeds between items. Text anchors become
//! line anchors so they still match item boundaries.
//! The scan needs only the item containing each hit. With `earliest(true)`, `search_half_with`
//! can stop at a match end without a reverse search for the start.
//! Reusing a step's cache across items preserves lazy DFA states and saves allocations.

use std::ops::Range;

use regex_automata::nfa::thompson::WhichCaptures;
use regex_automata::{Input, meta};
use regex_syntax::ParserBuilder;
use regex_syntax::hir::{
    self, Class, ClassBytes, ClassBytesRange, ClassUnicode, ClassUnicodeRange, Hir, HirKind, Look,
};

use super::scan_hits;
use crate::arena::Chunk;
use crate::pattern::Case;

pub(crate) struct Regex {
    regex: meta::Regex,
}

impl Regex {
    pub(crate) fn new(regex: meta::Regex) -> Self {
        Self { regex }
    }

    pub(crate) fn scan(&self, chunk: &Chunk, out: &mut Vec<u32>, scratch: &mut Scratch) {
        let cache = scratch.cache(&self.regex);
        let hay = chunk.text();
        scan_hits(
            chunk,
            hay,
            |from| {
                let input = Input::new(hay).span(from..hay.len()).earliest(true);
                self.regex.search_half_with(cache, &input).map(|end| end.offset())
            },
            out,
        );
    }

    pub(crate) fn check(&self, item: &str, scratch: &mut Scratch) -> bool {
        let input = Input::new(item).earliest(true);
        self.regex
            .search_half_with(scratch.cache(&self.regex), &input)
            .is_some()
    }

    pub(crate) fn is_match(&self, item: &str) -> bool {
        self.regex.is_match(Input::new(item))
    }

    pub(crate) fn find(&self, item: &str) -> Option<Range<usize>> {
        self.regex.find(Input::new(item)).map(|found| found.range())
    }
}

/// A cache belongs to one compiled regexp, so each step needs its own.
#[derive(Default)]
pub(crate) struct Scratch(Option<meta::Cache>);

impl Scratch {
    fn cache(&mut self, regex: &meta::Regex) -> &mut meta::Cache {
        self.0.get_or_insert_with(|| regex.create_cache())
    }
}

pub(crate) fn parse(pattern: &str, case: Case) -> Option<Hir> {
    ParserBuilder::new()
        .case_insensitive(case == Case::Fold)
        .multi_line(true)
        .build()
        .parse(pattern)
        .ok()
}

pub(crate) fn build(hir: &Hir) -> Option<meta::Regex> {
    meta::Builder::new()
        .configure(meta::Config::new().which_captures(WhichCaptures::Implicit))
        .build_from_hir(&for_arena(hir))
        .ok()
}

pub(crate) fn highlighter(pattern: &str, case: Case) -> Option<regex::Regex> {
    regex::RegexBuilder::new(pattern)
        .case_insensitive(case == Case::Fold)
        .multi_line(true)
        .build()
        .ok()
}

fn for_arena(hir: &Hir) -> Hir {
    match hir.kind() {
        HirKind::Literal(hir::Literal(bytes)) if bytes.contains(&b'\n') => Hir::fail(),
        HirKind::Class(Class::Unicode(class)) => {
            let mut class = class.clone();
            class.difference(&ClassUnicode::new([ClassUnicodeRange::new('\n', '\n')]));
            Hir::class(Class::Unicode(class))
        }
        HirKind::Class(Class::Bytes(class)) => {
            let mut class = class.clone();
            class.difference(&ClassBytes::new([ClassBytesRange::new(b'\n', b'\n')]));
            Hir::class(Class::Bytes(class))
        }
        HirKind::Look(Look::Start) => Hir::look(Look::StartLF),
        HirKind::Look(Look::End) => Hir::look(Look::EndLF),
        HirKind::Repetition(rep) => Hir::repetition(hir::Repetition {
            min: rep.min,
            max: rep.max,
            greedy: rep.greedy,
            sub: Box::new(for_arena(&rep.sub)),
        }),
        HirKind::Capture(capture) => Hir::capture(hir::Capture {
            index: capture.index,
            name: capture.name.clone(),
            sub: Box::new(for_arena(&capture.sub)),
        }),
        HirKind::Concat(subs) => Hir::concat(subs.iter().map(for_arena).collect()),
        HirKind::Alternation(subs) => Hir::alternation(subs.iter().map(for_arena).collect()),
        HirKind::Empty | HirKind::Literal(_) | HirKind::Look(_) => hir.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(pattern: &str, items: &[&str]) -> Vec<u32> {
        let chunks = Chunk::build(items.iter().copied());
        let hir = parse(pattern, Case::Exact).unwrap();
        let regex = Regex::new(build(&hir).unwrap());
        let mut out = Vec::new();
        regex.scan(&chunks[0], &mut out, &mut Scratch::default());
        let checked: Vec<u32> = (0..items.len())
            .filter(|&i| regex.is_match(items[i]))
            .map(|i| i as u32)
            .collect();
        assert_eq!(out, checked, "scan and check agree for {pattern:?}");
        out
    }

    #[test]
    fn matches_stay_within_their_item() {
        for pattern in [r"b\s*c", "a[^x]b", "a\nb", r"(?s)a.*d"] {
            assert!(scan(pattern, &["ab", "cd", "a", "b"]).is_empty(), "{pattern:?}");
        }
        let words = &["foo.py", "py.foo", "spy", "py"][..];
        let with_empty = &["x", "", "y"][..];
        let cases: &[(&[&str], &str, &[u32])] = &[
            (words, "^py", &[1, 3]),
            (words, "py$", &[0, 2, 3]),
            (words, r"\Apy\z", &[3]),
            (words, r"\bpy\b", &[0, 1, 3]),
            (with_empty, "^$", &[1]),
            (with_empty, "", &[0, 1, 2]),
        ];
        for &(items, pattern, expected) in cases {
            assert_eq!(scan(pattern, items), expected, "{pattern:?}");
        }
    }
}
