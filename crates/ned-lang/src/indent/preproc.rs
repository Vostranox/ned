// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! tree-sitter-c nests branches under conditionals, adding unwanted indentation.
//! Parse whole top-level constructs with directive lines excluded, keeping byte positions.
//! Indent directives and their continuations using the original tree.
//! A backslash or a block comment opened on a directive can extend it across lines.

use std::ops::{Range, RangeInclusive};
use std::sync::LazyLock;
use std::time::Duration;

use ned_base::{CancelToken, Pos};
use ned_text::Text;
use tree_sitter::{Language, Parser, Point, Tree};

use crate::parse::Deadline;
use crate::syntax::{ScanState, Syntax};

/// Limit searching and parsing on the editor thread. Larger windows go to a worker.
pub const FOREGROUND_BYTES: Pos = 32 * 1024;

#[derive(Default)]
pub struct CodeView {
    lines: Range<u32>,
    /// Sorted ranges of whole directive lines, including their line breaks.
    directives: Vec<Range<Pos>>,
    /// Absent if the window lacks directives or code, or the parse fails.
    tree: Option<Tree>,
}

impl CodeView {
    pub fn new(syntax: &Syntax<'_>, language: &Language, lines: RangeInclusive<u32>) -> Self {
        static NEVER: LazyLock<CancelToken> = LazyLock::new(CancelToken::never);
        let block = *lines.start()..lines.end() + 1;
        let mut blocks = std::slice::from_ref(&block);
        Self::window(syntax, language, &mut blocks, Pos::MAX, &NEVER, None).unwrap_or_default()
    }

    /// Prepare one view per overlapping group of requests sorted by start line. A foreground
    /// search that exceeds its byte or time budget can run again on a worker.
    pub fn prepare(
        syntax: &Syntax<'_>,
        language: &Language,
        mut blocks: &[Range<u32>],
        limit: Pos,
        cancel: &CancelToken,
    ) -> Option<Vec<Self>> {
        let deadline = (limit != Pos::MAX).then(|| Deadline::after(|| None, Duration::from_millis(8)));
        let mut views = Vec::new();
        while !blocks.is_empty() {
            if deadline.is_some_and(|d| d.expired()) {
                return None;
            }
            views.push(Self::window(
                syntax,
                language,
                &mut blocks,
                limit,
                cancel,
                deadline,
            )?);
        }
        Some(views)
    }

    pub fn at(views: &[Self], line: u32) -> Option<&Self> {
        let i = views.partition_point(|v| v.lines.end <= line);
        views.get(i).filter(|v| v.lines.start <= line)
    }

    fn window(
        syntax: &Syntax<'_>,
        language: &Language,
        blocks: &mut &[Range<u32>],
        limit: Pos,
        cancel: &CancelToken,
        deadline: Option<Deadline>,
    ) -> Option<Self> {
        let text = syntax.text();
        let lines = blocks.split_off_first()?;
        let mut first = lines.start;
        let mut end = lines.end.max(first + 1);
        let right = text.line_range(end).start;
        while !starts_top_level(syntax, first, right.saturating_sub(limit), limit, cancel)? {
            first -= 1;
        }
        let left = text.line_range(first).start;
        loop {
            while let Some((next, rest)) = blocks.split_first()
                && next.start < end
            {
                end = end.max(next.end);
                *blocks = rest;
            }
            if limit != Pos::MAX && text.line_range(end).start - left > limit {
                return None;
            }
            if end >= text.line_count()
                || starts_top_level(syntax, end, left.saturating_sub(limit), limit, cancel)?
            {
                break;
            }
            end += 1;
        }
        let directives = directives(syntax, first..end, cancel)?;
        let mut tree = None;
        if !directives.is_empty() {
            let window = left..text.line_range(end).start;
            if let Some(mut parser) = parser(language, &code_ranges(text, window, &directives)) {
                tree = Some(crate::parse::parse(&mut parser, text, None, cancel, deadline).ok()?);
            }
        }
        Some(Self {
            lines: first..end,
            directives,
            tree,
        })
    }

    pub fn directives(&self) -> &[Range<Pos>] {
        &self.directives
    }

