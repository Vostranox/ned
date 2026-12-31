// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compiler columns use different units. On `\tchar *s = 42;` gcc counts display cells
//! with eight-cell tab stops, while clang counts bytes.

use ned_base::{ColumnUnit, Pos};
use ned_text::Text;

use super::engine::EndColumn;
use super::rule::Rule;

pub const DISPLAY8: ColumnUnit = ColumnUnit::Display { tab: 8 };

pub fn unit_for_command(command: &str) -> Option<ColumnUnit> {
    let program = ned_platform::env::shell::command_program(command)?;
    let program = ned_platform::env::shell::program_name(program);
    let program = program.split_once('-').map_or(program, |(head, _)| head);
    Some(match program {
        "cargo" | "rustc" => ColumnUnit::Char,
        "go" | "clang" | "clang++" | "zig" => ColumnUnit::Byte,
        "gcc" | "g++" | "cc" | "c++" => DISPLAY8,
        "tsc" => ColumnUnit::Utf16,
        _ => return None,
    })
}

pub fn unit(rule: &Rule, command: Option<ColumnUnit>) -> ColumnUnit {
    rule.spec().unit.or(command).unwrap_or(DISPLAY8)
}

/// Lines start at 1. Columns start at `first` (1 for compilers, 0 for grep). A missing column
/// selects the first nonblank character. A display column inside a tab lands after it.
pub fn position(text: &Text, line: u32, col: Option<u32>, unit: ColumnUnit, first: u32) -> Pos {
    let line = line.saturating_sub(1);
    match col {
        Some(col) => text.from_line_col(line, col.saturating_sub(first), unit),
        None => {
            let range = text.line_range(line);
            let indent = text
                .slice(range.clone())
                .chunks()
                .flat_map(str::chars)
                .take_while(|c| *c == ' ' || *c == '\t')
                .count();
            range.start + indent
        }
    }
}

pub fn end_position(text: &Text, line: u32, end: EndColumn, unit: ColumnUnit, first: u32) -> Pos {
    match end {
        EndColumn::At(col) => position(text, line, Some(col), unit, first),
        EndColumn::LineEnd => text.line_range(line.saturating_sub(1)).end,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_land_on_the_character_their_tool_meant() {
        let text = Text::from("int main(void) {\n\tchar *s = 42;\n");
        let s = text.len() - 8;
        assert_eq!(position(&text, 2, Some(19), DISPLAY8, 1), s + 4);
        assert_eq!(position(&text, 2, Some(8), ColumnUnit::Byte, 1), s);
        assert_eq!(position(&text, 2, Some(4), DISPLAY8, 1), 18);
        assert_eq!(position(&text, 2, None, DISPLAY8, 1), 18);
        assert_eq!(
            end_position(&text, 2, EndColumn::LineEnd, DISPLAY8, 1),
            text.len() - 1
        );
    }
}
