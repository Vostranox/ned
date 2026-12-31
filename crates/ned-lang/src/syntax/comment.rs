// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! When overlapping delimiters, mixed styles or unmatched quotes make a backward
//! scan ambiguous, fall back to the parse state at the comment end.

use ned_base::Pos;

use super::Syntax;
use super::ppss::ParseState;
use super::table::{Class, CommentStyle, Entry, Flags};

#[derive(Clone, Copy, Debug)]
pub(super) struct Unclosed {
    pub stop: Pos,
    /// The nesting depth at the stop, or -1 for a comment that does not nest.
    pub nesting: i64,
    /// The entry of the last character when it may combine with the next one.
    pub last: Option<Entry>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delimiter {
    Char(char),
    StringFence,
    CommentFence,
}

impl Syntax<'_> {
    /// Start inside a comment. `prev` lets a two-character delimiter straddle `from`.
    /// Use nonpositive `nesting` for comments that cannot nest.
    pub(super) fn forw_comment(
        &self,
        mut from: Pos,
        stop: Pos,
        nesting: i64,
        style: CommentStyle,
        prev: Option<Entry>,
    ) -> Result<Pos, Unclosed> {
        let mut nesting = if nesting <= 0 { -1 } else { nesting };
        let mut entry = prev;
        let mut in_middle = entry.is_some() && from < stop;
        loop {
            if !in_middle {
                if from >= stop {
                    let last = entry.filter(|e| {
                        matches!(e.class(), Class::Escape | Class::CharQuote)
                            || e.has(Flags::COMMENT_END_FIRST)
                            || (nesting > 0 && e.has(Flags::COMMENT_START_FIRST))
                    });
                    return Err(Unclosed {
                        stop: from,
                        nesting,
                        last,
                    });
                }
                let e = self.entry(from);
                entry = Some(e);
                let own_style = CommentStyle::of(e.flags(), Flags::NONE);
                if e.class() == Class::CommentEnd && own_style == style {
                    let ends = if e.has(Flags::NESTED) {
                        nesting > 0 && {
                            nesting -= 1;
                            nesting == 0
                        }
                    } else {
                        nesting < 0
                    };
                    if ends {
                        return Ok(self.next(from));
                    }
                }
                if e.class() == Class::CommentFence && style == CommentStyle::FENCE {
                    return Ok(self.next(from));
                }
                if nesting > 0
                    && e.class() == Class::CommentStart
                    && e.has(Flags::NESTED)
                    && own_style == style
                {
                    nesting += 1;
                }
                from = self.next(from);
            }
            in_middle = false;
            let Some(e) = entry else { continue };
            if from < stop && e.has(Flags::COMMENT_END_FIRST) {
                let other = self.entry(from);
                let nested = e.has(Flags::NESTED) || other.has(Flags::NESTED);
                if other.has(Flags::COMMENT_END_SECOND)
                    && CommentStyle::of(e.flags(), other.flags()) == style
                    && (if nested { nesting > 0 } else { nesting < 0 })
                {
                    // Used up, so that its second character cannot also start an ender.
                    entry = None;
                    nesting -= 1;
                    if nesting <= 0 {
                        return Ok(self.next(from));
                    }
                    from = self.next(from);
                    continue;
                }
            }
            if nesting > 0 && from < stop && e.has(Flags::COMMENT_START_FIRST) {
                let other = self.entry(from);
                if CommentStyle::of(other.flags(), e.flags()) == style
                    && other.has(Flags::COMMENT_START_SECOND)
                    && (e.has(Flags::NESTED) || other.has(Flags::NESTED))
                {
                    entry = None;
                    from = self.next(from);
                    nesting += 1;
                }
            }
        }
    }

