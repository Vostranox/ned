// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Limit the resolved text in bytes so a progress line counts once regardless of redraws.

use super::batch::{Decoder, Mark, TextBatch};
use super::sgr::RichDecoder;

const PIECE: usize = 64 * 1024;

pub struct ShownText {
    decoder: RichDecoder,
    batch: TextBatch,
    text: String,
    line: usize,
    /// Earliest byte changed since the last incremental update.
    changed: usize,
    /// The current line was drawn again after a `\r`: its trailing spaces are padding.
    redrawn: bool,
    limit: usize,
    tail: bool,
    cut: bool,
}

impl std::fmt::Debug for ShownText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShownText")
            .field("text", &self.text)
            .field("cut", &self.cut)
            .finish_non_exhaustive()
    }
}

impl ShownText {
    pub fn new(limit: usize) -> Self {
        ShownText {
            decoder: RichDecoder::default(),
            batch: TextBatch::default(),
            text: String::new(),
            line: 0,
            changed: 0,
            redrawn: false,
            limit,
            tail: false,
            cut: false,
        }
    }

    /// A live log that keeps decoding after filling `limit`, dropping the oldest text.
    pub fn tail(limit: usize) -> Self {
        Self {
            tail: true,
            ..Self::new(limit)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Returns the displayed text and whether it was truncated.
    pub fn of(bytes: &[u8], limit: usize) -> (String, bool) {
        let mut shown = ShownText::new(limit);
        for piece in bytes.chunks(PIECE) {
            shown.push(piece);
            if shown.cut {
                break;
            }
        }
        shown.finish()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.push_with_lines(bytes, |_| {});
    }

    /// Like [`Self::push`], reporting each completed line before a newline, redraw or
    /// tail truncation can hide it. An unterminated last line stays in [`Self::finish`].
    pub fn push_with_lines(&mut self, bytes: &[u8], line: impl FnMut(&str)) {
        if self.cut && !self.tail {
            return;
        }
        self.decoder.decode(bytes, &mut self.batch);
        self.apply(line);
    }

    /// The changed suffix and its start in the previously shown text.
    pub fn take_update(&mut self) -> (usize, &str) {
        let from = std::mem::replace(&mut self.changed, self.text.len());
        (from, &self.text[from..])
    }

    /// The earliest byte that finishing a pending carriage return can change.
    pub fn unfinished_line(&self) -> usize {
        self.changed.min(self.line)
    }

    /// Returns the displayed text and whether it was truncated.
    pub fn finish(mut self) -> (String, bool) {
        if !self.cut || self.tail {
            self.decoder.finish(&mut self.batch);
            self.apply(|_| {});
        }
        if self.redrawn {
            self.trim_padding();
        }
        (self.text, self.cut)
    }

    fn apply(&mut self, mut line: impl FnMut(&str)) {
        let batch = std::mem::take(&mut self.batch);
        let mut from = 0;
        for (at, mark) in &batch.marks {
            if *mark == Mark::ClearLine {
                self.append(&batch.text[from..*at], &mut line);
                line(&self.text[self.line..]);
                from = *at;
                self.changed = self.changed.min(self.line);
                self.text.truncate(self.line);
                self.redrawn = true;
            }
        }
        self.append(&batch.text[from..], &mut line);
        let TextBatch {
            mut text, mut marks, ..
        } = batch;
        text.clear();
        marks.clear();
        self.batch = TextBatch {
            text,
            marks,
            exit: None,
        };
        if self.text.len() > self.limit && self.tail {
            let mut start = self.text.len() - self.limit;
            while !self.text.is_char_boundary(start) {
                start += 1;
            }
            if start > self.line {
                // Report a possible diagnostic before the tail drops its prefix.
                line(&self.text[self.line..]);
            }
            self.text.drain(..start);
            self.changed = 0;
            self.line = self.line.saturating_sub(start);
            self.cut = true;
        } else if self.text.len() > self.limit {
            let mut end = self.limit;
            while !self.text.is_char_boundary(end) {
                end -= 1;
            }
            self.text.truncate(end);
            self.line = self.line.min(end);
            self.cut = true;
        }
    }

    fn append(&mut self, mut piece: &str, line: &mut impl FnMut(&str)) {
        while let Some(at) = memchr::memchr(b'\n', piece.as_bytes()) {
            self.text.push_str(&piece[..at]);
            if std::mem::take(&mut self.redrawn) {
                self.trim_padding();
            }
            line(&self.text[self.line..]);
            self.text.push('\n');
            self.line = self.text.len();
            piece = &piece[at + 1..];
        }
        self.text.push_str(piece);
    }

    fn trim_padding(&mut self) {
        let kept = self.text[self.line..].trim_end_matches(' ').len();
        self.changed = self.changed.min(self.line + kept);
        self.text.truncate(self.line + kept);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(pieces: &[&[u8]], limit: usize) -> (String, bool) {
        let mut shown = ShownText::new(limit);
        for piece in pieces {
            shown.push(piece);
        }
        shown.finish()
    }

    fn text(pieces: &[&[u8]]) -> String {
        shown(pieces, usize::MAX).0
    }

    #[test]
    fn a_cr_or_a_crlf_split_between_reads_works_the_same() {
        let whole: &[u8] =
            b"one\r\nCounting:  10% (1/10)\rCounting: 100% (10/10), done.\n\xc3\xa9\r\xc3\xa9t\xc3\xa9\n";
        let expected = text(&[whole]);
        assert_eq!(expected, "one\nCounting: 100% (10/10), done.\n\u{e9}t\u{e9}\n");
        for at in 0..=whole.len() {
            let (head, tail) = whole.split_at(at);
            assert_eq!(text(&[head, tail]), expected, "split at {at}");
        }
        assert_eq!(text(&[b"line\r", b"\nnext"]), "line\nnext");
        assert_eq!(text(&[b"40%\r", b"50%"]), "50%");
    }

    #[test]
    fn the_limit_counts_the_resolved_text() {
        let mut progress = Vec::new();
        for i in 0..=10_000 {
            progress.extend_from_slice(format!("Writing objects: {:>3}% ({i}/10000)\r", i / 100).as_bytes());
        }
        progress.extend_from_slice(b"Writing objects: 100% (10000/10000), done.\nTo there\n");
        assert!(progress.len() > 64 * 1024);
        assert_eq!(
            shown(&[&progress], 64 * 1024),
            (
                "Writing objects: 100% (10000/10000), done.\nTo there\n".to_owned(),
                false
            ),
            "progress replaced on its line does not count"
        );
        let (cut, was_cut) = shown(&[b"0123456789", b"abc"], 8);
        assert_eq!((cut.as_str(), was_cut), ("01234567", true));
        let (cut, was_cut) = shown(&["éé".as_bytes()], 3);
        assert_eq!((cut.as_str(), was_cut), ("é", true), "cut where a character ends");
        assert_eq!(
            shown(&[b"0123456789\nab\rcd"], 8),
            ("01234567".to_owned(), true),
            "a cut before a redrawn line"
        );
    }

    #[test]
    fn the_live_tail_keeps_line_and_decoder_state_as_old_text_falls_out() {
        let mut stream = ShownText::tail(8);
        stream.push("éé\n10%\r".as_bytes());
        stream.push(b"almost\r");
        assert_eq!(stream.as_str(), "\nalmost");
        stream.push(b"done\n\xc3");
        assert_eq!(stream.as_str(), "\ndone\n");
        stream.push(b"\xa9");
        assert_eq!(stream.finish(), ("\ndone\né".to_owned(), true));
    }
}
