// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Carets count display cells for gcc, clang and rustc, but bytes for Zig.
//! Go prints no snippet, so use the identifier named in the diagnostic.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::path::PathBuf;
use std::sync::Arc;

use ned_search::locus::columns::{self, DISPLAY8};
use ned_search::locus::{LocusParser, RuleSet};
use ned_text::Text;

#[derive(Clone, Copy)]
enum Caret {
    Cells { tab: usize },
    Bytes,
    Named,
}

const TOOLS: [(&str, &str, Caret); 5] = [
    (
        "gcc",
        "gcc -fsyntax-only -Wall columns.c",
        Caret::Cells { tab: 8 },
    ),
    (
        "clang",
        "clang -fsyntax-only -Wall columns.c",
        Caret::Cells { tab: 8 },
    ),
    (
        "rustc",
        "rustc --edition 2024 --crate-type lib --emit=metadata columns.rs",
        Caret::Cells { tab: 4 },
    ),
    ("zig", "zig build-obj columns.zig", Caret::Bytes),
    ("go", "go build -o /dev/null columns.go", Caret::Named),
];

const GO_TARGETS: [(u32, &str); 3] = [(4, "n"), (4, "s"), (5, "x")];

fn data(dir: &str, file: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/data")
        .join(dir)
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn display_starts(line: &str, tab: usize) -> Vec<(usize, usize)> {
    let mut col = 0;
    line.char_indices()
        .map(|(i, c)| {
            let start = col;
            col = if c == '\t' { (col / tab + 1) * tab } else { col + 1 };
            (start, i)
        })
        .collect()
}

/// Zig omits the `N |` gutter and puts the source line directly after the diagnostic.
fn caret_offset(output: &[&str], line_index: usize, source_line: u32) -> Option<usize> {
    let gutter = format!("{source_line} |");
    let rest = &output[line_index + 1..];
    if let Some(at) = rest
        .iter()
        .take(6)
        .position(|l| l.trim_start().starts_with(&gutter))
    {
        let caret = rest[at + 1..]
            .iter()
            .take_while(|l| l.trim_start().starts_with('|'))
            .find(|l| l.contains('^'))?;
        let text = caret.split_once('|')?.1;
        return text.strip_prefix(' ').unwrap_or(text).find('^');
    }
    rest.get(1).and_then(|l| l.find('^'))
}

#[test]
fn columns_land_where_each_tool_points() {
    let rules = RuleSet::builtin();
    let mut checked = 0;
    let mut emacs_wrong = 0;
    for (tool, command, caret) in TOOLS {
        let output = data("oracles/locus/columns", &format!("{tool}.txt"));
        let lines: Vec<&str> = output.lines().collect();
        let unit_of = columns::unit_for_command(command);
        let mut go_targets = GO_TARGETS.iter();
        for locus in LocusParser::parse(Arc::clone(&rules), &output).loci {
            let (Some(file), Some(line), Some(col)) = (locus.file.as_deref(), locus.line, locus.col) else {
                continue;
            };
            let Some(name) = file
                .strip_prefix("./")
                .or(Some(file))
                .filter(|f| f.starts_with("columns."))
            else {
                continue;
            };
            let source = Text::from(data("compile/columns", name).as_str());
            let line_text = source.slice(source.line_range(line - 1)).to_string();
            let line_start = source.line_range(line - 1).start;
            let message_line = output[..locus.span.start].matches('\n').count();
            let offset = || {
                caret_offset(&lines, message_line, line)
                    .unwrap_or_else(|| panic!("{tool}: no caret for {line}:{col}"))
            };
            let expected = match caret {
                Caret::Cells { tab } => {
                    let cells = offset();
                    let (_, byte) = display_starts(&line_text, tab)
                        .into_iter()
                        .find(|(d, _)| *d == cells)
                        .unwrap();
                    line_start + byte
                }
                Caret::Bytes => line_start + offset(),
                Caret::Named => {
                    let &(target_line, ident) = go_targets.next().unwrap();
                    assert_eq!(target_line, line, "{tool}: messages in order");
                    let at = source.from_line_col(line - 1, col - 1, ned_base::ColumnUnit::Byte);
                    assert!(
                        source.slice(at..source.len()).to_string().starts_with(ident),
                        "go {line}:{col} names {ident}"
                    );
                    at
                }
            };
            let rule = rules.get(locus.rule).unwrap();
            let unit = columns::unit(rule, unit_of);
            assert_eq!(
                columns::position(&source, line, Some(col), unit, 1),
                expected,
                "{tool} {line}:{col} ({:?})",
                rule.name()
            );
            emacs_wrong += usize::from(columns::position(&source, line, Some(col), DISPLAY8, 1) != expected);
            checked += 1;
        }
    }
    assert_eq!(checked, 13, "messages with columns into the fixture");
    assert!(
        emacs_wrong >= 5,
        "Emacs' display columns miss on clang, rustc and Go lines ({emacs_wrong})"
    );
}