    /// `end` points to the first character of the ender. Return `None` if it ends no comment.
    pub(super) fn back_comment(&self, end: Pos, stop: Pos, nested: bool, style: CommentStyle) -> Option<Pos> {
        let mut from = end;
        let mut string: Option<Delimiter> = None;
        let mut mismatched_delimiters = false;
        let mut mismatched_comment_end = false;
        let mut comment_start = None;
        let mut nesting = 1;
        let mut later: Option<Entry> = None;
        while from > stop {
            from = self.prev(from);
            let after = later;
            let e = self.entry(from);
            later = Some(e);
            let after_flags = after.map_or(Flags::NONE, Entry::flags);
            let after_has = |flag| after.is_some_and(|a: Entry| a.has(flag));
            let starts_two = e.has(Flags::COMMENT_START_FIRST)
                && after_has(Flags::COMMENT_START_SECOND)
                && style == CommentStyle::of(after_flags, e.flags())
                && (after_has(Flags::NESTED) || e.has(Flags::NESTED)) == nested;
            let mut ends_two = e.has(Flags::COMMENT_END_FIRST) && after_has(Flags::COMMENT_END_SECOND);
            let starts = starts_two || e.class() == Class::CommentStart;
            if from > stop && (ends_two || starts) {
                // A backward scan cannot disambiguate overlapping delimiters like `/*/`.
                let before = self.entry(self.prev(from));
                let overlaps = ((starts || nested)
                    && e.has(Flags::COMMENT_END_SECOND)
                    && before.has(Flags::COMMENT_END_FIRST))
                    || ((ends_two || nested)
                        && e.has(Flags::COMMENT_START_SECOND)
                        && style == CommentStyle::of(e.flags(), after_flags)
                        && before.has(Flags::COMMENT_START_FIRST));
                if overlaps {
                    return self.back_comment_by_parsing(end, nested, style);
                }
            }
            if starts_two && comment_start.is_none() {
                // The first time a starter that may also end comments is met, it counts as a starter.
                ends_two = false;
            }
            let class = if ends_two {
                Class::CommentEnd
            } else if starts_two {
                Class::CommentStart
            } else {
                let class = e.class();
                if class == Class::CommentStart
                    && (style != CommentStyle::of(e.flags(), Flags::NONE) || e.has(Flags::NESTED) != nested)
                {
                    continue;
                }
                class
            };
            if class != Class::CommentEnd && self.char_quoted(from) {
                continue;
            }
            match class {
                Class::String | Class::StringFence | Class::CommentFence => {
                    let delimiter = match class {
                        Class::StringFence => Delimiter::StringFence,
                        Class::CommentFence => Delimiter::CommentFence,
                        _ => Delimiter::Char(self.char_at(from).unwrap_or_default()),
                    };
                    match string {
                        None => string = Some(delimiter),
                        Some(open) if open == delimiter => string = None,
                        Some(_) => mismatched_delimiters = true,
                    }
                }
                Class::CommentStart => {
                    if string.is_some() || mismatched_comment_end || mismatched_delimiters {
                        return self.back_comment_by_parsing(end, nested, style);
                    }
                    if !nested {
                        comment_start = Some(from);
                    } else {
                        nesting -= 1;
                        if nesting <= 0 {
                            return Some(from);
                        }
                    }
                }
                Class::CommentEnd => {
                    let same_nesting = (ends_two && after_has(Flags::NESTED)) || e.has(Flags::NESTED);
                    if CommentStyle::of(e.flags(), Flags::NONE) == style && same_nesting == nested {
                        if nested {
                            nesting += 1;
                        } else {
                            // Anything before this ender would pair with it instead of ours.
                            break;
                        }
                    } else if comment_start.is_some() || self.char_at(from) != Some('\n') {
                        mismatched_comment_end = true;
                    }
                }
                _ => {}
            }
        }
        comment_start
    }

    fn back_comment_by_parsing(&self, end: Pos, nested: bool, style: CommentStyle) -> Option<Pos> {
        let mut start = self.ppss(end).comment_or_string_start.unwrap_or(end);
        let wanted_nesting = if nested { 1 } else { -1 };
        loop {
            let state = self.scan_state(ParseState::default(), start, end);
            let ppss = super::Ppss::of(&state);
            start = end;
            let mut found = None;
            match ppss.comment {
                Some(comment) if comment.emacs_nesting() == wanted_nesting && comment.style == style => {
                    found = ppss.comment_or_string_start;
                }
                Some(_) => {
                    // `end` is inside another comment, which may hold ours: try again inside it.
                    if let Some(other) = ppss.comment_or_string_start {
                        start = self.next(self.next(other));
                    }
                }
                None => {}
            }
            if start >= end {
                return found;
            }
        }
    }

