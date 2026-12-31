// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Cache the last rope chunk to avoid a tree lookup per character.
//! CRLF reads as one `\n` starting at the CR. Scans treat a position between
//! the bytes as the CR's position. A lone CR is an ordinary character.

use std::cell::Cell;

use ned_base::Pos;
use ned_text::Text;

#[derive(Clone, Copy)]
struct Chunk<'a> {
    start: Pos,
    text: &'a str,
}

impl Chunk<'_> {
    fn end(&self) -> Pos {
        self.start + self.text.len()
    }
}

/// Byte positions must lie on character boundaries.
pub struct CharCursor<'a> {
    text: &'a Text,
    /// Cache the length to avoid summing ropey's root children per character.
    len: Pos,
    chunk: Cell<Chunk<'a>>,
}

impl<'a> CharCursor<'a> {
    pub fn new(text: &'a Text) -> Self {
        Self {
            text,
            len: text.len(),
            chunk: Cell::new(Chunk { start: 0, text: "" }),
        }
    }

    #[inline]
    pub fn text(&self) -> &'a Text {
        self.text
    }

    #[inline]
    pub fn len(&self) -> Pos {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn chunk_at(&self, pos: Pos) -> Chunk<'a> {
        let cached = self.chunk.get();
        if pos >= cached.start && pos < cached.end() {
            return cached;
        }
        let (text, start, _, _) = self.text.rope().chunk_at_byte(pos);
        let chunk = Chunk { start, text };
        self.chunk.set(chunk);
        chunk
    }

    #[inline]
    pub fn at(&self, pos: Pos) -> Option<char> {
        self.at_and_next(pos).map(|(c, _)| c)
    }

    #[inline]
    pub fn at_and_next(&self, pos: Pos) -> Option<(char, Pos)> {
        if pos >= self.len {
            return None;
        }
        let chunk = self.chunk_at(pos);
        let i = pos - chunk.start;
        let bytes = chunk.text.as_bytes();
        let byte = bytes[i];
        if byte.is_ascii() {
            if byte == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                return Some(('\n', pos + 2));
            }
            return Some((char::from(byte), pos + 1));
        }
        let c = chunk.text[i..].chars().next()?;
        Some((c, pos + c.len_utf8()))
    }

    #[inline]
    pub fn before(&self, pos: Pos) -> Option<char> {
        if pos == 0 || pos > self.len {
            return None;
        }
        let chunk = self.chunk_at(pos - 1);
        let i = pos - chunk.start;
        let bytes = chunk.text.as_bytes();
        let byte = bytes[i - 1];
        if byte.is_ascii() {
            if byte == b'\r' && bytes.get(i) == Some(&b'\n') {
                return self.before(pos - 1);
            }
            return Some(char::from(byte));
        }
        chunk.text[..i].chars().next_back()
    }

    #[inline]
    pub fn next(&self, pos: Pos) -> Pos {
        if pos >= self.len {
            return pos;
        }
        let chunk = self.chunk_at(pos);
        let i = pos - chunk.start;
        let bytes = chunk.text.as_bytes();
        match bytes[i] {
            b'\r' if bytes.get(i + 1) == Some(&b'\n') => pos + 2,
            lead => pos + utf8_width(lead),
        }
    }

    #[inline]
    pub fn prev(&self, pos: Pos) -> Pos {
        if pos == 0 || pos > self.len {
            return pos;
        }
        // Chunks never split a character or a CRLF pair: its bytes all lie in the chunk of its last byte.
        let chunk = self.chunk_at(pos - 1);
        let bytes = chunk.text.as_bytes();
        let mut i = pos - 1 - chunk.start;
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            return self.prev(pos - 1);
        }
        if bytes[i] == b'\n' && i > 0 && bytes[i - 1] == b'\r' {
            return chunk.start + i - 1;
        }
        while i > 0 && bytes[i] & 0xC0 == 0x80 {
            i -= 1;
        }
        chunk.start + i
    }

    /// Round up to a character boundary, treating CRLF as one character.
    pub fn ceil_char(&self, pos: Pos) -> Pos {
        if pos >= self.len {
            return self.len;
        }
        let chunk = self.chunk_at(pos);
        let bytes = chunk.text.as_bytes();
        let mut i = pos - chunk.start;
        // Chunks never split a character, so its continuation bytes end in this chunk.
        while i < bytes.len() && bytes[i] & 0xC0 == 0x80 {
            i += 1;
        }
        let at = chunk.start + i;
        if self.snap(at) == at { at } else { at + 1 }
    }

    #[inline]
    pub fn crlf_at(&self, pos: Pos) -> bool {
        self.at_and_next(pos) == Some(('\n', pos + 2))
    }

    /// Move a position inside CRLF back to the CR.
    #[inline]
    pub fn snap(&self, pos: Pos) -> Pos {
        if pos == 0 || pos >= self.len {
            return pos.min(self.len);
        }
        let chunk = self.chunk_at(pos - 1);
        let i = pos - 1 - chunk.start;
        let bytes = chunk.text.as_bytes();
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            pos - 1
        } else {
            pos
        }
    }

    #[inline]
    pub fn skip_blanks(&self, mut pos: Pos) -> Pos {
        while matches!(self.at(pos), Some(' ' | '\t')) {
            pos += 1;
        }
        pos
    }

    #[inline]
    pub fn skip_blanks_back(&self, mut pos: Pos, floor: Pos) -> Pos {
        while pos > floor && matches!(self.before(pos), Some(' ' | '\t')) {
            pos -= 1;
        }
        pos
    }

    pub fn line_start(&self, pos: Pos) -> Pos {
        self.text.line_range(self.text.line_of(pos)).start
    }

    pub(crate) fn indentation_of(&self, pos: Pos) -> Pos {
        self.skip_blanks(self.line_start(pos))
    }

    pub fn line_end(&self, pos: Pos) -> Pos {
        self.text.line_range(self.text.line_of(pos)).end
    }

    pub fn next_line_start(&self, pos: Pos) -> Pos {
        self.text.line_range(self.text.line_of(pos) + 1).start
    }

    /// Search `from..to` by chunk to avoid a rope lookup per line.
    pub fn find_line_start(&self, from: Pos, to: Pos, mut accept: impl FnMut(Pos) -> bool) -> Option<Pos> {
        let to = to.min(self.len);
        if from < to
            && self.snap(from) == from
            && (from == 0 || self.before(from) == Some('\n'))
            && accept(from)
        {
            return Some(from);
        }
        let mut pos = from;
        while pos < to {
            let chunk = self.chunk_at(pos);
            match chunk.text[pos - chunk.start..].find('\n') {
                Some(lf) => {
                    let start = pos + lf + 1;
                    if start >= to {
                        return None;
                    }
                    if accept(start) {
                        return Some(start);
                    }
                    pos = start;
                }
                None => pos = chunk.end(),
            }
        }
        None
    }

    pub fn rfind_line_start(&self, from: Pos, to: Pos, mut accept: impl FnMut(Pos) -> bool) -> Option<Pos> {
        let mut end = to.min(self.len);
        while end > from {
            let chunk = self.chunk_at(end - 1);
            match chunk.text[..end - chunk.start].rfind('\n') {
                Some(lf) => {
                    let start = chunk.start + lf + 1;
                    if start < from {
                        return None;
                    }
                    if start < to && accept(start) {
                        return Some(start);
                    }
                    end = chunk.start + lf;
                }
                None => end = chunk.start,
            }
        }
        (from == 0 && to > 0 && accept(0)).then_some(0)
    }

    pub fn string(&self, from: Pos, to: Pos) -> String {
        self.text.slice(from..to).to_string()
    }
}

