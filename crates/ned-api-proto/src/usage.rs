// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Shared layout checks for `ned -h` and `ned-editor -h`.

pub const WIDTH: usize = 80;

pub fn misalignments(text: &str) -> Vec<String> {
    let lines = section_lines(text);
    let column = lines.first().and_then(|(_, column)| *column);
    let mut problems: Vec<String> = lines
        .iter()
        .filter(|(_, at)| column.is_none() || *at != column)
        .map(|(line, at)| format!("the description of `{line}` starts in column {at:?}, not {column:?}"))
        .collect();
    if lines.is_empty() {
        problems.push(String::from("no section has an entry"));
    }
    problems.extend(
        text.lines()
            .filter(|line| line.chars().count() > WIDTH)
            .map(|line| format!("`{line}` is wider than {WIDTH} columns")),
    );
    problems
}

/// Two or more spaces separate a term from its description. Continuations use the indent.
fn description_column(line: &str) -> Option<usize> {
    let width = |text: &str| text.chars().count();
    let body = line.trim_start();
    let indent = width(line) - width(body);
    if indent > 2 {
        return Some(indent);
    }
    let (term, rest) = body.split_once("  ")?;
    Some(indent + width(term) + width(rest) - width(rest.trim_start()) + 2)
}

fn section_lines(text: &str) -> Vec<(&str, Option<usize>)> {
    let mut in_section = false;
    let mut lines = Vec::new();
    for line in text.lines() {
        if !line.starts_with(' ') {
            in_section = line.ends_with(':');
        } else if in_section {
            lines.push((line, description_column(line)));
        }
    }
    lines
}
