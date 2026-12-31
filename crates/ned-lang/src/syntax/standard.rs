// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Word boundaries are derived from GNU Emacs's `word_boundary_p` in `src/category.c` (GPL-3.0-or-later).
//! Unicode runs come from Emacs's standard table via `tests/vectors/lang/data/unicode-syntax.json`.

use std::cmp::Ordering;
use std::sync::LazyLock;

use regex::Regex;

use super::table::{Class, Entry};
use super::unicode::{NO_SCRIPT, SCRIPT_RUNS, SYNTAX_RUNS};

pub(super) const ASCII: [Entry; 128] = ascii();

const fn ascii() -> [Entry; 128] {
    let mut table = [Entry::new(Class::Punct); 128];
    let whitespace = Entry::new(Class::Whitespace);
    table[b'\t' as usize] = whitespace;
    table[b'\n' as usize] = whitespace;
    table[0x0c] = whitespace;
    table[b'\r' as usize] = whitespace;
    table[b' ' as usize] = whitespace;
    table[b'"' as usize] = Entry::new(Class::String);
    table[b'\\' as usize] = Entry::new(Class::Escape);
    table[b'(' as usize] = Entry::open(')');
    table[b')' as usize] = Entry::close('(');
    table[b'[' as usize] = Entry::open(']');
    table[b']' as usize] = Entry::close('[');
    table[b'{' as usize] = Entry::open('}');
    table[b'}' as usize] = Entry::close('{');
    let word = Entry::new(Class::Word);
    table[b'$' as usize] = word;
    table[b'%' as usize] = word;
    let mut c = 0;
    while c < 128 {
        if (c as u8).is_ascii_alphanumeric() {
            table[c] = word;
        }
        c += 1;
    }
    let symbols = b"&*+-/<=>_|";
    let mut i = 0;
    while i < symbols.len() {
        table[symbols[i] as usize] = Entry::new(Class::Symbol);
        i += 1;
    }
    table
}

pub(super) fn unicode_entry(c: char) -> Entry {
    let code = u32::from(c);
    SYNTAX_RUNS
        .binary_search_by(|&(first, last, _)| range_order(first, last, code))
        .map_or(Entry::new(Class::Word), |i| SYNTAX_RUNS[i].2)
}

fn range_order(first: u32, last: u32, code: u32) -> Ordering {
    if code < first {
        Ordering::Greater
    } else if code > last {
        Ordering::Less
    } else {
        Ordering::Equal
    }
}

fn script(c: char) -> u8 {
    let code = u32::from(c);
    SCRIPT_RUNS
        .binary_search_by(|&(first, last, _)| range_order(first, last, code))
        .map_or(NO_SCRIPT, |i| SCRIPT_RUNS[i].2)
}

/// Within a script, break between Hiragana and Katakana in that order.
/// Across scripts, combining marks and Han followed by kana stay together.
pub fn word_boundary(before: char, after: char) -> bool {
    if before.is_ascii() && after.is_ascii() {
        return false;
    }
    if script(before) == script(after) {
        joins(before, after, Category::Hiragana, Category::Katakana)
    } else {
        !(joins_none(before, after, Category::Combining)
            || joins_none_after(before, after, Category::Combining)
            || joins(before, after, Category::Han, Category::Hiragana)
            || joins(before, after, Category::Han, Category::Katakana))
    }
}

#[derive(Clone, Copy)]
enum Category {
    Combining,
    Han,
    Hiragana,
    Katakana,
}

impl Category {
    fn contains(self, c: char) -> bool {
        let code = u32::from(c);
        match self {
            Self::Combining => {
                matches!(code, 0x300..=0x362 | 0x20d0..=0x20ff) || (!c.is_ascii() && is_nonspacing_mark(c))
            }
            Self::Han => matches!(
                code,
                0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x2ffff | 0x30000..=0x323af
            ),
            Self::Hiragana => matches!(
                code,
                0x3040..=0x309f | 0x30a0 | 0x30fc | 0x1b001..=0x1b11f | 0x1b150..=0x1b152
            ),
            Self::Katakana => matches!(
                code,
                0x3099..=0x309c | 0x30a0..=0x30ff | 0x31f0..=0x31ff | 0x1aff0..=0x1b000 | 0x1b120..=0x1b122
                    | 0x1b164..=0x1b167
            ),
        }
    }
}

/// The categories can overlap. Only characters exclusive to each side form this pair.
fn joins(before: char, after: char, first: Category, second: Category) -> bool {
    first.contains(before) && !first.contains(after) && !second.contains(before) && second.contains(after)
}

/// Whether the pair enters `category`.
fn joins_none(before: char, after: char, category: Category) -> bool {
    !category.contains(before) && category.contains(after)
}

/// Whether the pair leaves `category`.
fn joins_none_after(before: char, after: char, category: Category) -> bool {
    category.contains(before) && !category.contains(after)
}

fn is_nonspacing_mark(c: char) -> bool {
    #[expect(clippy::expect_used, reason = "the pattern is a constant")]
    static MN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{Mn}$").expect("a valid class"));
    MN.is_match(c.encode_utf8(&mut [0; 4]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::table::SyntaxTable;

    #[test]
    fn the_unicode_runs_match_the_dump() {
        let table = SyntaxTable::standard();
        // Twelve non-ASCII probes from `dump-modes.el`, plus U+3000 and U+2192.
        let probes = [
            ('\u{a0}', Class::Whitespace),
            ('«', Class::Punct),
            ('»', Class::Punct),
            ('·', Class::Symbol),
            ('é', Class::Word),
            ('ß', Class::Word),
            ('λ', Class::Word),
            ('中', Class::Word),
            ('あ', Class::Word),
            ('\u{2018}', Class::Punct),
            ('\u{201d}', Class::Punct),
            ('😀', Class::Word),
            ('\u{3000}', Class::Whitespace),
            ('→', Class::Symbol),
        ];
        for (c, class) in probes {
            assert_eq!(table.get(c).class(), class, "{c:?}");
        }
        assert_eq!(table.get('〈').matching(), Some('〉'));
        assert_eq!(table.get('\u{10ffff}').class(), Class::Word);
    }
}
