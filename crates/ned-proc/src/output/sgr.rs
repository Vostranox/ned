// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Decode compilation output even with `TERM=dumb`, since tools can still emit escapes.
//! Parse escapes with vte and decode ordinary text in bulk to avoid per-character callbacks.
//! Keep redraws of the unfinished line. A text buffer has no grid for other cursor movement.

use std::fmt;
use std::sync::Arc;

use vte::{Params, Parser, Perform};

use super::batch::{Decoder, Mark, Progress, TextBatch};
use super::cr::CarriageReturns;
use super::utf8::Utf8Decoder;

/// Bound memory even if the OSC terminator never arrives.
const OSC_MAX: usize = 8 << 10;

const ESC: u8 = 0x1b;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Color {
    #[default]
    Default,
    /// A colour of the 256-colour palette: 0–7 normal, 8–15 bright, then the cube and the greys.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
    pub strike: bool,
}

impl Style {
    pub fn apply(&mut self, params: &Params) {
        if params.is_empty() {
            *self = Style::default();
            return;
        }
        let mut params = params.iter();
        while let Some(param) = params.next() {
            let [code, sub @ ..] = param else {
                continue;
            };
            match code {
                0 => *self = Style::default(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                // `4:0` turns underlining off; `4:1` … `4:5` are its shapes.
                4 => self.underline = sub.first() != Some(&0),
                7 => self.inverse = true,
                9 => self.strike = true,
                21 => self.underline = true,
                22 => (self.bold, self.dim) = (false, false),
                23 => self.italic = false,
                24 => self.underline = false,
                27 => self.inverse = false,
                29 => self.strike = false,
                30..=37 => self.fg = Color::Indexed(palette(*code - 30)),
                38 => self.fg = extended(sub, &mut params).unwrap_or(self.fg),
                39 => self.fg = Color::Default,
                40..=47 => self.bg = Color::Indexed(palette(*code - 40)),
                48 => self.bg = extended(sub, &mut params).unwrap_or(self.bg),
                49 => self.bg = Color::Default,
                90..=97 => self.fg = Color::Indexed(palette(*code - 90 + 8)),
                100..=107 => self.bg = Color::Indexed(palette(*code - 100 + 8)),
                _ => {}
            }
        }
    }
}

fn palette(index: u16) -> u8 {
    u8::try_from(index).unwrap_or(0)
}

/// Colon forms use subparameters. Semicolon forms consume subsequent parameters.
fn extended<'a>(sub: &[u16], rest: &mut impl Iterator<Item = &'a [u16]>) -> Option<Color> {
    let byte = |value: Option<&u16>| value.and_then(|v| u8::try_from(*v).ok());
    if let [kind, values @ ..] = sub {
        return match (kind, values) {
            (5, [index, ..]) => byte(Some(index)).map(Color::Indexed),
            // With a colour-space id first, as ITU T.416 writes it.
            (2, [_, r, g, b, ..]) | (2, [r, g, b]) => {
                Some(Color::Rgb(byte(Some(r))?, byte(Some(g))?, byte(Some(b))?))
            }
            _ => None,
        };
    }
    let mut next = || rest.next().and_then(|p| p.first());
    match next()? {
        5 => byte(next()).map(Color::Indexed),
        2 => {
            let (r, g, b) = (next(), next(), next());
            Some(Color::Rgb(byte(r)?, byte(g)?, byte(b)?))
        }
        _ => None,
    }
}

#[derive(Default)]
pub struct RichDecoder {
    parser: Parser<OSC_MAX>,
    style: Style,
    cr: CarriageReturns,
    /// A malformed CSI can end without a callback. Keep feeding vte until a sequence reports its end.
    in_sequence: bool,
    utf8: Utf8Decoder,
    text: String,
}

impl RichDecoder {
    fn plain(&mut self, bytes: &[u8], out: &mut TextBatch) {
        self.text.clear();
        self.utf8.decode(bytes, &mut self.text);
        self.push_text(out);
    }

    fn push_text(&mut self, out: &mut TextBatch) {
        if may_drop(&self.text) {
            for c in self.text.chars().filter(|&c| !dropped(c)) {
                self.cr.push_char(c, out);
            }
        } else {
            self.cr.push_str(&self.text, out);
        }
    }

    /// An escape cuts off any partial UTF-8 character, as in vte.
    fn end_text(&mut self, out: &mut TextBatch) {
        self.text.clear();
        self.utf8.finish(&mut self.text);
        self.push_text(out);
    }
}

impl fmt::Debug for RichDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RichDecoder")
            .field("style", &self.style)
            .field("in_sequence", &self.in_sequence)
            .finish_non_exhaustive()
    }
}

impl Decoder for RichDecoder {
    fn decode(&mut self, mut bytes: &[u8], out: &mut TextBatch) {
        while !bytes.is_empty() {
            if self.in_sequence {
                let mut perform = Performer {
                    out: &mut *out,
                    style: &mut self.style,
                    cr: &mut self.cr,
                    ended: false,
                };
                let read = self.parser.advance_until_terminated(&mut perform, bytes);
                self.in_sequence = !perform.ended;
                bytes = &bytes[read..];
                continue;
            }
            let text = memchr::memchr(ESC, bytes).unwrap_or(bytes.len());
            self.plain(&bytes[..text], out);
            if text < bytes.len() {
                self.end_text(out);
                self.in_sequence = true;
            }
            bytes = &bytes[text..];
        }
    }

    fn finish(&mut self, out: &mut TextBatch) {
        self.end_text(out);
        self.cr.finish();
    }
}

