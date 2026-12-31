// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Reindenting a continuation line inside a string would change its value.
//! In the C family a typed `:` reindents its line only when it ends a `case` or `default` label or an
//! access specifier. This keeps the line in place while you type `std::`.

use std::ops::Range;

use ned_base::Pos;
use ned_text::Text;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Electric {
    /// The characters that reindent their line when typed, including the line break.
    pub chars: String,
    pub inhibit: bool,
    /// Whether the language's engine can reindent an existing line. Relative indentation cannot.
    pub can_reindent: bool,
    pub c_labels: bool,
}

impl Electric {
    /// Comments count as code here. The caller checks C labels separately
    /// and delegates Python dedenters to `PythonIndent::colon_reindents`.
    pub fn reindents_after(&self, c: char, in_string: bool) -> bool {
        !in_string && c != '\n' && !self.inhibit && self.can_reindent && self.chars.contains(c)
    }

    pub fn reindents_old_line(&self) -> bool {
        self.chars.contains('\n') && self.can_reindent && !self.inhibit
    }

    pub fn indents_new_line(&self) -> bool {
        self.chars.contains('\n')
    }
}

/// `before` includes the typed colon. Goto labels are left to `\[edit.indent_for_tab]`.
pub fn ends_c_label(before: &str, next: Option<char>) -> bool {
    let Some(label) = before.strip_suffix(':') else {
        return false;
    };
    if label.ends_with(':') || next == Some(':') {
        return false;
    }
    let label = label.trim();
    match label.strip_prefix("case") {
        Some(value) if !value.starts_with(|c: char| c == '_' || c.is_alphanumeric()) => {
            ends_case_value(value)
        }
        _ => matches!(label, "default" | "public" | "private" | "protected"),
    }
}

fn ends_case_value(value: &str) -> bool {
    let (mut depth, mut ternaries) = (0_usize, 0_usize);
    let mut chars = value.char_indices().peekable();
    while let Some((pos, c)) = chars.next() {
        match c {
            '\'' if crate::syntax::lexical::digit_separator(
                value[..pos].chars().rev(),
                chars.peek().map(|&(_, c)| c),
            ) => {}
            '\'' | '"' => loop {
                match chars.next().map(|(_, c)| c) {
                    Some('\\') => {
                        chars.next();
                    }
                    Some(end) if end == c => break,
                    Some(_) => {}
                    None => return false,
                }
            },
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                let Some(outer) = depth.checked_sub(1) else {
                    return false;
                };
                depth = outer;
            }
            '?' if depth == 0 => ternaries += 1,
            ':' => {
                if chars.next_if(|&(_, c)| c == ':').is_some() || depth > 0 {
                    continue;
                }
                // A `:` that no `?` waits for ends the label before the typed one.
                let Some(open) = ternaries.checked_sub(1) else {
                    return false;
                };
                ternaries = open;
            }
            _ => {}
        }
    }
    depth == 0 && ternaries == 0 && !value.trim().is_empty()
}

pub fn trailing_blanks(text: &Text, line: u32) -> Range<Pos> {
    let range = text.line_range(line);
    let content = text.slice(range.clone()).to_cow();
    let kept = content.trim_end_matches([' ', '\t']).len();
    range.start + kept..range.end
}
