// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep a trailing CR across reads until we can distinguish CRLF from a line redraw.

use super::batch::{Mark, TextBatch};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CarriageReturns {
    pending: bool,
}

impl CarriageReturns {
    pub fn push_str(&mut self, mut text: &str, out: &mut TextBatch) {
        loop {
            if self.pending && !text.is_empty() {
                self.pending = false;
                // Repeated CRs leave the cursor at column zero. A macOS PTY can send CR CR LF.
                if !text.starts_with(['\r', '\n']) {
                    out.mark(Mark::ClearLine);
                }
            }
            match text.find('\r') {
                None => {
                    out.push_str(text);
                    return;
                }
                Some(at) => {
                    out.push_str(&text[..at]);
                    self.pending = true;
                    text = &text[at + 1..];
                }
            }
        }
    }

    pub fn push_char(&mut self, c: char, out: &mut TextBatch) {
        match c {
            '\r' => self.pending = true,
            '\n' => {
                self.pending = false;
                out.push('\n');
            }
            c => {
                self.flush(out);
                if c == '\x08' {
                    out.mark(Mark::Backspace);
                } else {
                    out.push(c);
                }
            }
        }
    }

    pub(super) fn flush(&mut self, out: &mut TextBatch) {
        if std::mem::take(&mut self.pending) {
            out.mark(Mark::ClearLine);
        }
    }

    /// A trailing CR alone leaves the line intact.
    pub fn finish(&mut self) {
        self.pending = false;
    }
}
