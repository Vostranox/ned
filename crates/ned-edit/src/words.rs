// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Word boundaries are gaps between graphemes.

use std::ops::Range;
use std::sync::LazyLock;

use ned_base::Pos;
use ned_lang::syntax::{CharCursor, Class, SyntaxTable, standard::word_boundary};
use regex::Regex;

use crate::motion::{TextSyntax, next_cluster, prev_cluster};
use crate::subword;

ned_core::option_enum! {
    /// How ordinary word motions and edits divide text.
    pub(crate) enum WordStyle {
        Emacs = "emacs",
        Vim = "vim",
        Helix = "helix",
        Whitespace = "whitespace",
    }
}

ned_core::declare_options! {
    /// How word commands divide text.
    /// `emacs` follows the language syntax table. `vim` and `helix` also stop at punctuation and line
    /// boundaries. `whitespace` keeps each nonblank run together.
    pub(crate) WORD_STYLE: WordStyle = "editing.word_style", default WordStyle::Emacs,
        scopes GLOBAL, flags PERSIST, example WordStyle::Vim;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Word,
    BigWord,
    Symbol,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edge {
    Start,
    End,
}

impl Edge {
    pub(crate) fn along(n: i64) -> Self {
        if n < 0 { Self::Start } else { Self::End }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Category {
    Gap,
    Identifier,
    Punctuation,
    VimClass(u16),
    Other,
}

fn helix_punctuation(c: char) -> bool {
    #[expect(clippy::expect_used, reason = "the Unicode categories are constant")]
    static PUNCT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\p{P}\p{Sm}\p{Sc}\p{Sk}]").expect("valid Unicode categories"));
    if c.is_ascii() {
        c.is_ascii_punctuation()
    } else {
        PUNCT.is_match(c.encode_utf8(&mut [0; 4]))
    }
}

pub(crate) struct WordScan<'a> {
    pub(crate) chars: CharCursor<'a>,
    table: &'a SyntaxTable,
    style: WordStyle,
    kind: Kind,
    subwords: bool,
}

impl<'a> WordScan<'a> {
    pub(crate) fn new(syntax: &'a TextSyntax, kind: Kind) -> Self {
        Self {
            chars: CharCursor::new(&syntax.text),
            table: &syntax.lang().syntax.table,
            style: syntax.word_style,
            kind,
            subwords: syntax.subwords && kind == Kind::Word && syntax.word_style != WordStyle::Whitespace,
        }
    }

    fn category(&self, c: char) -> Category {
        use Category::{Gap, Identifier, Other, Punctuation};
        if self.kind == Kind::Symbol {
            return if matches!(self.table.get(c).class(), Class::Word | Class::Symbol) {
                Identifier
            } else {
                Gap
            };
        }
        if self.kind == Kind::Word && self.style == WordStyle::Emacs {
            return if self.table.get(c).class() == Class::Word {
                Identifier
            } else {
                Gap
            };
        }
        if c.is_whitespace() {
            Gap
        } else if self.kind == Kind::BigWord || self.style == WordStyle::Whitespace {
            Other
        } else if self.style == WordStyle::Vim && !c.is_ascii() {
            match crate::word_classes::class(c) {
                0 => Gap,
                1 => Punctuation,
                2 => Identifier,
                n => Category::VimClass(n),
            }
        } else if c.is_alphanumeric() || c == '_' {
            Identifier
        } else if self.style == WordStyle::Vim || helix_punctuation(c) {
            Punctuation
        } else {
            Other
        }
    }

    pub(crate) fn in_run(&self, at: Pos) -> bool {
        self.chars
            .at(at)
            .is_some_and(|c| self.category(c) != Category::Gap)
    }

    pub(crate) fn boundary(&self, left: char, right: char, at: Pos, edge: Edge) -> bool {
        let a = self.category(left);
        let b = self.category(right);
        if a != b {
            return (if edge == Edge::Start { b } else { a }) != Category::Gap;
        }
        a == Category::Identifier
            && self.kind == Kind::Word
            && ((self.style == WordStyle::Emacs && word_boundary(left, right))
                || (self.subwords
                    && subword::hump(left, right, || self.chars.at(next_cluster(&self.chars, at)))))
    }

    /// Seeks strictly past the starting gap unless `n` is zero. Counts saturate at the text edges.
    pub(crate) fn seek(&self, at: Pos, n: i64, edge: Edge) -> Pos {
        self.seek_within(at, n, edge, 0..self.chars.len())
    }

    pub(crate) fn seek_within(&self, mut at: Pos, n: i64, edge: Edge, bounds: Range<Pos>) -> Pos {
        let forward = n > 0;
        let limit = if forward { bounds.end } else { bounds.start };
        at = at.clamp(bounds.start, bounds.end);
        for _ in 0..n.unsigned_abs() {
            if at == limit {
                break;
            }
            at = self.step(at, forward, edge, limit);
        }
        at
    }

    fn step(&self, mut at: Pos, forward: bool, edge: Edge, limit: Pos) -> Pos {
        let helix = self.kind != Kind::Symbol && self.style == WordStyle::Helix;
        let vim = self.kind != Kind::Symbol && self.style == WordStyle::Vim;
        if helix {
            while at != limit {
                let pos = if forward { at } else { self.chars.prev(at) };
                if self.chars.at(pos) != Some('\n') {
                    break;
                }
                at = if forward {
                    self.chars.next(at).min(limit)
                } else {
                    pos.max(limit)
                };
            }
        }
        if at == limit {
            return at;
        }
        // The first gap is strictly beyond point even when Lua placed point inside a grapheme.
        let mut right = if forward {
            next_cluster(&self.chars, at)
        } else {
            prev_cluster(&self.chars, at)
        };
        let mut left = prev_cluster(&self.chars, right);
        while if forward { right < limit } else { right > limit } {
            let (Some(before), Some(after)) = (self.chars.at(left), self.chars.at(right)) else {
                return limit;
            };
            let incoming = if forward { after } else { before };
            if (vim && before == '\n' && after == '\n' && (!forward || edge == Edge::Start))
                || (helix && incoming == '\n')
                || self.boundary(before, after, right, edge)
            {
                return right;
            }
            (left, right) = if forward {
                (right, next_cluster(&self.chars, right))
            } else {
                (prev_cluster(&self.chars, left), left)
            };
        }
        limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Edge::{End, Start};
    use Kind::{Symbol, Word};
    use WordStyle::{Emacs, Helix, Vim, Whitespace};

    // Each bar marks the gap reached by one more motion from that end of the text.
    fn stops(marked: &str, style: WordStyle, subwords: bool, kind: Kind, edge: Edge, n: i64) {
        let mut expected = Vec::new();
        let mut text = String::new();
        for c in marked.chars() {
            if c == '|' {
                expected.push(text.len());
            } else {
                text.push(c);
            }
        }
        let mut syntax = TextSyntax::plain(&text);
        syntax.word_style = style;
        syntax.subwords = subwords;
        let scan = WordScan::new(&syntax, kind);
        let origin = if n > 0 {
            0
        } else {
            expected.reverse();
            text.len()
        };
        let mut at = origin;
        for (i, want) in expected.into_iter().enumerate() {
            at = scan.seek(at, n, edge);
            assert_eq!(at, want, "{marked:?}, {style:?}, step {i}");
            assert_eq!(scan.seek(origin, (i as i64 + 1) * n, edge), want);
        }
        assert_eq!(at, if n > 0 { text.len() } else { 0 });
        assert_eq!(scan.seek(at, n, edge), at);
    }

    #[test]
    fn identifiers_humps_and_graphemes() {
        stops("foo|Bar| HTTP|Server| x2|Y| é|Été|", Emacs, true, Word, End, 1);
        stops("|foo|Bar |HTTP|Server |x2|Y |é|Été", Emacs, true, Word, Start, -1);
        stops("e\u{301}|Mail| HTTP|Server_id|", Vim, true, Word, End, 1);
        stops("a|中文| xyz|", Emacs, false, Word, End, 1);
        stops("a|漢字|あい|カナ|", Vim, false, Word, Start, 1);
        stops("a|::|👩‍💻|→！|b|", Helix, false, Word, End, 1);
        stops("a|::|👩‍💻|→！|b|", Vim, false, Word, End, 1);
        for style in [Emacs, Vim, Helix, Whitespace] {
            stops("HTTPServer_id|.fooBar|", style, true, Symbol, End, 1);
            stops("|HTTPServer_id.|fooBar", style, true, Symbol, Start, -1);
        }
        stops("HTTPServer_id/fooBar|", Whitespace, true, Word, End, 1);
    }

    #[test]
    fn huge_line_and_saturated_counts() {
        let prefix = "a".repeat(1024 * 1024);
        let text = format!("{prefix}Bar::baz");
        let mut syntax = TextSyntax::plain(&text);
        syntax.subwords = true;
        let scan = WordScan::new(&syntax, Word);
        assert_eq!(scan.seek(0, 1, End), prefix.len());
        assert_eq!(scan.seek(prefix.len(), -1, Start), 0);
        assert_eq!(scan.seek(0, i64::MAX, End), text.len());
        assert_eq!(scan.seek(text.len(), i64::MIN, Start), 0);
        assert_eq!(scan.seek(5, 0, Start), 5);
    }
}
