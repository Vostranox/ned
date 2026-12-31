// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Map screen cells to character offsets in shell input. An exact fit leaves the next row empty.

use std::ffi::OsStr;

use ned_text::{Text, cluster_cells};
use ned_vt::{Backend, PAGE_ROWS, ScreenPoint, TerminalBackend};

use crate::manager;
use crate::text::TAB;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabStyle {
    /// bash: blanks to the row's next tab stop. Those past the row's end go on in the next row.
    Spill,
    /// zsh: blanks to the row's next tab stop or its end.
    Clip,
    /// fish: the one-cell symbol `␉`. fish also indents each line of a command after the first.
    Symbol,
    /// PowerShell tab stops are assumed to start at the line origin.
    FromStart,
}

impl TabStyle {
    pub(crate) fn of(program: &OsStr) -> TabStyle {
        match manager::program_name(program).to_ascii_lowercase().as_str() {
            "zsh" => TabStyle::Clip,
            "fish" => TabStyle::Symbol,
            "powershell" | "pwsh" => TabStyle::FromStart,
            _ => TabStyle::Spill,
        }
    }

    fn cells(self, col: u32, cols: u32, width: u32) -> u32 {
        match self {
            TabStyle::Spill => TAB - col % TAB,
            TabStyle::Clip => (TAB - col % TAB).min(cols - col),
            TabStyle::Symbol => 1,
            TabStyle::FromStart => TAB - width % TAB,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rows {
    pub(crate) start: ScreenPoint,
    pub(crate) cols: u16,
    /// The blank cells each row below the first begins with, as far down as it was read.
    pub(crate) blanks: Vec<u32>,
}

impl Rows {
    pub(crate) fn read(vt: &Backend, last: u32) -> Option<Rows> {
        let start = vt.shell_input()?;
        let cols = vt.size().cols;
        let first = start.row + 1;
        let end = (last + 1).min(first + PAGE_ROWS);
        let mut text = String::new();
        let mut row = first;
        while row < end {
            match vt.read_plain_rows(row..end, false, &mut text) {
                Ok(read) if read > 0 => row += read,
                _ => break,
            }
        }
        let blanks = text.lines().map(|row| match row.find(|c| c != ' ') {
            // Each blank is one byte and one cell.
            Some(blanks) => u32::try_from(blanks).unwrap_or(u32::MAX),
            None => u32::from(cols),
        });
        Some(Rows {
            start,
            cols,
            blanks: blanks.collect(),
        })
    }

    /// Fish indentation can span rows. Exclude the line's own leading spaces.
    fn indent(&self, row: u32, line: &str) -> u32 {
        let own = line.len() - line.trim_start_matches(' ').len();
        if own == line.len() {
            return 0;
        }
        let mut drawn = 0;
        for &blanks in self.blanks.iter().skip((row - self.start.row - 1) as usize) {
            drawn += blanks;
            if blanks < u32::from(self.cols) {
                break;
            }
        }
        drawn.saturating_sub(own as u32)
    }
}

/// Inside a wide cluster or tab, use the next boundary. Ignore bash and zsh continuation
/// prompts, but count fish indentation. A resize can leave the start beyond the row.
pub(crate) fn offset_at(line: &str, rows: &Rows, at: ScreenPoint, tabs: TabStyle) -> Option<usize> {
    let start = rows.start;
    let cols = u32::from(rows.cols.max(1));
    let wanted = (at.row, u32::from(at.col));
    let (mut row, mut col) = (start.row, u32::from(start.col));
    if wanted < (row, col) || col >= cols {
        return None;
    }
    let text = Text::from(line);
    let (mut pos, mut offset, mut width) = (0, 0, 0);
    while pos < line.len() {
        let next = text.grapheme_next(pos);
        let cluster = &line[pos..next];
        if cluster.ends_with('\n') {
            if at.row <= row {
                return Some(offset);
            }
            (row, col, width) = (row + 1, 0, 0);
            if tabs == TabStyle::Symbol {
                let indent = rows.indent(row, line[next..].lines().next().unwrap_or_default());
                (row, col) = (row + indent / cols, indent % cols);
            }
        } else {
            let cells = match cluster {
                "\t" => tabs.cells(col, cols, width),
                _ => u32::from(cluster_cells(cluster)),
            };
            // A wide character never straddles two rows. A TAB and the `^[` of a control character do.
            if !cluster.starts_with(char::is_control) && col > 0 && col + cells > cols {
                (row, col) = (row + 1, 0);
            }
            if (row, col) >= wanted {
                return Some(offset);
            }
            col += cells;
            width += cells;
            (row, col) = (row + col / cols, col % cols);
        }
        offset += cluster.chars().count();
        pos = next;
    }
    (at.row <= row).then_some(offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(row: u32, col: u16) -> ScreenPoint {
        ScreenPoint { row, col }
    }

    fn rows(start: ScreenPoint, cols: u16) -> Rows {
        Rows {
            start,
            cols,
            blanks: Vec::new(),
        }
    }

    fn offset_at(line: &str, start: ScreenPoint, cols: u16, cell: ScreenPoint) -> Option<usize> {
        super::offset_at(line, &rows(start, cols), cell, TabStyle::Spill)
    }

    fn stands(shell: &str, line: &str, needle: char, cell: ScreenPoint) {
        let tabs = TabStyle::of(OsStr::new(shell));
        let wanted = line.chars().position(|c| c == needle);
        let found = super::offset_at(line, &rows(at(0, 2), 20), cell, tabs);
        assert_eq!(found, wanted, "{shell}: {needle} of {line:?} at {cell:?}");
        assert_ne!(
            super::offset_at(line, &rows(at(0, 2), 20), at(cell.row, cell.col + 1), tabs),
            wanted,
            "{shell}: the cell after {needle} is past it"
        );
    }

    #[test]
    fn a_cell_of_the_line_is_its_character() {
        let wrapped = "0123456789";
        let command = "for x\ndo echo\ndone";
        for (line, start, cols, cell, expected) in [
            ("echo hi", at(5, 2), 80, at(5, 2), Some(0)),
            ("echo hi", at(5, 2), 80, at(5, 7), Some(5)),
            ("echo hi", at(5, 2), 80, at(5, 40), Some(7)),
            ("echo hi", at(5, 2), 80, at(5, 1), None),
            ("echo hi", at(5, 2), 80, at(4, 9), None),
            ("echo hi", at(5, 2), 80, at(6, 0), None),
            ("🦀ab", at(0, 0), 80, at(0, 1), Some(1)),
            ("🦀ab", at(0, 0), 80, at(0, 2), Some(1)),
            ("🦀ab", at(0, 0), 80, at(0, 3), Some(2)),
            (wrapped, at(3, 6), 10, at(3, 9), Some(3)),
            (wrapped, at(3, 6), 10, at(4, 0), Some(4)),
            (wrapped, at(3, 6), 10, at(4, 5), Some(9)),
            (wrapped, at(3, 6), 10, at(4, 8), Some(10)),
            (command, at(1, 2), 80, at(1, 4), Some(2)),
            (command, at(1, 2), 80, at(2, 3), Some(9)),
            (command, at(1, 2), 80, at(2, 70), Some(13)),
            (command, at(1, 2), 80, at(3, 0), Some(14)),
            (command, at(1, 2), 80, at(4, 0), None),
        ] {
            assert_eq!(
                offset_at(line, start, cols, cell),
                expected,
                "{line:?} from {start:?}, {cols} columns at {cell:?}"
            );
        }
    }

    /// The cells bash 5.3, zsh 5.9 and fish 4.9 drew these lines at.
    #[test]
    fn a_tab_stands_where_its_shell_draws_it() {
        for shell in ["bash", "zsh"] {
            stands(shell, "a\tb", 'b', at(0, 8));
            stands(shell, "\tb", 'b', at(0, 8));
            stands(shell, "echo a\nx\ty", 'y', at(1, 8));
            // Bash and zsh restart tab stops on each wrapped row.
            stands(shell, "echo 678901234567890\tb", 'b', at(1, 8));
            stands(shell, "echo 6789012345678\tz", 'z', at(1, 8));
            stands(shell, "echo 678901234\t\tz", 'z', at(1, 8));
            stands(shell, "echo 678901234\t\nxy", 'x', at(2, 0));
        }
        // From column 16 the next stop is past the row's end.
        stands("bash", "echo 678901234\tbc", 'b', at(1, 4));
        stands("zsh", "echo 678901234\tbc", 'b', at(1, 0));
        stands("fish", "a\tb", 'b', at(0, 4));
        assert_eq!(
            super::offset_at("a\tb", &rows(at(0, 2), 20), at(0, 10), TabStyle::FromStart),
            Some(2),
            "PowerShell: a stop after the line's start"
        );
    }

    /// The rows fish 4.9 drew these commands on, 20 cells wide.
    #[cfg(feature = "ghostty")]
    #[test]
    fn fish_indents_the_lines_after_the_first() {
        let found = |prompt: &str, drawn: &[&str], line: &str, cell| {
            let mut vt = Backend::new(&ned_vt::TermConfig {
                size: ned_vt::TermSize::new(20, 12, 8, 16),
                ..Default::default()
            })
            .expect("an engine");
            let screen = format!("\x1b]133;A\x07{prompt}\x1b]133;B\x07{}", drawn.join("\r\n"));
            vt.feed(screen.as_bytes(), &mut ned_vt::Effects::default());
            let rows = Rows::read(&vt, 11).expect("the shell's line");
            super::offset_at(line, &rows, cell, TabStyle::Symbol)
        };
        let block = "for i in 1\necho $i\nend";
        let drawn = ["for i in 1", "      echo $i", "  end"];
        assert_eq!(found("$ ", &drawn, block, at(1, 6)), Some(11), "the e of echo");
        assert_eq!(found("$ ", &drawn, block, at(1, 11)), Some(16), "the $");
        assert_eq!(
            found("$ ", &drawn, block, at(1, 3)),
            Some(11),
            "in the indentation"
        );
        assert_eq!(found("$ ", &drawn, block, at(2, 3)), Some(20), "the n of end");
        let own = "echo a \\\n  b c";
        let drawn = ["echo a \\", "        b c"];
        assert_eq!(found("$ ", &drawn, own, at(1, 8)), Some(11), "the b");
        assert_eq!(
            found("$ ", &drawn, own, at(1, 7)),
            Some(10),
            "the blank before it"
        );
        let long = "if true\n\necho 1234567890abcdefgh\nend";
        let drawn = ["if true", "", "      echo 1234567890abcdefgh", "  end"];
        assert_eq!(found("$ ", &drawn, long, at(1, 0)), Some(8), "the empty line");
        assert_eq!(found("$ ", &drawn, long, at(3, 0)), Some(23), "the 0");
        assert_eq!(found("$ ", &drawn, long, at(4, 2)), Some(33), "the e of end");
        // A long prompt: the indentation of 21 cells takes a row of its own.
        let drawn = [
            "if true",
            &format!("{} echo a", " ".repeat(20)),
            &format!("{}end", " ".repeat(17)),
        ];
        let line = "if true\necho a\nend";
        assert_eq!(
            found("averylongprompt> ", &drawn, line, at(3, 1)),
            Some(8),
            "the e of echo"
        );
        assert_eq!(
            found("averylongprompt> ", &drawn, line, at(4, 18)),
            Some(16),
            "the n of end"
        );
    }
}
