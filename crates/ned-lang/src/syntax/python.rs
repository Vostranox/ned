// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The navigation rules are derived from GNU Emacs's `python.el` (GPL-3.0-or-later).

use std::sync::LazyLock;

use ned_base::Pos;
use regex::Regex;

use super::columns::display_column;
use super::cursor::CharCursor;
use super::ppss::Ppss;
use super::{IndentWidths, Syntax};

pub(crate) const COMMENT_LIMIT: i64 = i64::MAX;

const BLOCK_KEYWORDS: &str = concat!(
    r"(?:def|class|if|elif|else|try|except|finally|for|while|with|match|case",
    r"|async\s+(?:def|for|with))\b",
);
pub(crate) const BLOCK_ENDERS: &str =
    r"(?:(?:break|continue|pass|raise|return)\b|(?:(?:os\._?|sys\.)?exit|quit)\s*\()";

pub(crate) static BLOCK_START: LazyLock<Regex> = LazyLock::new(|| pattern(&format!("^{BLOCK_KEYWORDS}")));
static BLOCK_START_AND_BLANKS: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!("^{BLOCK_KEYWORDS}[ \t]*")));
static DEDENTER: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?:elif|else|except|finally|case)\b"));
pub(crate) static BLOCK_ENDER: LazyLock<Regex> = LazyLock::new(|| pattern(&format!("^{BLOCK_ENDERS}")));
/// Region indentation leaves block starts, dedenters and block enders alone.
pub(crate) static BLOCK_START_OR_ENDER: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!("^(?:{BLOCK_KEYWORDS}|{BLOCK_ENDERS})")));
static DEFUN_START: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^(?:def|class|async\s+def)\b(?:\s|\\\n)+[\p{XID_Start}_]"));
/// Match plain and augmented assignments while excluding comparisons.
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"[^-+/&^~|*<>!=%\n](?:\+=|-=|\*=|/=|//=|%=|\*\*=|>>=|<<=|&=|\^=|\|=|=)[^-+/&^~|*<>=%\n]")
});

