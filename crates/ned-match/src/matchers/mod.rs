// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Matching styles and their evaluation over one chunk.
//! Literals, prefixes, flex and initialisms keep the Kelvin sign, long s and dotless i
//! distinct from ASCII. Regexps use Unicode simple case folding.
//! Literal folding must agree with `tests/data/oracles/orderless/case-table.txt`.

pub(crate) mod flex;
pub(crate) mod initialism;
pub(crate) mod literal;
mod nonword;
pub(crate) mod regex;

use std::ops::Range;
use std::sync::Arc;

use ned_base::case::{downcase, upcase};
use regex_syntax::hir::{Class, ClassUnicode, ClassUnicodeRange, Hir};

use self::regex::Scratch;
use crate::arena::{Chunk, index};
use crate::pattern::{Case, ItemMatcher};

/// Above `chunk.len() / DENSE` survivors, bulk matchers scan the whole chunk.
const DENSE: usize = 4;

pub(crate) enum Matcher {
    /// Items contain no line feeds, so a literal or prefix containing one cannot match.
    /// An initialism containing a non-word character cannot match either.
    Never,
    Literal(Box<literal::Literal>),
    Prefix(literal::Prefix),
    Regex(regex::Regex),
    Flex(flex::Flex),
    Initialism(initialism::Initialism),
    Item(Arc<dyn ItemMatcher>),
    Any(Box<[Matcher]>),
}

impl Matcher {
    /// Cheap steps run first to leave fewer items for expensive checks. Longer literals
    /// tend to be more selective, so their cost drops to that of a prefix at 50 bytes.
    pub(crate) fn cost(&self) -> u32 {
        match self {
            Matcher::Never => 0,
            Matcher::Prefix(_) => 50,
            Matcher::Literal(literal) => 100 - literal.len().min(50) as u32,
            Matcher::Regex(_) => 300,
            Matcher::Flex(_) => 450,
            Matcher::Initialism(_) => 500,
            Matcher::Item(_) => 600,
            Matcher::Any(matchers) => matchers.iter().map(Matcher::cost).sum(),
        }
    }

    fn scans_text(&self) -> bool {
        match self {
            Matcher::Never | Matcher::Literal(_) | Matcher::Regex(_) => true,
            Matcher::Flex(flex) => flex.scans_text(),
            _ => false,
        }
    }

    /// Whether a name match also holds in the full path. Prefixes, regexps and dialect
    /// matchers can depend on where the text starts. Initialisms rely on a non-word
    /// separator such as `/` before the name.
    pub(crate) fn name_implies_path(&self, chunk: &Chunk) -> bool {
        match self {
            Matcher::Never | Matcher::Literal(_) | Matcher::Flex(_) => true,
            Matcher::Initialism(_) => !chunk.has_word_prefix(),
            Matcher::Prefix(_) | Matcher::Regex(_) | Matcher::Item(_) => false,
            Matcher::Any(matchers) => matchers.iter().all(|m| m.name_implies_path(chunk)),
        }
    }

    /// Every item of `chunk` that matches, ascending, appended to `out`.
    pub(crate) fn scan(&self, chunk: &Chunk, out: &mut Vec<u32>, scratch: &mut Scratch) {
        match self {
            Matcher::Never => {}
            Matcher::Literal(literal) => literal.scan(chunk, out),
            Matcher::Regex(regex) => regex.scan(chunk, out, scratch),
            Matcher::Flex(flex) => flex.scan(chunk, out, scratch),
            Matcher::Prefix(_) | Matcher::Initialism(_) | Matcher::Item(_) => {
                out.extend(
                    (0..chunk.len())
                        .filter(|&i| self.check(chunk, i, scratch))
                        .map(index),
                );
            }
            Matcher::Any(matchers) => {
                let mut all = Vec::new();
                for matcher in matchers {
                    matcher.scan(chunk, &mut all, &mut Scratch::default());
                }
                all.sort_unstable();
                all.dedup();
                out.extend(all);
            }
        }
    }

    pub(crate) fn check(&self, chunk: &Chunk, i: usize, scratch: &mut Scratch) -> bool {
        match self {
            Matcher::Never => false,
            Matcher::Literal(literal) => literal.check(chunk, i),
            Matcher::Prefix(prefix) => prefix.is_match(chunk.item(i), chunk.item_lower(i)),
            Matcher::Regex(regex) => regex.check(chunk.item(i), scratch),
            Matcher::Flex(flex) => flex.check(chunk, i, scratch),
            Matcher::Initialism(initialism) => initialism.check(chunk, i),
            Matcher::Item(item) => item.is_match(chunk.item(i)),
            Matcher::Any(matchers) => matchers
                .iter()
                .any(|m| m.is_match(chunk.item(i), chunk.item_lower(i))),
        }
    }