    /// Negative counts scan backwards. The flag says whether all requested comments
    /// were found. A newline that ends no comment counts as whitespace in both directions.
    pub fn forward_comment(&self, from: Pos, count: i64) -> (Pos, bool) {
        if count >= 0 {
            self.forward_comments(from, count)
        } else {
            self.backward_comments(from, count.unsigned_abs())
        }
    }

    fn forward_comments(&self, mut from: Pos, count: i64) -> (Pos, bool) {
        let stop = self.end();
        for _ in 0..count {
            let (class, style, nested) = loop {
                if from >= stop {
                    return (from, false);
                }
                let c = self.char_at(from);
                let e = self.entry(from);
                let mut class = e.class();
                let mut style = CommentStyle::of(e.flags(), Flags::NONE);
                let mut nested = e.has(Flags::NESTED);
                from = self.next(from);
                if from < stop && e.has(Flags::COMMENT_START_FIRST) {
                    let other = self.entry(from);
                    if other.has(Flags::COMMENT_START_SECOND) {
                        class = Class::CommentStart;
                        style = CommentStyle::of(other.flags(), e.flags());
                        nested |= other.has(Flags::NESTED);
                        from = self.next(from);
                    }
                }
                let blank = class == Class::Whitespace || (class == Class::CommentEnd && c == Some('\n'));
                if !blank {
                    break (class, style, nested);
                }
            };
            let style = match class {
                Class::CommentFence => CommentStyle::FENCE,
                Class::CommentStart => style,
                _ => return (self.prev(from), false),
            };
            match self.forw_comment(from, stop, i64::from(nested), style, None) {
                Ok(after) => from = after,
                Err(unclosed) => return (unclosed.stop, false),
            }
        }
        (from, true)
    }

    fn backward_comments(&self, mut from: Pos, count: u64) -> (Pos, bool) {
        for _ in 0..count {
            loop {
                if from <= self.begin() {
                    return (self.begin(), false);
                }
                from = self.prev(from);
                let quoted = self.char_quoted(from);
                let c = self.char_at(from);
                let e = self.entry(from);
                let mut class = e.class();
                let mut style = if class == Class::CommentEnd {
                    CommentStyle::of(e.flags(), Flags::NONE)
                } else {
                    CommentStyle::A
                };
                let mut nested = e.has(Flags::NESTED);
                if from > self.begin() && e.has(Flags::COMMENT_END_SECOND) {
                    let first_at = self.prev(from);
                    let first = self.entry(first_at);
                    if first.has(Flags::COMMENT_END_FIRST) && !self.char_quoted(first_at) {
                        from = first_at;
                        class = Class::CommentEnd;
                        style = CommentStyle::of(first.flags(), e.flags());
                        nested |= first.has(Flags::NESTED);
                    }
                }
                match class {
                    Class::CommentFence => match self.previous_fence(from) {
                        Some(fence) => {
                            from = fence;
                            break;
                        }
                        None => return (self.next(from), false),
                    },
                    Class::CommentEnd => match self.back_comment(from, self.begin(), nested, style) {
                        Some(start) => {
                            from = start;
                            break;
                        }
                        None if c == Some('\n') => {}
                        None => {
                            let mut stop = from;
                            if e.class() != Class::CommentEnd {
                                // `from` is on the first half. Stop past both halves.
                                stop = self.next(stop);
                            }
                            return (self.next(stop), false);
                        }
                    },
                    _ if class != Class::Whitespace || quoted => return (self.next(from), false),
                    _ => {}
                }
            }
        }
        (from, true)
    }

    fn previous_fence(&self, mut from: Pos) -> Option<Pos> {
        while from > self.begin() {
            from = self.prev(from);
            if self.class(from) == Class::CommentFence && !self.char_quoted(from) {
                return Some(from);
            }
        }
        None
    }
}
