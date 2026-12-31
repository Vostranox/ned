// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The backtrack limit counts across start positions, so search one line at a time when possible.
//! Assertions and atomic groups need context beyond the match bounds. Otherwise a backward
//! search starting mid-line could make `x$` match there.

use std::ops::Range;
use std::sync::OnceLock;

use fancy_regex::RegexInput;
use ned_base::Pos;
use ned_text::Text;
use regex_cursor::engines::meta::{Config as MetaConfig, Regex as RopeRegex};
use regex_cursor::regex_automata::util::syntax::Config;
use regex_cursor::{Input, RopeyCursor};

use super::find::Match;
use super::guard::{Guard, GuardedCursor, Stop};
use crate::regex::{Pattern, RegexError, next_char, syntax};

/// The limit applies per line or, for multiline searches, per scope.
const BACKTRACK_LIMIT: usize = 20_000_000;
/// Limit context for unbounded assertions because highlighting runs synchronously.
const NEAR: usize = 4 << 10;

#[derive(Debug)]
pub(crate) struct FancyLines {
    regex: fancy_regex::Regex,
    pattern: Pattern,
    bounded: OnceLock<Result<fancy_regex::Regex, RegexError>>,
    prefilter: Option<RopeRegex>,
    /// Matches neither contain nor look at a line break, so each line is searched on its own.
    per_line: bool,
    /// Characters before a match its assertions examine; `None` when unbounded.
    behind: Option<usize>,
    /// Characters after a match that can decide it, or `None` when unbounded.
    ahead: Option<usize>,
}

#[derive(Clone, Debug)]
pub(crate) struct Window {
    pub(crate) starts: Range<Pos>,
    pub(crate) end: Pos,
    /// Assertions see at most [`NEAR`] bytes around the window, whatever their reach.
    pub(crate) near: bool,
    pub(crate) groups: bool,
}

/// Reuse only within one text snapshot. The cache key is just the byte range.
#[derive(Debug, Default)]
pub(crate) struct Hay {
    copied: Range<Pos>,
    buf: String,
}