    /// `lower` must contain the ASCII-lowercased bytes when folding case.
    pub(crate) fn is_match(&self, item: &str, lower: &[u8]) -> bool {
        match self {
            Matcher::Never => false,
            Matcher::Literal(literal) => literal.is_match(item, lower),
            Matcher::Prefix(prefix) => prefix.is_match(item, lower),
            Matcher::Regex(regex) => regex.is_match(item),
            Matcher::Flex(flex) => flex.is_match(item, lower),
            Matcher::Initialism(initialism) => initialism.is_match(item, lower),
            Matcher::Item(matcher) => matcher.is_match(item),
            Matcher::Any(matchers) => matchers.iter().any(|m| m.is_match(item, lower)),
        }
    }

    pub(crate) fn spans(&self, item: &str, lower: &[u8], out: &mut Vec<Range<usize>>) -> bool {
        match self {
            Matcher::Never => false,
            Matcher::Literal(literal) => literal.spans(item, lower, out),
            Matcher::Prefix(prefix) => prefix.spans(item, lower, out),
            Matcher::Regex(regex) => regex.find(item).map(|span| out.push(span)).is_some(),
            Matcher::Flex(flex) => flex.spans(item, out),
            Matcher::Initialism(initialism) => initialism.spans(item, out),
            Matcher::Item(matcher) => matcher.spans(item, out),
            Matcher::Any(matchers) => {
                // Highlight the leftmost match, keeping the first alternative on a tie.
                let mut best: Option<Vec<Range<usize>>> = None;
                for matcher in matchers {
                    let mut spans = Vec::new();
                    if matcher.spans(item, lower, &mut spans)
                        && best.as_ref().is_none_or(|b| first_start(&spans) < first_start(b))
                    {
                        best = Some(spans);
                    }
                }
                best.map(|spans| out.extend(spans)).is_some()
            }
        }
    }
}

fn first_start(spans: &[Range<usize>]) -> usize {
    spans.first().map_or(usize::MAX, |span| span.start)
}

pub(crate) struct Step {
    pub(crate) matcher: Matcher,
    pub(crate) negated: bool,
}

impl Step {
    pub(crate) fn cost(&self) -> u32 {
        self.matcher.cost() + if self.negated { 1000 } else { 0 }
    }
}

/// `prev` must contain ascending chunk-local indices.
pub(crate) fn match_chunk(chunk: &Chunk, steps: &[&Step], prev: Option<&[u32]>) -> Vec<u32> {
    let n = chunk.len();
    let mut survivors: Option<Vec<u32>> = prev.map(<[u32]>::to_vec);
    for step in steps {
        let mut scratch = Scratch::default();
        let next = match survivors.take() {
            None => {
                let mut hits = Vec::new();
                step.matcher.scan(chunk, &mut hits, &mut scratch);
                if step.negated {
                    everything_but(n, &hits)
                } else {
                    hits
                }
            }
            Some(current) if current.len() * DENSE > n && step.matcher.scans_text() => {
                let mut hits = Vec::new();
                step.matcher.scan(chunk, &mut hits, &mut scratch);
                if step.negated {
                    difference(&current, &hits)
                } else {
                    intersect(&current, &hits)
                }
            }
            Some(mut current) => {
                current.retain(|&i| step.matcher.check(chunk, i as usize, &mut scratch) != step.negated);
                current
            }
        };
        if next.is_empty() {
            return next;
        }
        survivors = Some(next);
    }
    survivors.unwrap_or_else(|| (0..n).map(index).collect())
}

/// Returns all matching indices and the subset matched by name, both in ascending order.
/// A prefix, regexp or dialect matcher can match a name even when the full path fails.
/// Negations always apply to the full path. Source-marked path matches cannot qualify by name.
pub(crate) fn match_paths(chunk: &Chunk, all: &[&Step], within: Option<&[u32]>) -> (Vec<u32>, Vec<u32>) {
    let (positive, negated): (Vec<&Step>, Vec<&Step>) = all.iter().partition(|step| !step.negated);
    let whole = match_chunk(chunk, all, within);
    let mut named = match_chunk(chunk.names(), &positive, within);
    if !negated.is_empty() && !named.is_empty() {
        named = match_chunk(chunk, &negated, Some(&named));
    }
    let by_name = difference(&named, chunk.by_path().unwrap_or_default());
    (union(&whole, &by_name), by_name)
}

/// Use only when every name match implies a full path match. Survivors have already passed
/// negations. `None` means the whole chunk survived.
pub(crate) fn named_among(steps: &[Step], chunk: &Chunk, survivors: Option<&[u32]>) -> Vec<u32> {
    let positive: Vec<&Step> = steps.iter().filter(|step| !step.negated).collect();
    // With no positive steps, skip building the names chunk and just exclude path-only items.
    let named = match survivors {
        _ if !positive.is_empty() => match_chunk(chunk.names(), &positive, survivors),
        Some(survivors) => survivors.to_vec(),
        None => (0..chunk.len()).map(index).collect(),
    };
    difference(&named, chunk.by_path().unwrap_or_default())
}

