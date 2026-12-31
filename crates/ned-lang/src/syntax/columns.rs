// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_base::{ColumnUnit, Pos};
use ned_text::Text;

pub(crate) fn display_column(text: &Text, pos: Pos, tab: u32) -> u32 {
    text.to_line_col(pos, ColumnUnit::Display { tab }).1
}

pub fn indentation_width(line: &str, tab_width: u32) -> u32 {
    let mut column = 0u32;
    for c in line.chars() {
        match c {
            ' ' => column = column.saturating_add(1),
            '\t' => column = next_tab_stop(column, tab_width),
            _ => break,
        }
    }
    column
}

pub fn next_tab_stop(column: u32, tab_width: u32) -> u32 {
    let width = tab_width.max(1);
    column.saturating_add(width - column % width)
}
