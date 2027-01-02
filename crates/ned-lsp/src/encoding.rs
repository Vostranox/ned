// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Convert UTF-8 byte offsets to and from LSP positions in the negotiated encoding.
//! ned counts a lone CR as a column, but LSP treats it as a line break. Document sync
//! never sends positions inside a CRLF pair.

use std::ops::Range;

use lsp_types::{Position, PositionEncodingKind};
use ned_base::{ColumnUnit, Pos};
use ned_text::Text;

/// Switch from scanning bytes to rope lookups beyond this distance.
const WALK: usize = 512;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PositionEncoding {
    Utf8,
    /// UTF-16 code units: the protocol's default, for servers that name no encoding.
    #[default]
    Utf16,
    Utf32,
}

impl PositionEncoding {
    /// The encodings ned offers a server, most preferred first.
    pub const OFFERED: [PositionEncoding; 3] = [
        PositionEncoding::Utf8,
        PositionEncoding::Utf16,
        PositionEncoding::Utf32,
    ];

    pub fn kind(self) -> PositionEncodingKind {
        match self {
            PositionEncoding::Utf8 => PositionEncodingKind::UTF8,
            PositionEncoding::Utf16 => PositionEncodingKind::UTF16,
            PositionEncoding::Utf32 => PositionEncodingKind::UTF32,
        }
    }

    pub fn from_kind(kind: &PositionEncodingKind) -> Option<Self> {
        Self::OFFERED
            .into_iter()
            .find(|encoding| encoding.kind() == *kind)
    }

    pub fn negotiated(chosen: Option<&PositionEncodingKind>) -> Self {
        chosen.and_then(Self::from_kind).unwrap_or_default()
    }

    pub fn position(self, text: &Text, p: Pos) -> Position {
        PositionWalker::new(text, self).position(p)
    }

    pub fn range(self, text: &Text, r: Range<Pos>) -> lsp_types::Range {
        let mut walker = PositionWalker::new(text, self);
        let start = walker.position(r.start);
        lsp_types::Range::new(start, walker.position(r.end.max(r.start)))
    }

    /// Clamp to the line end before its break, the start of a split character, or EOF
    /// for a line beyond the text.
    pub fn offset(self, text: &Text, p: Position) -> Pos {
        let text = text.with_cr_lines();
        let rope = text.rope();
        let line = p.line as usize;
        if line >= rope.len_lines() {
            return text.len();
        }
        let start = rope.line_to_byte(line);
        self.column_offset(text, start, p.character as usize)
            .unwrap_or_else(|| text.from_line_col(p.line, p.character, self.unit()))
    }

    pub fn byte_range(self, text: &Text, r: lsp_types::Range) -> Range<Pos> {
        let start = self.offset(text, r.start);
        start..self.offset(text, r.end).max(start)
    }

    /// Edits must identify exact character boundaries. Clamping a cursor is
    /// useful for navigation, but clamping a replacement can erase extra text.
    pub fn edit_range(self, text: &Text, r: lsp_types::Range) -> Option<Range<Pos>> {
        let bytes = self.byte_range(text, r);
        (self.range(text, bytes.clone()) == r).then_some(bytes)
    }

    fn column_offset(self, text: &Text, start: Pos, column: usize) -> Option<Pos> {
        let rope = text.rope();
        let (mut at, mut units, mut after_cr) = (start, 0, false);
        while at < text.len() {
            if at - start > WALK {
                return None;
            }
            let (chunk, chunk_start, _, _) = rope.chunk_at_byte(at);
            for &byte in &chunk.as_bytes()[at - chunk_start..] {
                if byte == b'\n' {
                    return Some(if after_cr { at - 1 } else { at });
                }
                if starts_char(byte) {
                    let width = self.width(byte);
                    if units + width > column {
                        return Some(at);
                    }
                    units += width;
                    after_cr = byte == b'\r';
                }
                at += 1;
            }
        }
        Some(text.len())
    }

    fn width(self, lead: u8) -> usize {
        match self {
            PositionEncoding::Utf8 => match lead {
                0..0x80 => 1,
                0x80..0xE0 => 2,
                0xE0..0xF0 => 3,
                _ => 4,
            },
            PositionEncoding::Utf16 if lead >= 0xF0 => 2,
            PositionEncoding::Utf16 | PositionEncoding::Utf32 => 1,
        }
    }

    fn unit(self) -> ColumnUnit {
        match self {
            PositionEncoding::Utf8 => ColumnUnit::Byte,
            PositionEncoding::Utf16 => ColumnUnit::Utf16,
            PositionEncoding::Utf32 => ColumnUnit::Char,
        }
    }

