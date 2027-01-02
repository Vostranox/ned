// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The indentation rules are derived from GNU Emacs's `python.el` (GPL-3.0-or-later).

use ned_base::Pos;

use super::{IndentSpec, Request};
use crate::syntax::python::{BLOCK_ENDER, BLOCK_START, BLOCK_START_OR_ENDER, COMMENT_LIMIT, Python};
use crate::syntax::{Class, PpssCache, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Context {
    NoIndent,
    InsideString(Pos),
    InsideDocstring(Pos),
    InsideParenAtClosingParen(Pos),
    InsideParenAtClosingNestedParen(Pos),
    InsideParenContinuationLine(Pos),
    InsideParenNewlineStartFromBlock(Pos),
    InsideParenNewlineStart(Pos),
    InsideParenFromBlock(Pos),
    InsideParen(Pos),
    AfterBackslashDottedContinuation(Pos),
    AfterBackslashBlockContinuation(Pos),
    AfterBackslashAssignmentContinuation(Pos),
    AfterBackslashFirstLine(Pos),
    AfterBackslash(Pos),
    AfterBlockStart(Pos),
    AtDedenterBlockStart(Pos),
    AfterComment(Pos),
    AfterBlockEnd(Pos),
    AfterLine(Pos),
}

pub struct PythonIndent<'s, 'a> {
    python: Python<'s, 'a>,
}

impl<'s, 'a> PythonIndent<'s, 'a> {
    pub fn new(syntax: &'s Syntax<'a>, spec: &IndentSpec) -> Self {
        Self {
            python: Python::new(syntax, spec.widths()),
        }
    }

    fn context(&self, line: u32) -> Context {
        let py = &self.python;
        if line == 0 {
            return Context::NoIndent;
        }
        let bol = py.line_start(line);
        let ppss = py.ppss(bol);
        if let (Some(_), Some(start)) = (ppss.string, ppss.comment_or_string_start) {
            return if py.is_docstring(start) {
                Context::InsideDocstring(start)
            } else {
                Context::InsideString(start)
            };
        }
        if let Some(open) = ppss.innermost_start {
            return self.paren_context(line, open);
        }
        if ppss.comment.is_none()
            && let Some(backslash) = py.line_ends_backslash(line - 1)
        {
            return self.backslash_context(line, backslash);
        }
        let at = py.indentation_of(bol);
        let back = py.back_over_comments(at);
        if back > 0
            && py.chars().before(back) == Some(':')
            && let Some(block) = py.beginning_of_block(py.chars().prev(back))
        {
            return Context::AfterBlockStart(block);
        }
        if py.dedenter_statement(bol).is_some() {
            return Context::AtDedenterBlockStart(bol);
        }
        let mut p = at;
        while p > 0 && matches!(py.chars().before(p), Some(' ' | '\t' | '\n')) {
            p = py.chars().prev(p);
        }
        if p == 0 {
            return Context::NoIndent;
        }
        let statement = py.beginning_of_statement(py.chars().prev(p));
        let statement_line = py.line_of(statement);
        if py.comment_line(statement_line) {
            return Context::AfterComment(statement);
        }
        let end = py.syntax().text().line_range(statement_line).end;
        let last = py.beginning_of_statement(py.chars().prev(py.back_over_comments(end)));
        if BLOCK_ENDER.is_match(&py.rest(last)) {
            return Context::AfterBlockEnd(statement);
        }
        Context::AfterLine(statement)
    }

    /// `backslash` points just past the backslash.
    fn backslash_context(&self, line: u32, backslash: Pos) -> Context {
        let py = &self.python;
        if let Some(dot) = py.dotted_continuation(line) {
            return Context::AfterBackslashDottedContinuation(dot);
        }
        if let Some(block) = py.block_continuation(line) {
            return Context::AfterBackslashBlockContinuation(py.after_block_keyword(block));
        }
        if let Some(after) = py.assignment_continuation(line) {
            return Context::AfterBackslashAssignmentContinuation(after);
        }
        let backslash_line = py.line_of(backslash);
        if backslash_line == 0 || py.line_ends_backslash(backslash_line - 1).is_none() {
            return Context::AfterBackslashFirstLine(backslash);
        }
        Context::AfterBackslash(backslash)
    }

    fn paren_context(&self, line: u32, open: Pos) -> Context {
        let py = &self.python;
        let at = py.indentation_of(py.line_start(line));
        let after_open = py.chars().next(open);
        let starts_in_newline =
            py.line_of(py.syntax().forward_comment(after_open, COMMENT_LIMIT).0) != py.line_of(open);
        // Skip nested lists to find a continuation at the same depth as this line.
        let mut continuation = None;
        let mut p = py.indentation_of(py.line_start(line - 1));
        while let Some(inner) = py.paren(p) {
            if inner < open {
                break;
            }
            if inner == open {
                continuation = Some(p);
                break;
            }
            p = py.indentation_of(inner);
        }
        if py.syntax().class(at) == Class::Close {
            let after = py.chars().next(at);
            return if py.paren(after).is_none_or(|p| p != open) && py.ppss(after).innermost_start.is_none() {
                Context::InsideParenAtClosingParen(open)
            } else {
                Context::InsideParenAtClosingNestedParen(open)
            };
        }
        if let Some(previous) = continuation {
            return Context::InsideParenContinuationLine(previous);
        }
        if starts_in_newline {
            return if BLOCK_START.is_match(&py.rest(py.indentation_of(open))) {
                Context::InsideParenNewlineStartFromBlock(open)
            } else {
                Context::InsideParenNewlineStart(open)
            };
        }
        let first = py.chars().skip_blanks(after_open);
        if BLOCK_START.is_match(&py.rest(py.beginning_of_statement(open))) {
            Context::InsideParenFromBlock(first)
        } else {
            Context::InsideParen(first)
        }
    }

    /// The possible columns of line `line`, deepest last.
    fn levels(&self, line: u32) -> Vec<u32> {
        let py = &self.python;
        let offset = py.offset();
        let step = offset.max(1) as usize;
        let up_to = |column: u32| -> Vec<u32> {
            let mut levels: Vec<u32> = (0..column).step_by(step).collect();
            levels.push(column);
            levels
        };
        match self.context(line) {
            Context::NoIndent => vec![0],
            Context::AfterLine(at)
            | Context::AfterComment(at)
            | Context::InsideString(at)
            | Context::AfterBackslash(at)
            | Context::InsideParenContinuationLine(at) => up_to(py.indentation(at)),
            Context::InsideParenAtClosingParen(open) | Context::InsideParenAtClosingNestedParen(open) => {
                let after = py.chars().next(open);
                let rest = py.rest(after);
                let rest = rest.trim_start();
                if rest.is_empty() || rest.starts_with('#') {
                    up_to(py.indentation(open))
                } else {
                    up_to(py.column(after))
                }
            }
            Context::InsideDocstring(start) => {
                let current = py.indentation(py.line_start(line));
                up_to(current.max(py.indentation(start)))
            }
            Context::AfterBlockStart(at)
            | Context::AfterBackslashFirstLine(at)
            | Context::AfterBackslashAssignmentContinuation(at)
            | Context::InsideParenNewlineStart(at) => up_to(py.indentation(at) + offset),
            Context::AfterBackslashBlockContinuation(at) => {
                let column = py.column(at);
                // A continuation at the block body's column would read as its first line: one more.
                up_to(if column == py.indentation(at) + offset {
                    column + offset
                } else {
                    column
                })
            }
            Context::InsideParen(at)
            | Context::InsideParenFromBlock(at)
            | Context::AfterBackslashDottedContinuation(at) => up_to(py.column(at)),
            Context::AfterBlockEnd(at) => up_to(py.indentation(at).saturating_sub(offset)),
            Context::AtDedenterBlockStart(bol) => {
                let mut levels: Vec<u32> = py
                    .dedenter_opening_blocks(bol)
                    .iter()
                    .map(|&p| py.indentation(p))
                    .collect();
                if levels.is_empty() {
                    levels.push(0);
                }
                levels.sort_unstable();
                levels
            }
            Context::InsideParenNewlineStartFromBlock(open) => up_to(py.indentation(open) + 2 * offset),
        }
    }

    pub fn colon_reindents(&self, line: u32) -> bool {
        let py = &self.python;
        py.dedenter_statement(py.line_start(line)).is_some()
    }

    /// With `previous`, cycle to a shallower level and wrap to the deepest.
    pub fn indent_column(&self, line: u32, previous: bool) -> u32 {
        let levels = self.levels(line);
        let deepest = levels.iter().copied().max().unwrap_or(0);
        if !previous {
            return deepest;
        }
        let current = self.python.indentation(self.python.line_start(line));
        let mut descending = levels;
        descending.sort_unstable_by(|a, b| b.cmp(a));
        descending
            .iter()
            .copied()
            .find(|&level| level < current)
            .unwrap_or(deepest)
    }

    fn region_skips(&self, line: u32) -> bool {
        let py = &self.python;
        if py.syntax().text().line_range(line).is_empty() {
            return true;
        }
        if line > 0 {
            let code_after_comment = py.comment_line(line - 1) && !py.comment_line(line);
            if code_after_comment || py.empty_line(line - 1) {
                return true;
            }
        }
        let start = py.line_start(line);
        if py.string(start).is_some() && !matches!(self.context(line), Context::InsideDocstring(_)) {
            return true;
        }
        BLOCK_START_OR_ENDER.is_match(&py.rest(py.indentation_of(start)))
    }
}

/// Each line sees the indentation changes on earlier lines.
pub fn indent_region(syntax: &Syntax<'_>, spec: &IndentSpec, first: u32, last: u32) -> Vec<(u32, String)> {
    indent_lines(syntax, spec, (first..=last).map(|line| (line, Request::Line)))
}

/// Plan selected lines and individual Tab presses in ascending line order.
/// Only Tab indents blank lines and cycles through previous levels.
pub fn indent_lines(
    syntax: &Syntax<'_>,
    spec: &IndentSpec,
    lines: impl IntoIterator<Item = (u32, Request)>,
) -> Vec<(u32, String)> {
    let mut text = syntax.text().clone();
    let mut overrides = syntax.overrides().clone();
    let cache = PpssCache::new();
    let mut out = Vec::new();
    for (line, request) in lines {
        let current = Syntax::new(&text, syntax.def(), &overrides, &cache);
        let indent = PythonIndent::new(&current, spec);
        if matches!(request, Request::Line) && indent.region_skips(line) {
            continue;
        }
        let column = indent.indent_column(line, matches!(request, Request::Tab { repeated: true }));
        let range = text.line_range(line);
        let indentation = current
            .chars()
            .string(range.start, current.chars().skip_blanks(range.start));
        let new = super::indent_line_to(&indentation, column, spec.tab_width, spec.use_tabs);
        if new == indentation {
            continue;
        }
        let mut builder = ned_text::ChangeSet::builder(text.len());
        builder.replace(range.start..range.start + indentation.len(), &new);
        let changes = builder.build();
        overrides.apply(&changes);
        changes.apply(&mut text);
        cache.invalidate_from(range.start, text.stamp());
        out.push((line, new));
    }
    out
}

#[cfg(test)]
mod tests {
    use ned_text::Text;

    use super::*;
    use crate::syntax::Overrides;

    fn tab(source: &str, line: u32) -> u32 {
        let text = Text::from(source);
        let def = &crate::syntax::lang::builtin("python").unwrap().syntax;
        let spec = crate::indent::lang::builtin("python").unwrap();
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let syntax = Syntax::new(&text, def, &overrides, &cache);
        PythonIndent::new(&syntax, spec).indent_column(line, false)
    }

    #[test]
    fn lines_after_a_backslash_follow_python_el() {
        // Expected values from Emacs 32.0.50 python-ts-mode.
        assert_eq!(tab("x = 1 + \\\n2\n", 1), 4, "an assignment's continuation");
        assert_eq!(
            tab("if a and \\\nb:\n    pass\n", 1),
            3,
            "a block header's continuation"
        );
        assert_eq!(
            tab("assert x, \\\n\"msg\"\n", 1),
            4,
            "the first line after a backslash"
        );
        assert_eq!(
            tab("foo = bar \\\n.baz()\n", 1),
            4,
            "a dotted line without a dot to align with"
        );
        assert_eq!(
            tab("assert x, \\\n    y, \\\nz\n", 2),
            4,
            "a later line after a backslash"
        );
        assert_eq!(
            tab("x = a.b(c) \\\n.d\n", 1),
            5,
            "a dotted line aligns with the last dot"
        );
    }

    #[test]
    fn async_loops_unicode_defs_and_comparisons() {
        assert_eq!(
            tab("async def f():\n    async for x in it:\n        pass\nelse:\n", 3),
            4
        );
        assert_eq!(
            tab("def π():\n    \"\"\"doc\n            detail\n    \"\"\"", 2),
            12
        );
        assert_eq!(
            tab(
                "def f():\n    x != y\n    \"\"\"text\n            detail\n    \"\"\"",
                3
            ),
            4
        );
        let source = format!("if x:\n{}pass", "#\n".repeat(100_000));
        assert_eq!(tab(&source, 100_001), 4);
    }
}
