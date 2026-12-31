// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! All words must match one line and share one smart-case decision. Verifying candidates
//! from a single matcher is faster than combining the words with PCRE look-aheads.

use std::ops::Range;

use ned_base::CancelToken;

use crate::regex::syntax::{self, CaseRule};
use crate::regex::{CaseMode, Context, Engine, Matcher, Pattern, RegexError, Syntax};

use super::options::GrepOptions;

#[derive(Clone, Debug)]
pub struct GrepQuery {
    words: Vec<(Pattern, Matcher)>,
    primary: Primary,
    /// The words each line of the primary matcher must also match.
    verify: Vec<usize>,
}

#[derive(Clone, Debug)]
pub(crate) enum Primary {
    Rust(grep_regex::RegexMatcher),
    #[cfg(feature = "pcre2")]
    Pcre2(grep_pcre2::RegexMatcher),
}

impl GrepQuery {
    pub fn new(words: &[&str], options: &GrepOptions) -> Result<GrepQuery, RegexError> {
        if words.is_empty() {
            return Err(RegexError::Syntax("no search words".to_owned()));
        }
        let case_insensitive = match options.case {
            CaseMode::Smart if options.fixed_strings => {
                !words.iter().any(|w| w.chars().any(char::is_uppercase))
            }
            CaseMode::Smart => !words.iter().any(|w| syntax::has_uppercase(w, CaseRule::Escaped)),
            CaseMode::Fold => true,
            CaseMode::Exact => false,
        };
        let case = if case_insensitive {
            CaseMode::Fold
        } else {
            CaseMode::Exact
        };
        let words: Vec<(Pattern, Matcher)> = words
            .iter()
            .map(|w| {
                let p = if options.fixed_strings {
                    Pattern::literal(w, case)
                } else {
                    Pattern::compile(w, Syntax::Pcre, case, Context::Grep)?
                };
                let m = p.matcher()?;
                Ok((p, m))
            })
            .collect::<Result<_, RegexError>>()?;
        let primary_word = words
            .iter()
            .enumerate()
            .filter(|(_, (p, _))| p.engine() != Engine::Fancy)
            .max_by_key(|(_, (p, _))| primary_rank(p))
            .map(|(i, _)| i);
        let (primary, verify) = match primary_word {
            Some(i) => (
                primary_for(&words[i].0)?,
                (0..words.len()).filter(|&j| j != i).collect(),
            ),
            None => (prefilter(&words, case_insensitive)?, (0..words.len()).collect()),
        };
        Ok(GrepQuery {
            words,
            primary,
            verify,
        })
    }

    pub(crate) fn verify(&self, line: &[u8]) -> Result<bool, RegexError> {
        for &i in &self.verify {
            if !self.words[i].1.is_match(line)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn primary(&self) -> &Primary {
        &self.primary
    }

    /// Probe each word once. Skipping empty matches can rescan the entire suffix at every byte.
    /// Prefer a visible hit, but a zero-width match also has a jump column.
    pub(crate) fn first_span(&self, line: &[u8], cancel: &CancelToken) -> Option<Range<usize>> {
        self.words
            .iter()
            .take_while(|_| !cancel.is_cancelled())
            .filter_map(|(_, matcher)| matcher.find_at(line, 0).ok().flatten())
            .min_by_key(|m| (m.is_empty(), m.start, m.end))
    }

    /// Empty matches and words whose engine returns an error are left out.
    pub fn highlight(&self, line: &[u8]) -> Vec<Range<usize>> {
        let mut spans: Vec<Range<usize>> = self
            .words
            .iter()
            .flat_map(|(_, m)| m.find_all(line).unwrap_or_default())
            .filter(|r| !r.is_empty())
            .collect();
        spans.sort_by_key(|r| (r.start, r.end));
        spans
    }
}

/// Prefer Rust's literal prefilter. The length of a PCRE2 look-around says little about speed.
fn primary_rank(word: &Pattern) -> (bool, usize, usize) {
    let literal = match word.engine() {
        Engine::Rust => syntax::parse(word.as_str(), false, true)
            .ok()
            .and_then(|hir| {
                regex_syntax::hir::literal::Extractor::new()
                    .extract(&hir)
                    .literals()
                    .and_then(|lits| lits.iter().map(|l| l.len()).min())
            })
            .unwrap_or(0),
        _ => syntax::required_literal(word.as_str()).map_or(0, |(l, _)| l.len()),
    };
    (word.engine() == Engine::Rust, literal, word.source().len())
}

fn primary_for(word: &Pattern) -> Result<Primary, RegexError> {
    let case_insensitive = word.case_insensitive();
    match word.engine() {
        #[cfg(feature = "pcre2")]
        Engine::Pcre2 => grep_pcre2::RegexMatcherBuilder::new()
            .caseless(case_insensitive)
            .utf(true)
            .ucp(true)
            .jit_if_available(true)
            .multi_line(true)
            .crlf(true)
            .build(word.as_str())
            .map(Primary::Pcre2)
            .map_err(|e| RegexError::Syntax(e.to_string())),
        _ => rust_matcher(word.as_str(), case_insensitive),
    }
}

fn rust_matcher(pattern: &str, case_insensitive: bool) -> Result<Primary, RegexError> {
    grep_regex::RegexMatcherBuilder::new()
        .case_insensitive(case_insensitive)
        // `$` matches before CR LF, and `\s` and `\r` still match the CR.
        .multi_line(true)
        .crlf(true)
        .line_terminator(Some(b'\n'))
        .build(pattern)
        .map(Primary::Rust)
        .map_err(|e| RegexError::Syntax(e.to_string()))
}

/// When every word needs fancy-regex, a literal can skip lines but every word still needs checking.
fn prefilter(words: &[(Pattern, Matcher)], case_insensitive: bool) -> Result<Primary, RegexError> {
    let literal = words
        .iter()
        .filter_map(|(p, _)| syntax::required_literal(p.as_str()))
        .max_by_key(|(l, _)| l.len());
    match literal {
        Some((literal, casei)) => rust_matcher(&regex_syntax::escape(&literal), casei || case_insensitive),
        None => rust_matcher("^", false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_strings_count_uppercase_after_a_backslash() {
        let fixed = GrepOptions {
            fixed_strings: true,
            ..GrepOptions::default()
        };
        let q = GrepQuery::new(&[r"\W", "tag"], &fixed).unwrap();
        assert_eq!(q.highlight(br"\w TAG \W tag"), [7..9, 10..13]);
        let re = GrepQuery::new(&[r"\Wtag"], &GrepOptions::default()).unwrap();
        assert_eq!(re.highlight(b" TAG"), vec![0..4]);
    }
}
