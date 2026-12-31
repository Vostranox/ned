// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_base::Pos;

use super::Syntax;
use super::newcomment::TextEdit;
use super::table::Class;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Join {
    pub edit: TextEdit,
    /// Where point goes: the join, before any space.
    pub point: Pos,
}

impl Syntax<'_> {
    pub fn join_line(&self, line: u32) -> Option<Join> {
        let text = self.text();
        if line == 0 || line > text.line_count() {
            return None;
        }
        let above = text.line_range(line - 1);
        let below = text.line_range(line);
        if below.start > text.len() || above.end >= below.start {
            return None;
        }
        let left = self.skip_blanks_backward(above.start, above.end);
        let right = self.skip_blanks_forward(below.start, below.end);
        let left_empty = left == above.start;
        let right_empty = right == below.end;
        let no_space = left_empty
            || right_empty
            || self.class(right) == Class::Close
            || matches!(self.class(self.prev(left)), Class::Open | Class::Prefix);
        Some(Join {
            edit: TextEdit {
                range: left..right,
                text: if no_space { String::new() } else { " ".to_owned() },
            },
            point: left,
        })
    }

    fn skip_blanks_forward(&self, from: Pos, end: Pos) -> Pos {
        self.chars().skip_blanks(from).min(end)
    }

    fn skip_blanks_backward(&self, start: Pos, end: Pos) -> Pos {
        self.chars().skip_blanks_back(end, start)
    }
}