/// Keep this scan branchless for vectorization. `0xc2` starts C1 controls and some printable
/// characters, so `dropped` checks the decoded character.
fn may_drop(text: &str) -> bool {
    text.bytes().fold(false, |found, b| {
        found | ((b < 0x20) & (b != b'\t') & (b != b'\n') & (b != b'\r')) | (b == 0xc2)
    })
}

fn dropped(c: char) -> bool {
    matches!(c, '\x00'..='\x1f' | '\u{80}'..='\u{9f}') && !matches!(c, '\t' | '\n' | '\r' | '\x08')
}

struct Performer<'a> {
    out: &'a mut TextBatch,
    style: &'a mut Style,
    cr: &'a mut CarriageReturns,
    ended: bool,
}

impl Perform for Performer<'_> {
    fn print(&mut self, c: char) {
        self.cr.push_char(c, self.out);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\r' | b'\n' | b'\t' | b'\x08' => self.cr.push_char(char::from(byte), self.out),
            // CAN and SUB cancel any sequence.
            0x18 | 0x1a => self.ended = true,
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        self.ended = true;
        if ignore || !intermediates.is_empty() {
            return;
        }
        if action == 'K' {
            let erase = match params.iter().next() {
                Some([0]) | None => Mark::EraseEnd,
                Some([2]) => Mark::EraseLine,
                _ => return,
            };
            self.cr.flush(self.out);
            self.out.mark(erase);
        }
        if action != 'm' {
            return;
        }
        let before = *self.style;
        self.style.apply(params);
        if *self.style != before {
            self.out.mark(Mark::Style(*self.style));
        }
    }

    fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, _byte: u8) {
        self.ended = true;
    }

    fn terminated(&self) -> bool {
        self.ended
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        // An OSC that ESC ends goes on with the `\` of its terminator.
        self.ended = bell_terminated;
        // An address cut at the limit would lead elsewhere.
        let whole = params.iter().map(|p| p.len()).sum::<usize>() < OSC_MAX;
        match params {
            [b"8", _link_params, uri @ ..] => {
                let uri = join(uri);
                self.out
                    .mark(Mark::Link((whole && !uri.is_empty()).then(|| Arc::from(uri))));
            }
            [b"7", uri @ ..] if whole && !uri.is_empty() => {
                self.out.mark(Mark::Directory(Arc::from(join(uri))))
            }
            [b"9", b"4", state, value @ ..] => {
                if let Some(progress) = Progress::parse(state, value.first().copied()) {
                    self.out.mark(Mark::Progress(progress));
                }
            }
            _ => {}
        }
    }
}

/// OSC parameters vte split at `;`, joined back (a URI may hold `;`).
fn join(parts: &[&[u8]]) -> String {
    let joined: Vec<u8> = parts.join(&b';');
    String::from_utf8_lossy(&joined).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn through_vte(input: &[u8]) -> TextBatch {
        let (mut parser, mut style, mut cr) = (
            Parser::<OSC_MAX>::new_with_size(),
            Style::default(),
            CarriageReturns::default(),
        );
        let mut out = TextBatch::default();
        let mut perform = Performer {
            out: &mut out,
            style: &mut style,
            cr: &mut cr,
            ended: false,
        };
        parser.advance(&mut perform, input);
        out
    }

    #[test]
    fn text_between_sequences_decodes_in_bulk_as_vte_prints_it() {
        let inputs: [&[u8]; 11] = [
            b"plain text\r\nwith a CR\rover it\n",
            b"warning\r\r\n10%\r\r20%\r\r",
            "10%\r20% é\r\n".as_bytes(),
            "bell\x07 back\x08space, NEL\u{85} © é\ttab".as_bytes(),
            b"\x1b[1;31merror\x1b[0m: \x1b[2Kgone\x1b[38;5;208mo\x1b[m",
            b"a\x1b]8;;file:///x\x1b\\link\x1b]8;;\x07b\x1b]0;title\x07c",
            b"cancelled \x1b[1\x18 and \x1b]0;t\x1a done",
            b"malformed \x1b[1<mX then \x1b[1mbold",
            b"\x1bP1;2|data\x1b\\after dcs, \x1b(Bcharset",
            "é\x1b[mà\r\x1b[Kreplaced".as_bytes(),
            b"\x1b",
        ];
        for input in inputs {
            let expected = through_vte(input);
            for at in 0..=input.len() {
                let mut decoder = RichDecoder::default();
                let mut out = TextBatch::default();
                let (head, tail) = input.split_at(at);
                decoder.decode(head, &mut out);
                decoder.decode(tail, &mut out);
                decoder.finish(&mut out);
                assert_eq!(
                    out,
                    expected,
                    "{:?} split at {at}",
                    String::from_utf8_lossy(input)
                );
            }
        }
    }

    #[test]
    fn an_overlong_osc_keeps_a_fixed_amount_of_its_text_and_marks_nothing() {
        let mut decoder = RichDecoder::default();
        let mut out = TextBatch::default();
        decoder.decode(b"a\x1b]8;;https://example.org/", &mut out);
        let chunk = [b'x'; 64 << 10];
        for _ in 0..64 {
            decoder.decode(&chunk, &mut out);
        }
        assert!(
            size_of::<RichDecoder>() > OSC_MAX,
            "the parser keeps the text in itself, not in a buffer that grows (vte's `std` feature)"
        );
        decoder.decode(b"\x07b\x1b]7;file:///", &mut out);
        decoder.decode(&chunk, &mut out);
        decoder.decode(b"\x1b\\c\x1b]8;;https://example.org/ok\x07d", &mut out);
        decoder.finish(&mut out);
        assert_eq!(out.text, "abcd");
        assert_eq!(
            out.marks,
            [
                (1, Mark::Link(None)),
                (3, Mark::Link(Some(Arc::from("https://example.org/ok")))),
            ]
        );
    }
}
