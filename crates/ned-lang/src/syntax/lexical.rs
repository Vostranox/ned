// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! C-family lexical corrections apply only to highlighting. Keep lookaround
//! bounded so scans stay linear in the number of characters crossed.
//! C23 and C++14 use `'` in numbers like `0x7f'ff`, where the table would start a literal.

use ned_base::Pos;

use super::Syntax;

/// The longest delimiter of a raw string (C++ [lex.string]: at most 16 characters).
const RAW_DELIMITER_MAX: usize = 16;

const LOOK_BACK: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lexical {
    C,
    Cpp,
}

fn identifier(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The adjacent characters distinguish numbers (including leading-dot fractions) from
/// identifiers and character literal prefixes such as `u8'a'`.
pub(crate) fn digit_separator(before: impl Iterator<Item = char>, after: Option<char>) -> bool {
    if !after.is_some_and(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    let mut number = before
        .take(LOOK_BACK)
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '\'' | '.' | '_'));
    let Some(mut first) = number.next().filter(char::is_ascii_alphanumeric) else {
        return false;
    };
    let mut second = None;
    for c in number {
        second = Some(first);
        first = c;
    }
    first.is_ascii_digit() || (first == '.' && second.is_some_and(|c| c.is_ascii_digit()))
}

impl Lexical {
    pub(crate) fn digit_separator(self, syntax: &Syntax<'_>, pos: Pos) -> bool {
        let mut at = pos;
        let before = std::iter::from_fn(|| {
            if at <= syntax.begin() {
                return None;
            }
            at = syntax.prev(at);
            syntax.char_at(at)
        });
        digit_separator(before, syntax.char_at(syntax.next(pos)))
    }

    /// Return the delimiter length in characters for a raw string opening at this quote.
    pub(crate) fn raw_opener(self, syntax: &Syntax<'_>, pos: Pos) -> Option<usize> {
        if self != Self::Cpp || pos == syntax.begin() || syntax.char_at(pos) != Some('"') {
            return None;
        }
        let r = syntax.prev(pos);
        if syntax.char_at(r) != Some('R') || !prefix_starts_literal(syntax, r) {
            return None;
        }
        let mut at = syntax.next(pos);
        for len in 0..=RAW_DELIMITER_MAX {
            match syntax.char_at(at)? {
                '(' => return Some(len),
                ' ' | ')' | '\\' | '\t' | '\x0b' | '\x0c' | '\n' | '\r' => return None,
                _ => at = syntax.next(at),
            }
        }
        None
    }

    /// Step backwards by character to avoid splitting UTF-8 while comparing delimiters.
    pub(crate) fn raw_closer(self, syntax: &Syntax<'_>, open: Pos, pos: Pos) -> bool {
        let Some(len) = self.raw_opener(syntax, open) else {
            return false;
        };
        let paren = (0..=len).fold(open, |at, _| syntax.next(at));
        let (mut opening, mut closing) = (paren, pos);
        for _ in 0..len {
            opening = syntax.prev(opening);
            closing = syntax.prev(closing);
            if closing <= paren || syntax.char_at(closing) != syntax.char_at(opening) {
                return false;
            }
        }
        let close = syntax.prev(closing);
        close > paren && syntax.char_at(close) == Some(')')
    }

    pub(crate) fn include_opener(self, syntax: &Syntax<'_>, pos: Pos) -> bool {
        let floor = pos.saturating_sub(LOOK_BACK).max(syntax.begin());
        let mut at = syntax.chars().skip_blanks_back(pos, floor);
        for expected in "include".chars().rev() {
            if at <= floor {
                return false;
            }
            at = syntax.prev(at);
            if syntax.char_at(at) != Some(expected) {
                return false;
            }
        }
        at = syntax.chars().skip_blanks_back(at, floor);
        if at <= floor {
            return false;
        }
        at = syntax.prev(at);
        if syntax.char_at(at) != Some('#') {
            return false;
        }
        let start = syntax.chars().skip_blanks_back(at, floor);
        start == syntax.begin() || syntax.char_at(syntax.prev(start)) == Some('\n')
    }

    /// Include the encoding prefix and raw `R` in the literal's byte range to match tree-sitter.
    pub fn prefix_len(self, syntax: &Syntax<'_>, pos: Pos) -> usize {
        let floor = pos.saturating_sub(3).max(syntax.begin());
        let mut start = pos;
        if syntax.char_at(pos) == Some('"') && self.raw_opener(syntax, pos).is_some() {
            start = syntax.prev(pos);
        }
        let encoding = encoding_prefix(syntax, start, floor);
        let first = start - encoding;
        let starts = first == syntax.begin() || !syntax.char_at(syntax.prev(first)).is_some_and(identifier);
        if starts { pos - first } else { 0 }
    }
}

fn encoding_prefix(syntax: &Syntax<'_>, end: Pos, floor: Pos) -> usize {
    let before = |p: Pos, n: usize| {
        let mut at = p;
        for _ in 0..n {
            if at <= floor {
                return None;
            }
            at = syntax.prev(at);
        }
        Some(at)
    };
    if let Some(at) = before(end, 2)
        && syntax.char_at(at) == Some('u')
        && syntax.char_at(syntax.next(at)) == Some('8')
    {
        return 2;
    }
    match before(end, 1).and_then(|at| syntax.char_at(at)) {
        Some('u' | 'U' | 'L') => 1,
        _ => 0,
    }
}

fn prefix_starts_literal(syntax: &Syntax<'_>, r: Pos) -> bool {
    let floor = r.saturating_sub(2).max(syntax.begin());
    let first = r - encoding_prefix(syntax, r, floor);
    first == syntax.begin() || !syntax.char_at(syntax.prev(first)).is_some_and(identifier)
}