    fn units(self, bytes: &[u8]) -> usize {
        // A byte at 0xF0 or above starts a character outside the BMP, which UTF-16 writes as two units.
        let chars = || bytes.iter().filter(|b| starts_char(**b));
        match self {
            PositionEncoding::Utf8 => bytes.len(),
            PositionEncoding::Utf32 => chars().count(),
            PositionEncoding::Utf16 => chars().count() + bytes.iter().filter(|b| **b >= 0xF0).count(),
        }
    }
}

/// Reuses the current rope chunk for nearby positions in ascending order.
#[derive(Debug)]
pub struct PositionWalker<'t> {
    text: &'t Text,
    encoding: PositionEncoding,
    /// The rope chunk holding `at` (or ending at it, at the end of the text).
    chunk: &'t str,
    chunk_start: Pos,
    at: Pos,
    line: u32,
    column: u32,
}

impl<'t> PositionWalker<'t> {
    pub fn new(text: &'t Text, encoding: PositionEncoding) -> Self {
        let text = text.with_cr_lines();
        let (chunk, chunk_start, _, _) = text.rope().chunk_at_byte(0);
        Self {
            text,
            encoding,
            chunk,
            chunk_start,
            at: 0,
            line: 0,
            column: 0,
        }
    }

    pub fn position(&mut self, p: Pos) -> Position {
        let p = p.min(self.text.len());
        if p < self.at || p - self.at > WALK {
            self.seek(p);
        } else {
            self.walk(p);
        }
        Position::new(self.line, self.column)
    }

    pub fn inside_crlf(&self) -> bool {
        let at = self.at;
        if at == 0 || at >= self.text.len() {
            return false;
        }
        let offset = at - self.chunk_start;
        let bytes = self.chunk.as_bytes();
        let (before, here) = match (
            offset.checked_sub(1).and_then(|i| bytes.get(i)),
            bytes.get(offset),
        ) {
            (Some(&before), Some(&here)) => (before, here),
            _ => {
                let rope = self.text.rope();
                (rope.byte(at - 1), rope.byte(at))
            }
        };
        before == b'\r' && here == b'\n'
    }

    fn walk(&mut self, p: Pos) {
        while self.at < p {
            if self.at >= self.chunk_start + self.chunk.len() {
                self.load(self.at);
            }
            let end = p.min(self.chunk_start + self.chunk.len());
            let bytes = &self.chunk.as_bytes()[self.at - self.chunk_start..end - self.chunk_start];
            match memchr::memrchr(b'\n', bytes) {
                Some(last) => {
                    let breaks = memchr::memchr_iter(b'\n', &bytes[..=last]).count();
                    self.line = self.line.saturating_add(to_u32(breaks));
                    self.column = to_u32(self.encoding.units(&bytes[last + 1..]));
                }
                None => {
                    let units = to_u32(self.encoding.units(bytes));
                    self.column = self.column.saturating_add(units);
                }
            }
            self.at = end;
        }
    }

    fn seek(&mut self, p: Pos) {
        let rope = self.text.rope();
        let (chunk, chunk_start, _, chunk_line) = rope.chunk_at_byte(p);
        self.chunk = chunk;
        self.chunk_start = chunk_start;
        self.at = p;
        let before = &chunk.as_bytes()[..p - chunk_start];
        if let Some(last) = memchr::memrchr(b'\n', before) {
            let breaks = memchr::memchr_iter(b'\n', &before[..=last]).count();
            self.line = to_u32(chunk_line + breaks);
            self.column = to_u32(self.encoding.units(&before[last + 1..]));
            return;
        }
        self.line = to_u32(chunk_line);
        let start = rope.line_to_byte(chunk_line);
        if p - start <= WALK {
            self.at = start;
            self.column = 0;
            self.load(start);
            self.walk(p);
            return;
        }
        let char_of = |byte: Pos| rope.byte_to_char(byte);
        let column = match self.encoding {
            PositionEncoding::Utf8 => p - start,
            PositionEncoding::Utf32 => char_of(p) - char_of(start),
            PositionEncoding::Utf16 => {
                rope.char_to_utf16_cu(char_of(p)) - rope.char_to_utf16_cu(char_of(start))
            }
        };
        self.column = to_u32(column);
    }

    fn load(&mut self, at: Pos) {
        let (chunk, chunk_start, _, _) = self.text.rope().chunk_at_byte(at);
        self.chunk = chunk;
        self.chunk_start = chunk_start;
    }
}

/// Only UTF-8 continuation bytes (0x80–0xBF) fall below -64 as `i8`.
fn starts_char(byte: u8) -> bool {
    (byte as i8) >= -0x40
}

fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [PositionEncoding; 3] = PositionEncoding::OFFERED;

    fn unit(encoding: PositionEncoding) -> ColumnUnit {
        encoding.unit()
    }

    fn boundaries(s: &str) -> Vec<Pos> {
        (0..=s.len()).filter(|&p| s.is_char_boundary(p)).collect()
    }

    #[test]
    fn offsets_clamp_to_the_line_and_the_text() {
        let text = Text::from("ab\r\ncd😀\nend\rx");
        let at = |line, character| PositionEncoding::Utf16.offset(&text, Position::new(line, character));
        assert_eq!(at(0, 99), 2, "past the end of a CRLF line: before its CR");
        assert_eq!(at(0, 3), 2, "between the CR and the LF: before the CR");
        assert_eq!(at(1, 3), 6, "inside a surrogate pair: the character's start");
        assert_eq!(at(1, 99), 10, "past the end of an LF line: its LF");
        assert_eq!(at(2, 4), 14, "a lone CR ends the line");
        assert_eq!(at(3, 0), 15);
        assert_eq!(at(3, 99), text.len());
        assert_eq!(at(7, 0), text.len(), "past the last line: the end");
        let range = lsp_types::Range::new(Position::new(1, 2), Position::new(0, 1));
        assert_eq!(PositionEncoding::Utf16.byte_range(&text, range), 6..6);
    }

    #[test]
    fn edits_require_exact_positions_in_the_negotiated_encoding() {
        let text = Text::from("a😀\r\nb\rc");
        for enc in ALL {
            for span in [0..0, 1..5, 5..7, 7..9, 9..text.len()] {
                let range = enc.range(&text, span.clone());
                assert_eq!(enc.edit_range(&text, range), Some(span));
            }
            let line = Position::new(1, 0);
            for invalid in [Position::new(0, 12), Position::new(3, 0)] {
                assert_eq!(
                    enc.edit_range(&text, lsp_types::Range::new(invalid, invalid)),
                    None
                );
            }
            assert_eq!(
                enc.edit_range(&text, lsp_types::Range::new(line, Position::default())),
                None
            );
            if enc != PositionEncoding::Utf32 {
                let split = Position::new(0, 2);
                assert_eq!(enc.edit_range(&text, lsp_types::Range::new(split, line)), None);
            }
        }
    }

    #[test]
    fn splitting_and_rejoining_crlf_updates_server_lines_without_touching_snapshots() {
        let mut text = Text::from("a\r\nb\rc\n");
        let encoding = PositionEncoding::Utf16;
        let line = |s: &Text| encoding.position(s, s.len()).line;
        assert_eq!(line(&text), 3);
        let original = text.clone();
        let mut change = ned_text::ChangeSet::builder(text.len());
        change.replace(2..2, "x");
        let undo = change.build().apply(&mut text);
        assert_eq!(line(&text), 4);
        assert_eq!(line(&original), 3);
        undo.apply(&mut text);
        assert_eq!(line(&text), 3);
    }

    #[test]
    fn offsets_agree_with_the_texts_lines_and_columns() {
        let long = format!("{}é\r\n", "x".repeat(2 * WALK));
        let source = format!("fn é() {{\r\n\t😀 = \"中\";\r\n}}\n\nlast\rline\n{long}tail");
        let text = Text::from(source.as_str());
        for encoding in ALL {
            let far = [2 * WALK - 1, 2 * WALK, 2 * WALK + 1, 2 * WALK + 2, 9_999]
                .map(|c| u32::try_from(c).unwrap());
            let expected_text = Text::from(source.replace("last\rline", "last\nline").as_str());
            for line in 0..=expected_text.line_count() + 1 {
                for column in (0..12).chain(far) {
                    let expected = expected_text.from_line_col(line, column, unit(encoding));
                    let got = encoding.offset(&text, Position::new(line, column));
                    assert_eq!(got, expected, "{encoding:?} at {line}:{column}");
                }
            }
        }
    }

    #[test]
    fn the_walker_matches_lookups_in_any_order() {
        let line = "αβγ 😀 tab\t中文 ascii text that runs on for a while\r\n";
        let mut source = String::new();
        for i in 0..400 {
            source.push_str(&line[..line.len() - (i % 7) * 2]);
            if i % 50 == 0 {
                source.push_str(&"long ".repeat(300));
                source.push('\n');
            }
        }
        let text = Text::from(source.as_str());
        let points = boundaries(&source);
        for encoding in ALL {
            let mut walker = PositionWalker::new(&text, encoding);
            for (i, &p) in points.iter().enumerate().step_by(37) {
                let (line, column) = text.to_line_col(p, unit(encoding));
                assert_eq!(
                    walker.position(p),
                    Position::new(line, column),
                    "{encoding:?} at {p}"
                );
                let back = points[(i * 7919) % points.len()];
                let (line, column) = text.to_line_col(back, unit(encoding));
                assert_eq!(
                    walker.position(back),
                    Position::new(line, column),
                    "{encoding:?} at {back}"
                );
            }
        }
    }
}
