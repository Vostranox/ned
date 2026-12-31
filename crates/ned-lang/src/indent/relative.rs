// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A new line starts at column zero after a blank line. `\[edit.indent_for_tab]`
//! aligns after blanks on the previous non-empty line or uses the next tab stop.

use crate::syntax::CharCursor;
use crate::syntax::columns::{display_column, indentation_width, next_tab_stop};

pub fn copy_previous(chars: &CharCursor<'_>, line: u32, after_colon: Option<u32>, tab_width: u32) -> u32 {
    if line == 0 {
        return 0;
    }
    let text = chars.text();
    let previous = text.line_range(line - 1);
    let content = chars.string(previous.start, previous.end);
    if content.trim_matches([' ', '\t']).is_empty() {
        return 0;
    }
    let indentation = indentation_width(&content, tab_width);
    let deeper = after_colon
        .filter(|_| content.trim_end().ends_with(':'))
        .unwrap_or(0);
    indentation.saturating_add(deeper)
}

pub fn next_indent_point(chars: &CharCursor<'_>, line: u32, tab_width: u32) -> u32 {
    let text = chars.text();
    let start_column = display_column(text, chars.skip_blanks(text.line_range(line).start), tab_width);
    for previous in (0..line).rev() {
        let range = text.line_range(previous);
        if range.is_empty() {
            continue;
        }
        let mut pos = text.from_line_col(
            previous,
            start_column,
            ned_base::ColumnUnit::Display { tab: tab_width },
        );
        // A column inside a tab belongs to the blanks before the next word.
        if pos > range.start
            && chars.before(pos) == Some('\t')
            && display_column(text, pos, tab_width) > start_column
        {
            pos = chars.prev(pos);
        }
        while pos < range.end && !matches!(chars.at(pos), Some(' ' | '\t')) {
            pos = chars.next(pos);
        }
        if pos < range.end {
            return display_column(text, chars.skip_blanks(pos), tab_width);
        }
        break;
    }
    next_tab_stop(start_column, tab_width)
}
