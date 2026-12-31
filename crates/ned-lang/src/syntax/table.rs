// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Emacs syntax descriptors (`. 124b`, `(]`, `> b`) give the class, then the
//! matching character or a space, then flags. Spaces among flags are ignored.
//! Flags `1` and `2` mark the halves of a comment opener, `3` and `4` its closer.
//! `b` and `c` select comment styles, `n` allows nesting and `p` marks a prefix.

use std::fmt;

use ned_base::{ErrorKind, Kinded};
use thiserror::Error;

use super::standard;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Class {
    Whitespace,
    Punct,
    Word,
    /// `_`: part of symbols (sexps), not of words.
    Symbol,
    Open,
    Close,
    Prefix,
    String,
    /// `$`: a paired delimiter (TeX math, Python's backquote).
    PairedDelimiter,
    Escape,
    CharQuote,
    CommentStart,
    CommentEnd,
    /// `@` inherits the standard table's entry.
    Inherit,
    /// `!`: a generic comment delimiter; any comment fence ends it.
    CommentFence,
    /// `|`: a generic string delimiter; any string fence ends it.
    StringFence,
}

impl Class {
    fn from_designator(c: char) -> Option<Self> {
        Some(match c {
            ' ' | '-' => Self::Whitespace,
            '.' => Self::Punct,
            'w' => Self::Word,
            '_' => Self::Symbol,
            '(' => Self::Open,
            ')' => Self::Close,
            '\'' => Self::Prefix,
            '"' => Self::String,
            '$' => Self::PairedDelimiter,
            '\\' => Self::Escape,
            '/' => Self::CharQuote,
            '<' => Self::CommentStart,
            '>' => Self::CommentEnd,
            '@' => Self::Inherit,
            '!' => Self::CommentFence,
            '|' => Self::StringFence,
            _ => return None,
        })
    }