#[cfg(test)]
thread_local! {
    pub(super) static COPIED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Hay {
    fn of<'a>(&'a mut self, text: &'a Text, range: Range<Pos>) -> &'a str {
        let slice = text.rope().byte_slice(range.clone());
        if let Some(s) = slice.as_str() {
            return s;
        }
        if range.start < self.copied.start || range.end > self.copied.end {
            #[cfg(test)]
            COPIED.set(COPIED.get() + range.len());
            self.buf.clear();
            self.buf.extend(slice.chunks());
            self.copied = range.clone();
        }
        &self.buf[range.start - self.copied.start..range.end - self.copied.start]
    }
}

fn build(pattern: &str, case_insensitive: bool) -> Result<fancy_regex::Regex, RegexError> {
    fancy_regex::RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .multi_line(true)
        .crlf(true)
        .backtrack_limit(BACKTRACK_LIMIT)
        .build()
        .map_err(RegexError::from_fancy)
}

fn run(
    regex: &fancy_regex::Regex,
    input: RegexInput<'_, str>,
    groups: bool,
) -> Result<Option<Match>, RegexError> {
    if !groups {
        let found = regex.find_input(input).map_err(RegexError::from_fancy)?;
        return Ok(found.map(|m| Match::plain(m.range())));
    }
    let found = regex.captures_input(input).map_err(RegexError::from_fancy)?;
    Ok(found.and_then(|captures| {
        let groups: Vec<_> = (0..captures.len())
            .map(|i| captures.get(i).map(|g| g.range()))
            .collect();
        let range = groups.first()?.clone()?;
        Some(Match { range, groups })
    }))
}

impl FancyLines {
    pub(crate) fn new(p: &Pattern) -> Result<Self, RegexError> {
        let regex = build(p.as_str(), p.case_insensitive())?;
        let facts = syntax::fancy_facts(p.as_str());
        let per_line = p.newline_reach() == Some(0) && !facts.anchors_text_ends;
        let prefilter = facts
            .literal
            .filter(|_| per_line)
            .and_then(|(literal, casei)| literal_regex(&literal, casei || p.case_insensitive()));
        Ok(FancyLines {
            regex,
            pattern: p.clone(),
            bounded: OnceLock::new(),
            prefilter,
            per_line,
            // An assertion at the start sees one character more.
            behind: facts.behind.and_then(|n| n.checked_add(1)),
            ahead: facts.ahead,
        })
    }

    pub(crate) fn group_names(&self) -> Vec<Option<&str>> {
        self.regex.capture_names().collect()
    }

    pub(crate) fn group_count(&self) -> usize {
        self.regex.captures_len()
    }

    /// The trailing always-true assertion forces backtracking to shorter matches when the
    /// automaton would return only a match past the bound.
    fn bounded(&self) -> Result<&fancy_regex::Regex, RegexError> {
        self.bounded
            .get_or_init(|| {
                let (pattern, folded) = (self.pattern.as_str(), self.pattern.case_insensitive());
                // A pattern can end in a comment (`(?x)`), which the line break ends.
                build(&format!("(?:{pattern})(?!(?!))"), folded)
                    .or_else(|_| build(&format!("(?:{pattern}\n)(?!(?!))"), folded))
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn first(
        &self,
        hay: &str,
        at: usize,
        end: usize,
        anchored: bool,
        groups: bool,
    ) -> Result<Option<Match>, RegexError> {
        let input = RegexInput::new(hay).from_pos(at).anchored(anchored);
        match run(&self.regex, input.clone(), groups)? {
            Some(m) if m.range.end > end => run(self.bounded()?, input.range(0..end), groups),
            found => Ok(found),
        }
    }

    /// Each window would have to copy the same unbounded context.
    pub(crate) fn needs_whole_scope(&self) -> bool {
        !self.per_line && (self.behind.is_none() || self.ahead.is_none())
    }

    pub(crate) fn for_each(
        &self,
        text: &Text,
        window: &Window,
        guard: &Guard<'_>,
        each: &mut dyn FnMut(Match) -> bool,
    ) -> Result<(), Stop> {
        if self.per_line {
            self.lines(text, window, guard, each)
        } else {
            self.scope(text, window, guard, each)
        }
    }

    pub(crate) fn anchored(
        &self,
        text: &Text,
        at: Pos,
        window: &Window,
        guard: &Guard<'_>,
        hay: &mut Hay,
    ) -> Result<Option<Match>, Stop> {
        let Window {
            end, near, groups, ..
        } = *window;
        let reach = if self.per_line {
            line_end(text, at)
        } else {
            text.len()
        };
        // A backward search checks starts from right to left inside one match.
        // Use one slice for all of them, so each step can borrow it again.
        let base = self.base(text, window.starts.start, near);
        let stop = self.hay_end(text, reach, end, near);
        guard.allow(stop - base)?;
        let found = self.first(hay.of(text, base..stop), at - base, end - base, true, groups)?;
        Ok(found
            .filter(|m| m.range.start == at - base)
            .map(|m| m.after(base)))
    }

    fn lines(
        &self,
        text: &Text,
        window: &Window,
        guard: &Guard<'_>,
        each: &mut dyn FnMut(Match) -> bool,
    ) -> Result<(), Stop> {
        let Window {
            ref starts,
            end,
            near,
            ..
        } = *window;
        let mut buf = Hay::default();
        let mut first = starts.start;
        while first < starts.end {
            guard.checkpoint()?;
            let mut line = line_start(text, first);
            if let Some(literal) = &self.prefilter {
                // A literal before `first` still makes its line a candidate (a look-behind), one after
                // `end` too (a look-ahead).
                let scan_end = self.hay_end(text, line_end(text, starts.end - 1), end, near);
                let scan = self.base(text, first, near)..scan_end;
                let Some(hit) = find_literal(literal, text, scan, guard)? else {
                    return Ok(());
                };
                let hit_line = line_start(text, hit);
                if hit_line > line {
                    line = hit_line;
                    first = hit_line;
                    if first >= starts.end {
                        return Ok(());
                    }
                }
            }
            let base = if first == line {
                line
            } else {
                self.base(text, first, near)
            };
            let eol = line_end(text, first);
            let stop = self.hay_end(text, eol, end, near);
            guard.allow(stop - base)?;
            let hay = buf.of(text, base..stop);
            if !self.search_hay(hay, base, first, window, guard, each)? {
                return Ok(());
            }
            if eol >= end || eol >= text.len() {
                return Ok(());
            }
            first = eol + 1;
        }
        Ok(())
    }

    fn scope(
        &self,
        text: &Text,
        window: &Window,
        guard: &Guard<'_>,
        each: &mut dyn FnMut(Match) -> bool,
    ) -> Result<(), Stop> {
        let start = window.starts.start;
        let base = self.base(text, start, window.near);
        let stop = self.hay_end(text, text.len(), window.end, window.near);
        guard.allow(stop - base)?;
        let mut buf = Hay::default();
        self.search_hay(buf.of(text, base..stop), base, start, window, guard, each)?;
        Ok(())
    }

    fn search_hay(
        &self,
        hay: &str,
        base: Pos,
        from: Pos,
        window: &Window,
        guard: &Guard<'_>,
        each: &mut dyn FnMut(Match) -> bool,
    ) -> Result<bool, Stop> {
        let mut at = from - base;
        let end = window.end - base;
        while at <= hay.len().min(end) {
            guard.checkpoint()?;
            let Some(m) = self.first(hay, at, end, false, window.groups)? else {
                break;
            };
            at = if m.range.is_empty() {
                next_char(hay.as_bytes(), m.range.end)
            } else {
                m.range.end
            };
            let m = m.after(base);
            if m.range.start >= window.starts.end || !each(m) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn base(&self, text: &Text, from: Pos, near: bool) -> Pos {
        let rope = text.rope();
        let from = from.min(text.len());
        let limit = if self.per_line { line_start(text, from) } else { 0 };
        let back = match self.behind {
            Some(n) => rope.char_to_byte(rope.byte_to_char(from).saturating_sub(n)),
            None if near => text.floor_char_boundary(from.saturating_sub(NEAR)),
            None => limit,
        };
        back.max(limit)
    }

    fn hay_end(&self, text: &Text, reach: Pos, end: Pos, near: bool) -> Pos {
        if end >= reach {
            return reach;
        }
        let rope = text.rope();
        let ahead = match self.ahead {
            Some(n) => {
                let chars = rope.byte_to_char(end).saturating_add(n);
                rope.char_to_byte(chars.min(rope.len_chars()))
            }
            None => reach,
        };
        let ahead = if near {
            ahead.min(text.floor_char_boundary(end.saturating_add(NEAR)))
        } else {
            ahead
        };
        ahead.min(reach)
    }
}

/// Building a full DFA would cost more than the search.
fn literal_regex(literal: &str, case_insensitive: bool) -> Option<RopeRegex> {
    RopeRegex::builder()
        .configure(MetaConfig::new().dfa(false))
        .syntax(Config::new().case_insensitive(case_insensitive))
        .build(&regex_syntax::escape(literal))
        .ok()
}

fn find_literal(
    literal: &RopeRegex,
    text: &Text,
    range: Range<Pos>,
    guard: &Guard<'_>,
) -> Result<Option<Pos>, Stop> {
    if range.start >= range.end {
        return Ok(None);
    }
    let slice = text.rope().byte_slice(..);
    let cursor = GuardedCursor::new(RopeyCursor::at(slice, range.start), guard);
    let found = literal.find(Input::new(cursor).range(range)).map(|m| m.start());
    guard.status()?;
    Ok(found)
}

fn line_start(text: &Text, p: Pos) -> Pos {
    let rope = text.rope();
    rope.line_to_byte(rope.byte_to_line(p.min(text.len())))
}

pub(crate) fn line_end(text: &Text, p: Pos) -> Pos {
    let rope = text.rope();
    let next = rope.byte_to_line(p.min(text.len())) + 1;
    if next >= rope.len_lines() {
        text.len()
    } else {
        rope.line_to_byte(next) - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regex::{CaseMode, Context, Syntax};

    fn lines_of(pattern: &str) -> FancyLines {
        FancyLines::new(&Pattern::compile(pattern, Syntax::Ned, CaseMode::Exact, Context::Buffer).unwrap())
            .unwrap()
    }

    fn spans_in(pattern: &str, text: &str, from: Pos, end: Pos) -> Vec<Range<Pos>> {
        let text = Text::from(text);
        let mut out = Vec::new();
        lines_of(pattern)
            .for_each(
                &text,
                &window(from..text.len() + 1, end),
                &Guard::none(),
                &mut |m| {
                    out.push(m.range);
                    true
                },
            )
            .unwrap();
        out
    }

    fn window(starts: Range<Pos>, end: Pos) -> Window {
        Window {
            starts,
            end,
            near: false,
            groups: false,
        }
    }

    fn anchored(re: &FancyLines, text: &Text, at: Pos, end: Pos) -> Option<Range<Pos>> {
        let window = window(at..at + 1, end);
        re.anchored(text, at, &window, &Guard::none(), &mut Hay::default())
            .unwrap()
            .map(|m| m.range)
    }

    #[test]
    fn look_behind_sees_the_text_before_the_first_line() {
        assert_eq!(spans_in(r"(?<=\s)foo", "x\nfoo\n", 2, 6), vec![2..5]);
        assert_eq!(spans_in(r"(?<=foo\n)bar", "foo\nbar", 4, 7), vec![4..7]);
        assert_eq!(spans_in(r"(?<=a)xy", "ab axy", 4, 6), vec![4..6]);
    }

    #[test]
    fn a_highlight_looks_near_the_shown_text_and_never_cuts_a_character() {
        let text = Text::from(format!("a{}é z", " ".repeat(NEAR - 1)).as_str());
        for (pattern, per_line) in [(r"a(?!.*z)", true), (r"a(?!\s+é\s+z)", false)] {
            let re = lines_of(pattern);
            assert_eq!(re.per_line, per_line);
            for near in [false, true] {
                let mut found = Vec::new();
                let window = Window {
                    near,
                    ..window(0..text.len() + 1, 1)
                };
                re.for_each(&text, &window, &Guard::none(), &mut |m| {
                    found.push(m.range);
                    true
                })
                .unwrap();
                assert_eq!(!found.is_empty(), near, "{pattern}");
            }
        }
    }

    #[test]
    fn an_assertion_of_unbounded_reach_sees_all_the_text_it_can() {
        let bs = "b".repeat(5000);
        let blanks = " ".repeat(5000);
        for (pattern, text, at) in [
            (r"a(?!b+z)", format!("a{bs}z"), 0..1),
            (r"a(?!\s+z)", format!("a{blanks}z"), 0..1),
            (r"(?<!zb+)a", format!("z{bs}a"), 5001..5002),
            (r"(?<!z\s+)a", format!("z{blanks}a"), 5001..5002),
        ] {
            assert!(
                spans_in(pattern, &text, at.start, at.end).is_empty(),
                "{pattern} on its text"
            );
            let other = text.replace('z', "y");
            assert_eq!(
                spans_in(pattern, &other, at.start, at.end),
                vec![at],
                "{pattern} without the z"
            );
        }
    }

    #[test]
    fn a_match_that_looks_ahead_is_cut_at_the_bound() {
        for (pattern, text, end, want) in [
            (r"(?=a)a+", "aaaa", 2, Some(0..2)),
            (r"a+(?=a)", "aaaa", 2, Some(0..2)),
            (r"(?=a)(?:aaa|aa|a)", "aaaa", 2, Some(0..2)),
            (r"(?=a)(?:ab|a)", "ab", 1, Some(0..1)),
            (r"(?=a)a++", "aaaa", 2, None),
            (r"(?=a)a+$", "aaaa", 2, None),
            (r"(?=\s)\s+", "x\n\n\n\n", 3, Some(1..3)),
            ("(?x)(?=a)a+ # to the bound", "aaaa", 2, Some(0..2)),
        ] {
            let spans = spans_in(pattern, text, 0, end);
            assert_eq!(spans, want.iter().cloned().collect::<Vec<_>>(), "{pattern}");
            if let Some(m) = want {
                let found = anchored(&lines_of(pattern), &Text::from(text), m.start, end);
                assert_eq!(found, Some(m), "{pattern}");
            }
        }
    }

    #[test]
    fn cancellation_stops_a_dense_search_within_one_scope() {
        let token = ned_base::CancelToken::detached();
        let text = Text::from("a\n".repeat(1024).as_str());
        let mut hits = 0;
        let result = lines_of(r"a(?=\s)").for_each(
            &text,
            &window(0..text.len(), text.len()),
            &Guard::token(&token),
            &mut |_| {
                hits += 1;
                token.cancel();
                true
            },
        );
        assert_eq!(result, Err(Stop::Halted(super::super::guard::Halt::Cancelled)));
        assert!(hits < 1024);
    }

    #[test]
    fn assertions_see_past_the_end_of_the_matches() {
        assert!(spans_in(r"(?<=a)x$", "axb ax", 0, 2).is_empty());
        assert!(spans_in(r"(?<=a)x\b", "axb ax", 0, 2).is_empty());
        assert!(spans_in(r"(?<=a)x\z", "ax\nax", 0, 2).is_empty());
        assert_eq!(spans_in(r"(?<=a)x$", "axb ax", 0, 6), vec![5..6]);
        let text = Text::from("axb ax");
        let fancy = lines_of(r"(?<=a)x$");
        assert_eq!(anchored(&fancy, &text, 1, 2), None);
        assert_eq!(anchored(&fancy, &text, 5, 6), Some(5..6));
    }
}
