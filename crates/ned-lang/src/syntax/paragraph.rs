// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Both paragraph patterns match at line starts. Strip a leading `^` before
//! combining them.

use std::borrow::Cow;

use ned_base::Pos;
use ned_text::Text;
use regex::Regex;

use super::CharCursor;

#[derive(Clone, Debug)]
pub struct Paragraphs {
    start: Regex,
    separate: Regex,
    start_or_separate: Regex,
}

#[derive(Clone, Copy)]
struct Line {
    number: u32,
    start: Pos,
    end: Pos,
}

impl Paragraphs {
    pub fn new(start: &str, separate: &str) -> Result<Self, regex::Error> {
        let start = start.strip_prefix('^').unwrap_or(start);
        let separate = separate.strip_prefix('^').unwrap_or(separate);
        Ok(Self {
            start: Regex::new(&format!("^(?:{start})"))?,
            separate: Regex::new(&format!("^(?:{separate})"))?,
            start_or_separate: Regex::new(&format!("^[ \t]*(?:{start}|{separate})"))?,
        })
    }

    /// The position `count` paragraphs from `pos`: forward to the end of each paragraph for a positive
    /// count, backward to the start of each for a negative one.
    pub fn forward(&self, text: &Text, pos: Pos, count: i64) -> Pos {
        let mut pos = CharCursor::new(text).snap(pos);
        let mut count = count;
        while count < 0 && pos > 0 {
            let Some(to) = self.backward_step(text, pos) else {
                return 0;
            };
            pos = to;
            count += 1;
        }
        while count > 0 && pos < text.len() {
            let (to, counted) = self.forward_step(text, pos);
            pos = to;
            if counted {
                count -= 1;
            } else {
                break;
            }
        }
        pos
    }

    /// Return `(point, mark)`, including the preceding blank line if present.
    pub fn mark(&self, text: &Text, pos: Pos) -> (Pos, Pos) {
        let end = self.forward(text, pos, 1);
        (self.forward(text, end, -1), end)
    }

    fn forward_step(&self, text: &Text, pos: Pos) -> (Pos, bool) {
        let len = text.len();
        let mut line = line_at(text, text.line_of(pos));
        while line.start < len && self.separates(text, line) {
            line = line_at(text, line.number + 1);
        }
        let counted = line.start < len;
        // The first non-separator belongs to this paragraph even if it matches `start`.
        let mut line = line_at(text, line.number + 1);
        while line.start < len {
            if self.is_boundary(text, line) {
                return (line.start, counted);
            }
            line = line_at(text, line.number + 1);
        }
        (len, counted)
    }

    fn backward_step(&self, text: &Text, pos: Pos) -> Option<Pos> {
        let at_separator =
            self.separate
                .is_match(&slice(text, pos, line_at(text, text.line_of(pos)).end.max(pos)));
        if !at_separator && let Some(empty) = empty_line_at_or_before(text, pos) {
            let empty_line = line_at(text, text.line_of(empty));
            if self.separates(text, empty_line) {
                return Some(empty);
            }
        }
        let mut line = line_at(text, text.line_of(pos.saturating_sub(1)));
        while line.number > 0 && self.separates(text, line) {
            line = line_at(text, line.number - 1);
        }
        if line.start == 0 {
            return None;
        }
        let found = (0..=line.number)
            .rev()
            .map(|n| line_at(text, n))
            .find(|&line| self.is_boundary(text, line));
        let Some(found) = found else { return Some(0) };
        let mut first = found;
        while first.start < text.len() && self.separates(text, first) {
            first = line_at(text, first.number + 1);
        }
        if first.number == 0 {
            return Some(0);
        }
        let before = line_at(text, first.number - 1);
        Some(if before.end > before.start {
            first.start
        } else {
            before.end
        })
    }

    fn separates(&self, text: &Text, line: Line) -> bool {
        self.separate.is_match(&slice(text, line.start, line.end))
    }

    fn starts(&self, text: &Text, line: Line) -> bool {
        self.start.is_match(&slice(text, line.start, line.end))
    }

    fn is_boundary(&self, text: &Text, line: Line) -> bool {
        self.start_or_separate
            .is_match(&slice(text, line.start, line.end))
            && (self.separates(text, line) || self.starts(text, line))
    }
}

fn line_at(text: &Text, number: u32) -> Line {
    let range = text.line_range(number);
    Line {
        number,
        start: range.start,
        end: range.end,
    }
}

fn slice(text: &Text, from: Pos, to: Pos) -> Cow<'_, str> {
    text.slice(from..to).to_cow()
}

fn empty_line_at_or_before(text: &Text, pos: Pos) -> Option<Pos> {
    [Some(pos), line_break_before(text, pos)]
        .into_iter()
        .flatten()
        .find(|&at| {
            // An empty line that a line break ends, not the empty last line.
            let line = text.line_range(text.line_of(at));
            line.start == at && line.end == at && at < text.len()
        })
}

fn line_break_before(text: &Text, pos: Pos) -> Option<Pos> {
    let rope = text.rope();
    (pos > 0 && rope.byte(pos - 1) == b'\n').then(|| {
        if pos > 1 && rope.byte(pos - 2) == b'\r' {
            pos - 2
        } else {
            pos - 1
        }
    })
}