    pub fn tree(&self) -> Option<&Tree> {
        self.tree.as_ref()
    }
}

pub fn directive_at(directives: &[Range<Pos>], pos: Pos) -> Option<&Range<Pos>> {
    let i = directives.partition_point(|directive| directive.end <= pos);
    directives.get(i).filter(|directive| directive.start <= pos)
}

/// A partial parse must start where it would agree with a full parse.
/// Column zero alone can still be a continuation of the preceding statement.
fn starts_top_level(
    syntax: &Syntax<'_>,
    line: u32,
    floor: Pos,
    limit: Pos,
    cancel: &CancelToken,
) -> Option<bool> {
    let (text, chars) = (syntax.text(), syntax.chars());
    let start = text.line_range(line).start;
    if start < floor || cancel.is_cancelled() {
        return None;
    }
    if line == 0 {
        return Some(true);
    }
    let continued = chars.before(text.line_range(line - 1).end) == Some('\\');
    if continued || chars.at(start).is_none_or(|c| c.is_whitespace() || c == '#') {
        return Some(false);
    }
    let at_top = |pos: Pos| {
        let state = syntax.state_while(pos, limit, Some(cancel))?;
        Some(state.depth() == 0 && !state.in_construct())
    };
    for range in (0..line).rev().map(|l| text.line_range(l)) {
        if range.start < floor || cancel.is_cancelled() {
            return None;
        }
        let bol = chars.skip_blanks(range.start);
        if bol == range.end || chars.at(bol) == Some('#') {
            continue;
        }
        let end = chars.skip_blanks_back(range.end, range.start);
        if !matches!(chars.before(end), Some(';' | '}')) || !at_top(end)? {
            return Some(false);
        }
        break;
    }
    at_top(start)
}

fn directives(syntax: &Syntax<'_>, lines: Range<u32>, cancel: &CancelToken) -> Option<Vec<Range<Pos>>> {
    let (text, chars) = (syntax.text(), syntax.chars());
    let mut found = Vec::new();
    // A scan from the window's start finds the `#`s inside a comment or a string.
    let mut scanned = text.line_range(lines.start).start;
    let mut state = ScanState::default();
    let mut line = lines.start;
    while line < lines.end {
        if cancel.is_cancelled() {
            return None;
        }
        let first = text.line_range(line);
        line += 1;
        let bol = chars.skip_blanks(first.start);
        if chars.at(bol) != Some('#') {
            continue;
        }
        state = syntax.fontify_from(&state, scanned, bol);
        scanned = bol;
        if state.in_construct() {
            continue;
        }
        let mut last_end = first.end;
        while line < lines.end {
            if cancel.is_cancelled() {
                return None;
            }
            let next = text.line_range(line);
            state = syntax.fontify_from(&state, scanned, next.start);
            scanned = next.start;
            let in_its_comment = state.in_comment() && state.construct_start().is_some_and(|at| at >= bol);
            if chars.before(last_end) != Some('\\') && !in_its_comment {
                break;
            }
            last_end = next.end;
            line += 1;
        }
        found.push(first.start..text.line_range(line).start);
    }
    Some(found)
}

fn code_ranges(text: &Text, window: Range<Pos>, directives: &[Range<Pos>]) -> Vec<tree_sitter::Range> {
    let point = |pos: Pos| {
        let row = text.line_of(pos);
        Point::new(row as usize, pos - text.line_range(row).start)
    };
    let mut ranges = Vec::new();
    let mut from = window.start;
    let gaps = directives
        .iter()
        .map(|directive| (directive.start, directive.end));
    for (start, end) in gaps.chain(std::iter::once((window.end, window.end))) {
        if start > from {
            ranges.push(tree_sitter::Range {
                start_byte: from,
                end_byte: start,
                start_point: point(from),
                end_point: point(start),
            });
        }
        from = end;
    }
    ranges
}

/// An empty range list would parse the whole file.
fn parser(language: &Language, ranges: &[tree_sitter::Range]) -> Option<Parser> {
    if ranges.is_empty() {
        return None;
    }
    let mut parser = Parser::new();
    parser.set_language(language).ok()?;
    parser.set_included_ranges(ranges).ok()?;
    Some(parser)
}