pub(crate) static STRING_START: LazyLock<Regex> = LazyLock::new(|| pattern(r#"^[uU]?[rR]?["']"#));

#[expect(clippy::expect_used, reason = "the patterns are constants")]
fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a valid pattern")
}

pub struct Python<'s, 'a> {
    syntax: &'s Syntax<'a>,
    widths: IndentWidths,
}

impl<'s, 'a> Python<'s, 'a> {
    pub fn new(syntax: &'s Syntax<'a>, widths: IndentWidths) -> Self {
        Self { syntax, widths }
    }

    pub(crate) fn syntax(&self) -> &'s Syntax<'a> {
        self.syntax
    }

    pub(crate) fn offset(&self) -> u32 {
        self.widths.offset
    }

    pub(crate) fn chars(&self) -> &'s CharCursor<'a> {
        self.syntax.chars()
    }

    pub(crate) fn rest(&self, pos: Pos) -> String {
        self.chars().string(pos, self.chars().line_end(pos))
    }

    pub(crate) fn indentation_of(&self, pos: Pos) -> Pos {
        self.chars().indentation_of(pos)
    }

    pub(crate) fn indentation(&self, pos: Pos) -> u32 {
        self.column(self.indentation_of(pos))
    }

    pub(crate) fn column(&self, pos: Pos) -> u32 {
        display_column(self.syntax.text(), pos, self.widths.tab_width)
    }

    pub(crate) fn line_start(&self, line: u32) -> Pos {
        self.syntax.text().line_range(line).start
    }

    pub(crate) fn line_of(&self, pos: Pos) -> u32 {
        self.syntax.text().line_of(pos)
    }

    pub(crate) fn ppss(&self, pos: Pos) -> Ppss {
        self.syntax.ppss(pos)
    }

    pub(crate) fn paren(&self, pos: Pos) -> Option<Pos> {
        self.ppss(pos).innermost_start
    }

    pub(crate) fn string(&self, pos: Pos) -> Option<Pos> {
        let ppss = self.ppss(pos);
        ppss.string.and(ppss.comment_or_string_start)
    }

    pub(crate) fn in_context(&self, pos: Pos) -> bool {
        let ppss = self.ppss(pos);
        ppss.innermost_start.is_some() || ppss.in_string_or_comment()
    }

    /// The position just after a trailing backslash. Starting at `line`, continue to the next line while
    /// inside parens unless the current line ends with a backslash.
    pub(crate) fn line_ends_backslash(&self, mut line: u32) -> Option<Pos> {
        loop {
            let range = self.syntax.text().line_range(line);
            let end = range.end;
            if end >= self.syntax.len() && range.start >= self.syntax.len() {
                return None;
            }
            let backslash = self.chars().before(end) == Some('\\');
            if self.paren(end).is_some() && !backslash && end < self.syntax.len() {
                line += 1;
                continue;
            }
            return backslash.then_some(end);
        }
    }

    fn backslash_continuation(&self, line: u32) -> bool {
        let back = self.back_over_comments(self.indentation_of(self.line_start(line)));
        line > 0 && self.line_of(back) == line - 1 && self.line_ends_backslash(line - 1).is_some()
    }

    pub(crate) fn block_continuation(&self, line: u32) -> Option<Pos> {
        if !self.backslash_continuation(line) {
            return None;
        }
        let at = self.indentation_of(self.line_start(line - 1));
        BLOCK_START.is_match(&self.rest(at)).then_some(at)
    }

    pub(crate) fn after_block_keyword(&self, start: Pos) -> Pos {
        BLOCK_START_AND_BLANKS
            .find(&self.rest(start))
            .map_or(start, |m| start + m.end())
    }

    pub(crate) fn assignment_continuation(&self, line: u32) -> Option<Pos> {
        if !self.backslash_continuation(line) {
            return None;
        }
        self.assignment_on_line(self.indentation_of(self.line_start(line - 1)))
    }

    /// The match includes the character after the operator. Skip blanks after that match.
    fn assignment_on_line(&self, from: Pos) -> Option<Pos> {
        let rest = self.rest(from);
        let mut search = 0;
        while let Some(m) = ASSIGNMENT.find_at(&rest, search) {
            let last = m.as_str().chars().next_back().map_or(0, char::len_utf8);
            if !self.in_context(from + m.end() - last) {
                return Some(self.chars().skip_blanks(from + m.end()));
            }
            search = m.end();
        }
        None
    }

    pub(crate) fn assignment_statement(&self, pos: Pos) -> bool {
        self.assignment_on_line(self.beginning_of_statement(pos))
            .is_some()
    }

    /// Align a leading `.` after a backslash with the last dot of the preceding
    /// logical line outside parens, strings and comments.
    pub(crate) fn dotted_continuation(&self, line: u32) -> Option<Pos> {
        if self.chars().at(self.indentation_of(self.line_start(line))) != Some('.') {
            return None;
        }
        let mut previous = line;
        loop {
            previous = previous.checked_sub(1)?;
            if previous == 0 || self.paren(self.line_start(previous)).is_none() {
                break;
            }
        }
        let range = self.syntax.text().line_range(previous);
        let mut at = range.end;
        while at > range.start {
            at = self.chars().prev(at);
            if self.chars().at(at) == Some('.') && !self.in_context(at) {
                return Some(at);
            }
        }
        None
    }

    pub fn beginning_of_statement(&self, pos: Pos) -> Pos {
        let mut p = self.chars().line_start(pos);
        while p > 0 {
            let ppss = self.ppss(p);
            let inside = ppss
                .innermost_start
                .or(ppss.string.and(ppss.comment_or_string_start));
            if let Some(start) = inside {
                p = self.chars().line_start(start);
                continue;
            }
            let line = self.line_of(p);
            if line > 0 && self.line_ends_backslash(line - 1).is_some() {
                p = self.line_start(line - 1);
                continue;
            }
            break;
        }
        self.indentation_of(p)
    }

    pub(crate) fn comment_line(&self, line: u32) -> bool {
        self.chars().at(self.indentation_of(self.line_start(line))) == Some('#')
    }

    pub(crate) fn empty_line(&self, line: u32) -> bool {
        let range = self.syntax.text().line_range(line);
        self.indentation_of(range.start) >= range.end
    }

    pub(crate) fn back_over_comments(&self, pos: Pos) -> Pos {
        let ppss = self.ppss(pos);
        let start = match (ppss.comment, ppss.comment_or_string_start) {
            (Some(_), Some(start)) => start,
            _ => pos,
        };
        self.syntax.forward_comment(start, -COMMENT_LIMIT).0
    }

    pub(crate) fn backward_block(&self, pos: Pos) -> Option<Pos> {
        let start = self.beginning_of_statement(pos);
        for line in (0..self.line_of(start)).rev() {
            let at = self.indentation_of(self.line_start(line));
            if BLOCK_START.is_match(&self.rest(at)) && !self.in_context(at) {
                let statement = self.beginning_of_statement(at);
                return (BLOCK_START.is_match(&self.rest(statement)) && statement != start)
                    .then_some(statement);
            }
        }
        None
    }

    pub(crate) fn beginning_of_block(&self, pos: Pos) -> Option<Pos> {
        let mut line = self.line_of(pos);
        loop {
            line = self.line_of(self.beginning_of_statement(self.line_start(line)));
            if line == 0 || !(self.comment_line(line) || self.empty_line(line)) {
                break;
            }
            line -= 1;
        }
        let start = self.beginning_of_statement(self.line_start(line));
        if BLOCK_START.is_match(&self.rest(start)) {
            return Some(start);
        }
        let matching = i64::from(self.indentation(start)) - i64::from(self.offset());
        let mut current = start;
        while let Some(block) = self.backward_block(current) {
            current = block;
            if i64::from(self.indentation(current)) <= matching {
                break;
            }
        }
        (BLOCK_START.is_match(&self.rest(current)) && i64::from(self.indentation(current)) == matching)
            .then_some(current)
    }

    pub(crate) fn dedenter_statement(&self, bol: Pos) -> Option<(Pos, &'static str)> {
        let start = self.beginning_of_statement(bol);
        if self.in_context(start) {
            return None;
        }
        let rest = self.rest(start);
        let found = DEDENTER.find(&rest)?.as_str();
        let word = ["elif", "else", "except", "finally", "case"]
            .into_iter()
            .find(|&keyword| keyword == found)?;
        if word == "case" {
            let back = self.back_over_comments(self.indentation_of(start));
            if back > 0 && self.chars().before(back) == Some(':') {
                return None;
            }
        }
        Some((start, word))
    }

    pub(crate) fn dedenter_opening_blocks(&self, bol: Pos) -> Vec<Pos> {
        let Some((dedenter, word)) = self.dedenter_statement(bol) else {
            return Vec::new();
        };
        let possible: &[&str] = match word {
            "elif" => &["elif", "if"],
            "else" => &["if", "elif", "except", "for", "while"],
            "except" => &["except", "try"],
            "finally" => &["else", "except", "try"],
            "case" => &["case"],
            _ => &[],
        };
        let current = self.line_of(dedenter);
        let mut collected: Vec<u32> = Vec::new();
        let mut opening = Vec::new();
        for line in (0..current).rev() {
            let at = self.indentation_of(self.line_start(line));
            let rest = self.rest(at);
            let Some(keyword) = BLOCK_START.find(&rest) else {
                continue;
            };
            if self.in_context(at) {
                continue;
            }
            let indentation = self.indentation(at);
            let shallower = collected.iter().min().is_none_or(|&min| indentation < min);
            if !collected.contains(&indentation)
                && shallower
                && self.only_deeper_lines_between(line, current, indentation)
            {
                collected.push(indentation);
                let keyword = keyword
                    .as_str()
                    .split_whitespace()
                    .next_back()
                    .unwrap_or_default();
                if possible.contains(&keyword) {
                    opening.push(at);
                }
            }
            if indentation == 0 {
                break;
            }
        }
        opening
    }

    fn only_deeper_lines_between(&self, from: u32, to: u32, indentation: u32) -> bool {
        (from + 1..to).all(|line| {
            let at = self.indentation_of(self.line_start(line));
            self.indentation(at) > indentation
                || self.empty_line(line)
                || self.comment_line(line)
                || self.paren(at).is_some()
                || self.string(at).is_some()
        })
    }

    /// PEP 257 also permits attribute docstrings after assignments and an additional
    /// docstring immediately after the first.
    pub(crate) fn is_docstring(&self, start: Pos) -> bool {
        let statement = self.beginning_of_statement(start);
        if self.assignment_statement(statement) || !STRING_START.is_match(&self.rest(statement)) {
            return false;
        }
        let indentation = self.indentation(statement);
        let mut first = statement;
        let mut strings = 1;
        while strings <= 2 {
            let Some(previous) = self.previous_statement(first) else {
                break;
            };
            if previous == first
                || self.indentation(previous) != indentation
                || !STRING_START.is_match(&self.rest(previous))
            {
                break;
            }
            first = previous;
            strings += 1;
        }
        if strings > 2 {
            return false;
        }
        let back = self.back_over_comments(first);
        if back == 0 {
            // Leading comments and blanks may precede the module docstring.
            let after = self.syntax.forward_comment(0, i64::MAX).0;
            return STRING_START.is_match(&self.rest(after));
        }
        let before = self.beginning_of_statement(self.chars().prev(back));
        self.assignment_statement(before) || self.defun_start(before)
    }

    fn previous_statement(&self, statement: Pos) -> Option<Pos> {
        let back = self.back_over_comments(statement);
        (back > 0).then(|| self.beginning_of_statement(self.chars().prev(back)))
    }

    fn defun_start(&self, pos: Pos) -> bool {
        let at = self.indentation_of(pos);
        !self.in_context(self.chars().line_start(pos)) && DEFUN_START.is_match(&self.rest(at))
    }

    /// Stay put in strings and comments. Use `up_list` inside parens, otherwise find the enclosing block.
    pub fn backward_up_list<E>(&self, pos: Pos, up_list: impl Fn(Pos) -> Result<Pos, E>) -> Result<Pos, E> {
        let ppss = self.ppss(pos);
        if ppss.in_string_or_comment() {
            return Ok(pos);
        }
        if ppss.innermost_start.is_some() {
            return up_list(pos);
        }
        let statement = self.beginning_of_statement(pos);
        let indentation = self.indentation(pos);
        if indentation > 0 && pos == statement && BLOCK_START.is_match(&self.rest(statement)) {
            let mut block = pos;
            while let Some(previous) = self.backward_block(block) {
                block = previous;
                if self.indentation(previous) < indentation {
                    break;
                }
            }
            return Ok(if pos > block { block } else { pos });
        }
        Ok(self.beginning_of_block(pos).unwrap_or(pos))
    }
}