    pub const fn designator(self) -> char {
        match self {
            Self::Whitespace => ' ',
            Self::Punct => '.',
            Self::Word => 'w',
            Self::Symbol => '_',
            Self::Open => '(',
            Self::Close => ')',
            Self::Prefix => '\'',
            Self::String => '"',
            Self::PairedDelimiter => '$',
            Self::Escape => '\\',
            Self::CharQuote => '/',
            Self::CommentStart => '<',
            Self::CommentEnd => '>',
            Self::Inherit => '@',
            Self::CommentFence => '!',
            Self::StringFence => '|',
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Flags(u8);

impl Flags {
    pub const NONE: Self = Self(0);
    pub const COMMENT_START_FIRST: Self = Self(1);
    pub const COMMENT_START_SECOND: Self = Self(1 << 1);
    pub const COMMENT_END_FIRST: Self = Self(1 << 2);
    pub const COMMENT_END_SECOND: Self = Self(1 << 3);
    pub const PREFIX: Self = Self(1 << 4);
    pub const STYLE_B: Self = Self(1 << 5);
    pub const NESTED: Self = Self(1 << 6);
    pub const STYLE_C: Self = Self(1 << 7);

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[inline]
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    fn from_designator(c: char) -> Option<Self> {
        Some(match c {
            '1' => Self::COMMENT_START_FIRST,
            '2' => Self::COMMENT_START_SECOND,
            '3' => Self::COMMENT_END_FIRST,
            '4' => Self::COMMENT_END_SECOND,
            'p' => Self::PREFIX,
            'b' => Self::STYLE_B,
            'n' => Self::NESTED,
            'c' => Self::STYLE_C,
            _ => return None,
        })
    }
}

/// Styles let comment syntaxes coexist. In C, `/* */` is style a and
/// `//` through newline is style b.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CommentStyle(u8);

impl CommentStyle {
    pub const A: Self = Self(0);
    pub const FENCE: Self = Self(u8::MAX);

    /// For two-character delimiters, `c` on either character counts but `b` only on `own`.
    #[inline]
    pub const fn of(own: Flags, other: Flags) -> Self {
        let b = own.contains(Flags::STYLE_B) as u8;
        let c = (own.contains(Flags::STYLE_C) || other.contains(Flags::STYLE_C)) as u8;
        Self(b | (c << 1))
    }

    /// The style number is 0 for a, 1 for b, 2 for c, 3 for both, and
    /// `None` for a comment fence.
    pub const fn number(self) -> Option<u8> {
        if self.0 == Self::FENCE.0 {
            None
        } else {
            Some(self.0)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Entry {
    class: Class,
    flags: Flags,
    matching: Option<char>,
}

impl Entry {
    #[inline]
    pub const fn new(class: Class) -> Self {
        Self {
            class,
            flags: Flags::NONE,
            matching: None,
        }
    }

    pub const fn open(closer: char) -> Self {
        Self::new(Class::Open).with_matching(closer)
    }

    pub const fn close(opener: char) -> Self {
        Self::new(Class::Close).with_matching(opener)
    }

    #[must_use]
    pub const fn with_matching(self, matching: char) -> Self {
        Self {
            matching: Some(matching),
            ..self
        }
    }

    #[must_use]
    pub const fn with_flags(self, flags: Flags) -> Self {
        Self {
            flags: self.flags.union(flags),
            ..self
        }
    }

    pub fn parse(descriptor: &str) -> Result<Self, DescriptorError> {
        let bad = || DescriptorError(descriptor.to_owned());
        let mut chars = descriptor.chars();
        let class = chars.next().and_then(Class::from_designator).ok_or_else(bad)?;
        let mut entry = Self::new(class);
        if let Some(matching) = chars.next().filter(|&c| c != ' ') {
            entry.matching = Some(matching);
        }
        for c in chars.filter(|&c| c != ' ') {
            entry.flags = entry.flags.union(Flags::from_designator(c).ok_or_else(bad)?);
        }
        Ok(entry)
    }

    #[inline]
    pub const fn class(self) -> Class {
        self.class
    }

    #[inline]
    pub const fn flags(self) -> Flags {
        self.flags
    }

    #[inline]
    pub const fn matching(self) -> Option<char> {
        self.matching
    }

    #[inline]
    pub const fn has(self, flag: Flags) -> bool {
        self.flags.contains(flag)
    }
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let flags: String = [
            (Flags::COMMENT_START_FIRST, '1'),
            (Flags::COMMENT_START_SECOND, '2'),
            (Flags::COMMENT_END_FIRST, '3'),
            (Flags::COMMENT_END_SECOND, '4'),
            (Flags::PREFIX, 'p'),
            (Flags::STYLE_B, 'b'),
            (Flags::NESTED, 'n'),
            (Flags::STYLE_C, 'c'),
        ]
        .iter()
        .filter(|(flag, _)| self.has(*flag))
        .map(|&(_, c)| c)
        .collect();
        write!(f, "{}", self.class.designator())?;
        match self.matching {
            Some(m) => write!(f, "{m}{flags}"),
            None if flags.is_empty() => Ok(()),
            None => write!(f, " {flags}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("invalid syntax descriptor {0:?}")]
pub struct DescriptorError(pub String);

impl Kinded for DescriptorError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxTable {
    ascii: [Entry; 128],
    /// Explicit entries above ASCII, sorted by character.
    extra: Vec<(char, Entry)>,
}

impl SyntaxTable {
    pub fn standard() -> Self {
        Self {
            ascii: standard::ASCII,
            extra: Vec::new(),
        }
    }

    /// Apply each descriptor to every character in its paired string, in order.
    pub fn with_entries<'d>(
        entries: impl IntoIterator<Item = (&'d str, &'d str)>,
    ) -> Result<Self, DescriptorError> {
        let mut table = Self::standard();
        for (chars, descriptor) in entries {
            let entry = Entry::parse(descriptor)?;
            for c in chars.chars() {
                table.set(c, entry);
            }
        }
        Ok(table)
    }

    pub fn set(&mut self, c: char, entry: Entry) {
        if c.is_ascii() {
            self.ascii[c as usize] = if entry.class() == Class::Inherit {
                standard::ASCII[c as usize]
            } else {
                entry
            };
            return;
        }
        match self.extra.binary_search_by_key(&c, |&(k, _)| k) {
            Ok(i) if entry.class() == Class::Inherit => {
                self.extra.remove(i);
            }
            Err(_) if entry.class() == Class::Inherit => {}
            Ok(i) => self.extra[i].1 = entry,
            Err(i) => self.extra.insert(i, (c, entry)),
        }
    }

    #[inline]
    pub fn get(&self, c: char) -> Entry {
        if c.is_ascii() {
            return self.ascii[c as usize];
        }
        self.get_above_ascii(c)
    }

    fn get_above_ascii(&self, c: char) -> Entry {
        match self.extra.binary_search_by_key(&c, |&(k, _)| k) {
            Ok(i) => self.extra[i].1,
            Err(_) => standard::unicode_entry(c),
        }
    }
}

impl Default for SyntaxTable {
    fn default() -> Self {
        Self::standard()
    }
}
