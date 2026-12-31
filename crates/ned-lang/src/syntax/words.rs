// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Word motion by syntax class and script.
//! A Latin letter and a Han character form two words even when both have word syntax.

use ned_base::Pos;

use super::Syntax;
use super::standard::word_boundary;
use super::table::Class;

impl Syntax<'_> {
    /// Positive counts stop at word ends, negative counts at word starts.
    /// Returns `None` if the scan reaches the text boundary too soon.
    pub fn scan_words(&self, mut from: Pos, count: i64) -> Option<Pos> {
        for _ in 0..count.max(0) {
            from = self.word_forward(from)?;
        }
        for _ in 0..count.min(0).unsigned_abs() {
            from = self.word_backward(from)?;
        }
        Some(from)
    }

    pub fn forward_word(&self, from: Pos, count: i64) -> Pos {
        self.scan_words(from, count)
            .unwrap_or(if count > 0 { self.end() } else { self.begin() })
    }

    fn word_forward(&self, mut from: Pos) -> Option<Pos> {
        let end = self.end();
        let mut last = loop {
            if from >= end {
                return None;
            }
            let c = self.char_at(from)?;
            let class = self.class(from);
            from = self.next(from);
            if class == Class::Word {
                break c;
            }
        };
        while from < end {
            let Some(c) = self.char_at(from) else { break };
            if self.class(from) != Class::Word || word_boundary(last, c) {
                break;
            }
            from = self.next(from);
            last = c;
        }
        Some(from)
    }

    fn word_backward(&self, mut from: Pos) -> Option<Pos> {
        let begin = self.begin();
        let mut first = loop {
            if from <= begin {
                return None;
            }
            from = self.prev(from);
            let c = self.char_at(from)?;
            if self.class(from) == Class::Word {
                break c;
            }
        };
        while from > begin {
            let before = self.prev(from);
            let Some(c) = self.char_at(before) else { break };
            if self.class(before) != Class::Word || word_boundary(c, first) {
                break;
            }
            from = before;
            first = c;
        }
        Some(from)
    }
}
