// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Bracket-based indentation for languages without a grammar.

use crate::syntax::Syntax;

pub fn column(syntax: &Syntax<'_>, line: u32, step: u32) -> u32 {
    let text = syntax.text();
    let start = text.line_range(line).start;
    let mut depth: u32 = 0;
    let mut pos = start;
    while let Ok(Some(open)) = syntax.scan_lists(pos, -1, 1, false) {
        if matches!(syntax.char_at(open), Some('{' | '(' | '[')) {
            depth += 1;
        }
        if open == pos {
            break;
        }
        pos = open;
    }
    let mut column = depth * step;
    let first = syntax.chars().skip_blanks(start);
    if matches!(syntax.char_at(first), Some(']' | ')' | '}')) && column >= step {
        column -= step;
    }
    column
}
