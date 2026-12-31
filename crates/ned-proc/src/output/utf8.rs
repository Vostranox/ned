// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

/// A streaming, lossy UTF-8 decoder.
#[derive(Debug, Default)]
pub struct Utf8Decoder {
    /// A read can split a character even within one write. At most three bytes carry over.
    carry: Vec<u8>,
    joined: Vec<u8>,
}

impl Utf8Decoder {
    pub fn decode(&mut self, bytes: &[u8], out: &mut String) {
        if self.carry.is_empty() {
            self.decode_from(bytes, out);
            return;
        }
        let mut joined = std::mem::take(&mut self.joined);
        joined.clear();
        joined.append(&mut self.carry);
        joined.extend_from_slice(bytes);
        self.decode_from(&joined, out);
        self.joined = joined;
    }

    /// Ends the stream: an incomplete sequence left over becomes U+FFFD.
    pub fn finish(&mut self, out: &mut String) {
        if !self.carry.is_empty() {
            self.carry.clear();
            out.push(char::REPLACEMENT_CHARACTER);
        }
    }

    fn decode_from(&mut self, bytes: &[u8], out: &mut String) {
        let mut chunks = bytes.utf8_chunks().peekable();
        while let Some(chunk) = chunks.next() {
            out.push_str(chunk.valid());
            let invalid = chunk.invalid();
            if invalid.is_empty() {
                continue;
            }
            if chunks.peek().is_none() && incomplete(invalid) {
                self.carry.extend_from_slice(invalid);
            } else {
                out.push(char::REPLACEMENT_CHARACTER);
            }
        }
    }
}

fn incomplete(bytes: &[u8]) -> bool {
    matches!(std::str::from_utf8(bytes), Err(err) if err.error_len().is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_in_pieces(pieces: &[&[u8]]) -> String {
        let mut decoder = Utf8Decoder::default();
        let mut out = String::new();
        for piece in pieces {
            decoder.decode(piece, &mut out);
        }
        decoder.finish(&mut out);
        out
    }

    #[test]
    fn invalid_bytes_become_replacement_characters() {
        assert_eq!(decode_in_pieces(&[b"a\xffb"]), "a\u{fffd}b");
        assert_eq!(decode_in_pieces(&[b"a\xe2\x28b"]), "a\u{fffd}(b");
        assert_eq!(
            decode_in_pieces(&[b"end\xe2\x82"]),
            "end\u{fffd}",
            "cut at the end"
        );
        assert_eq!(
            decode_in_pieces(&[b"\xe2", b"x"]),
            "\u{fffd}x",
            "a carry that the next read breaks"
        );
    }
}