#[inline]
fn utf8_width(lead: u8) -> usize {
    match lead {
        0x00..0x80 => 1,
        0xC0..0xE0 => 2,
        0xE0..0xF0 => 3,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_over_multibyte_characters_across_chunks() {
        let source: String = "aé中😀\n".repeat(400);
        let text = Text::from(source.as_str());
        let cursor = CharCursor::new(&text);
        let mut pos = 0;
        let mut forward = Vec::new();
        while let Some(c) = cursor.at(pos) {
            forward.push(c);
            pos = cursor.next(pos);
        }
        assert_eq!(forward.iter().collect::<String>(), source);
        let mut backward = Vec::new();
        while let Some(c) = cursor.before(pos) {
            backward.push(c);
            pos = cursor.prev(pos);
        }
        backward.reverse();
        assert_eq!(backward, forward);
        assert_eq!(cursor.at(text.len()), None);
        assert_eq!(cursor.before(0), None);
    }

    #[test]
    fn a_crlf_pair_is_one_line_break() {
        let text = Text::from("a\r\n\r\nb\rc");
        let cursor = CharCursor::new(&text);
        let mut pos = 0;
        let mut forward = Vec::new();
        while let Some((c, next)) = cursor.at_and_next(pos) {
            assert_eq!(cursor.next(pos), next);
            forward.push((pos, c));
            pos = next;
        }
        assert_eq!(
            forward,
            [(0, 'a'), (1, '\n'), (3, '\n'), (5, 'b'), (6, '\r'), (7, 'c')]
        );
        let mut backward = Vec::new();
        while let Some(c) = cursor.before(pos) {
            pos = cursor.prev(pos);
            backward.push((pos, c));
        }
        backward.reverse();
        assert_eq!(backward, forward);
        assert_eq!(cursor.at(2), Some('\n'));
        assert_eq!(cursor.next(2), 3);
        assert_eq!(cursor.prev(2), 0);
        assert_eq!(cursor.before(2), Some('a'));
        assert_eq!(cursor.snap(2), 1);
        assert_eq!((cursor.snap(1), cursor.snap(3), cursor.snap(7)), (1, 3, 7));
    }

    #[test]
    fn line_starts_are_found_both_ways() {
        let source = "(a\nb\n(c\r\n(d\n".repeat(300);
        let text = Text::from(source.as_str());
        let cursor = CharCursor::new(&text);
        let open = |p: Pos| cursor.at(p) == Some('(');
        let starts: Vec<Pos> = (0..text.line_count())
            .map(|l| text.line_range(l).start)
            .filter(|&p| open(p))
            .collect();
        for pos in [0, 1, 3, 5, 6, 9, 10, 2000, source.len() - 1, source.len()] {
            let next = starts.iter().copied().find(|&s| s >= pos);
            let prev = starts.iter().copied().rev().find(|&s| s < pos);
            assert_eq!(
                cursor.find_line_start(pos, text.len(), open),
                next,
                "next from {pos}"
            );
            assert_eq!(cursor.rfind_line_start(0, pos, open), prev, "prev from {pos}");
        }
        assert_eq!(cursor.rfind_line_start(6, 12, open), Some(9));
        assert_eq!(cursor.rfind_line_start(10, 12, open), None);
        assert_eq!(cursor.find_line_start(1, 5, open), None);
        assert_eq!(cursor.find_line_start(1, 6, open), Some(5));
    }
}
