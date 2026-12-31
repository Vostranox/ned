// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Join Markdown soft breaks so help and its preview can wrap at different widths.

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Reflowed {
    pub(crate) text: String,
    /// Output line for each source line.
    lines: Vec<usize>,
}

impl Reflowed {
    pub(crate) fn line(&self, line: usize) -> usize {
        self.lines.get(line).or(self.lines.last()).copied().unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Blank,
    Kept,
    Item,
    /// An indented line joins an open list item but otherwise stands alone.
    Indented,
    Text,
}

pub(crate) fn item_marker(line: &str) -> Option<&str> {
    if line.starts_with(['-', '*', '+']) {
        return Some(&line[..1]);
    }
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    (digits > 0 && line[digits..].starts_with(['.', ')'])).then(|| &line[..=digits])
}

fn kind(line: &str) -> Kind {
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        Kind::Blank
    } else if item_marker(trimmed).is_some_and(|mark| trimmed[mark.len()..].starts_with(' ')) {
        Kind::Item
    } else if ['#', '|', '>'].iter().any(|&c| trimmed.starts_with(c)) || trimmed.starts_with("<!--") {
        Kind::Kept
    } else if trimmed.len() < line.len() {
        Kind::Indented
    } else {
        Kind::Text
    }
}

fn fence(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let c = trimmed.chars().next().filter(|c| matches!(c, '~' | '\x60'))?;
    let len = trimmed.len() - trimmed.trim_start_matches(c).len();
    (len >= 3).then_some(&trimmed[..len])
}

pub(crate) fn fenced(line: &str, code: &mut Option<String>) -> bool {
    let Some(mark) = fence(line) else {
        return code.is_some();
    };
    match code.as_deref() {
        None => *code = Some(mark.to_owned()),
        Some(open) if mark.starts_with(open) && line.trim() == mark => *code = None,
        _ => {}
    }
    true
}

fn breaks_hard(line: &str) -> bool {
    line.ends_with("  ") || line.ends_with('\\')
}

pub(crate) fn reflow(text: &str) -> Reflowed {
    let mut out = String::with_capacity(text.len());
    let mut lines = Vec::new();
    let mut open: Option<Kind> = None;
    let mut code = None;
    let mut line_no = 0;
    for line in text.lines() {
        let kind = if fenced(line, &mut code) {
            Kind::Kept
        } else {
            kind(line)
        };
        let joins = matches!(
            (open, kind),
            (Some(Kind::Text), Kind::Text) | (Some(Kind::Item), Kind::Text | Kind::Indented)
        );
        if joins {
            out.push(' ');
            out.push_str(line.trim());
        } else {
            if !lines.is_empty() {
                out.push('\n');
                line_no += 1;
            }
            out.push_str(if matches!(kind, Kind::Kept | Kind::Blank) {
                line
            } else {
                line.trim_end()
            });
            open = match kind {
                Kind::Item | Kind::Text => Some(kind),
                _ => None,
            };
        }
        if breaks_hard(line) {
            open = None;
        }
        lines.push(line_no);
    }
    if text.ends_with('\n') {
        out.push('\n');
    }
    Reflowed { text: out, lines }
}