pub(crate) fn everything_but(n: usize, items: &[u32]) -> Vec<u32> {
    difference(&(0..n).map(index).collect::<Vec<u32>>(), items)
}

/// `find(from)` returns the next absolute byte offset. Report each matching item only once.
pub(crate) fn scan_hits(
    chunk: &Chunk,
    hay: &[u8],
    mut find: impl FnMut(usize) -> Option<usize>,
    out: &mut Vec<u32>,
) {
    let n = chunk.len();
    let mut from = 0;
    let mut item = 0;
    while item < n {
        let Some(hit) = find(from) else { break };
        if hit >= hay.len() {
            break;
        }
        item = chunk.item_at(hit, item);
        out.push(index(item));
        item += 1;
        from = chunk.start(item);
    }
}

pub(crate) fn intersect(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

/// Merges two strictly increasing lists, emitting an index shared by both only once.
fn union(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        out.push(a[i].min(b[j]));
        let (x, y) = (a[i], b[j]);
        i += usize::from(x <= y);
        j += usize::from(y <= x);
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

pub(crate) fn difference(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len());
    let mut j = 0;
    for &x in a {
        while j < b.len() && b[j] < x {
            j += 1;
        }
        if j == b.len() || b[j] != x {
            out.push(x);
        }
    }
    out
}

fn byte_needle(text: &str, case: Case) -> String {
    match case {
        Case::Fold => text.to_ascii_lowercase(),
        Case::Exact => text.to_owned(),
    }
}

#[inline]
fn haystack<'a>(item: &'a str, lower: &'a [u8], folded: bool) -> &'a [u8] {
    if folded { lower } else { item.as_bytes() }
}

fn canon(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_lowercase()
    } else {
        downcase(upcase(downcase(c)))
    }
}

pub(crate) fn letters(text: &str, case: Case) -> Box<[char]> {
    text.chars().map(|c| key(c, case)).collect()
}

pub(crate) fn key(c: char, case: Case) -> char {
    match case {
        Case::Fold => canon(c),
        Case::Exact => c,
    }
}

/// Restrict the Unicode folding class to characters with the same canonical form.
fn fold_class(c: char) -> ClassUnicode {
    let mut unicode = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
    unicode.case_fold_simple();
    let target = canon(c);
    ClassUnicode::new(
        unicode
            .iter()
            .flat_map(|range| range.start()..=range.end())
            .filter(|&d| canon(d) == target)
            .map(|d| ClassUnicodeRange::new(d, d)),
    )
}

pub(crate) fn letter_hir(c: char, case: Case) -> Hir {
    match case {
        Case::Fold => Hir::class(Class::Unicode(fold_class(c))),
        Case::Exact => Hir::literal(c.encode_utf8(&mut [0; 4]).as_bytes()),
    }
}

pub(crate) fn literal_hir(text: &str, case: Case) -> Hir {
    match case {
        Case::Fold => Hir::concat(text.chars().map(|c| letter_hir(c, case)).collect()),
        Case::Exact => Hir::literal(text.as_bytes()),
    }
}

fn regex_matcher(hir: &Hir, fallback: impl FnOnce() -> Matcher) -> Matcher {
    regex::build(hir).map_or_else(fallback, |built| Matcher::Regex(regex::Regex::new(built)))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// `tests/data/oracles/orderless/case-table.txt`: `CHAR DOWNCASE UPCASE CANON` in hex for every
    /// character up to U+1FFFF that Emacs' standard case table changes.
    #[test]
    fn case_conversions_follow_emacs_standard_case_table() {
        use ned_base::case::is_upper;

        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/data/oracles/orderless/case-table.txt");
        let text = std::fs::read_to_string(&path).expect("the case table oracle");
        let mut emacs = std::collections::HashMap::new();
        for line in text.lines() {
            let fields: Vec<u32> = line
                .split(' ')
                .map(|f| u32::from_str_radix(f, 16).expect("hex"))
                .collect();
            emacs.insert(fields[0], (fields[1], fields[3]));
        }
        assert!(emacs.len() > 2_000, "{} characters", emacs.len());
        for c in (0..0x2_0000).filter_map(char::from_u32) {
            let (down, canonical) = emacs.get(&(c as u32)).copied().unwrap_or((c as u32, c as u32));
            assert_eq!(downcase(c) as u32, down, "downcase {c:?}");
            assert_eq!(canon(c) as u32, canonical, "canon {c:?}");
            assert_eq!(is_upper(c), down != c as u32, "upper {c:?}");
        }
    }
}
