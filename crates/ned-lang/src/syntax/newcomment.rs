// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `edit.comment_line` uncomments a range only if it contains just comments
//! and blanks. A block ender can be removed even when it lies past the range.

use std::borrow::Cow;
use std::ops::Range;

use ned_base::Pos;
use regex::Regex;

use super::Syntax;
use super::columns::{indentation_width, next_tab_stop};
use super::ppss::ParseState;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub range: Range<Pos>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentPlan {
    pub uncomment: bool,
    /// The edits, sorted and disjoint.
    pub edits: Vec<TextEdit>,
}

#[derive(Clone, Debug)]
pub struct CommentSpec {
    start: String,
    end: String,
    padding: String,
    add: usize,
    use_syntax: bool,
    pub(super) lua_long_comments: bool,
    start_skip: Regex,
    start_search: Regex,
    end_skip: Regex,
    end_search: Regex,
    /// The starter to remove when uncommenting, anchored at the start. Its last character may repeat and
    /// one space may follow.
    starter: Regex,
}

#[derive(Clone, Copy, Debug)]
pub struct CommentSyntax<'a> {
    pub start: &'a str,
    pub end: &'a str,
    /// A comment starter and the blanks after it (Rust regex syntax).
    pub start_skip: &'a str,
    /// Blanks and a comment ender (Rust regex syntax).
    pub end_skip: &'a str,
    /// Whether to use the syntax table to recognise comments. Otherwise use the regexes.
    pub use_syntax: bool,
    /// Extra copies of a one-character starter.
    pub add: usize,
}

impl CommentSpec {
    pub fn new(syntax: CommentSyntax<'_>) -> Result<Self, regex::Error> {
        let core = syntax.start.trim();
        let left = &syntax.start[..syntax.start.len() - syntax.start.trim_start().len()];
        let optional = |chars: &str| {
            chars
                .chars()
                .map(|c| format!("{}?", regex::escape(&c.to_string())))
                .collect::<String>()
        };
        let starter = format!(
            "^{}{}+{}",
            optional(left),
            regex::escape(core),
            optional(&padded_right(syntax.start, " "))
        );
        Ok(Self {
            start: syntax.start.to_owned(),
            end: syntax.end.to_owned(),
            padding: " ".to_owned(),
            add: syntax.add,
            use_syntax: syntax.use_syntax,
            lua_long_comments: false,
            start_skip: Regex::new(&format!("^(?:{})", syntax.start_skip))?,
            start_search: Regex::new(syntax.start_skip)?,
            end_skip: Regex::new(&format!("(?:{})$", syntax.end_skip))?,
            end_search: Regex::new(syntax.end_skip)?,
            starter: Regex::new(&starter)?,
        })
    }

    pub(crate) fn empty_starter(&self) -> bool {
        !self.use_syntax && self.start_skip.is_match("")
    }

    /// The delimiters without padding. Line comments have an empty end.
    pub fn delimiters(&self) -> (&str, &str) {
        (self.start.trim(), self.end.trim())
    }

    pub fn insert_start(&self) -> String {
        let core = self.start.trim();
        let left = &self.start[..self.start.len() - self.start.trim_start().len()];
        let repeats = if core.chars().count() == 1 { self.add } else { 0 };
        let last = core.chars().last().map(String::from).unwrap_or_default();
        format!(
            "{left}{core}{}{}",
            last.repeat(repeats),
            padded_right(&self.start, &self.padding)
        )
    }

    pub fn insert_end(&self) -> String {
        let core = self.end.trim_start();
        if core.is_empty() {
            return String::new();
        }
        let own = &self.end[..self.end.len() - core.len()];
        let extra = &self.padding[own.len().min(self.padding.len())..];
        format!("{extra}{own}{core}")
    }

    pub fn comment_lines(&self, syntax: &Syntax<'_>, first: u32, last: u32, tab_width: u32) -> CommentPlan {
        let text = syntax.text();
        let begin = text.line_range(first).start;
        let end = text.line_range(last).end;
        if self.only_comments(syntax, begin, end) {
            CommentPlan {
                uncomment: true,
                edits: self.uncomment(syntax, begin, end),
            }
        } else {
            self.insert_lines(syntax, first, last, tab_width)
        }
    }

    /// Add markers without interpreting existing text as a comment to remove.
    pub fn insert_lines(&self, syntax: &Syntax<'_>, first: u32, last: u32, tab_width: u32) -> CommentPlan {
        CommentPlan {
            uncomment: false,
            edits: self.comment(syntax, first, last, tab_width),
        }
    }

    fn only_comments(&self, syntax: &Syntax<'_>, begin: Pos, end: Pos) -> bool {
        end <= self.skip_comments(syntax, begin)
    }

    fn skip_comments(&self, syntax: &Syntax<'_>, from: Pos) -> Pos {
        if self.use_syntax {
            return syntax.forward_comment(from, i64::MAX).0;
        }
        let mut pos = from;
        loop {
            let (after, skipped) = syntax.forward_comment(pos, 1);
            pos = after;
            if skipped {
                continue;
            }
            match self.regex_comment_end(syntax, pos) {
                Some(Ok(after)) if after > pos => pos = after,
                Some(Ok(_)) => return pos,
                Some(Err(stop)) => return stop,
                None => return pos,
            }
        }
    }

    /// `None` means no opener, `Err` an unterminated comment at the end of the syntax range.
    /// Search line by line to avoid copying the rest of the text.
    fn regex_comment_end(&self, syntax: &Syntax<'_>, pos: Pos) -> Option<Result<Pos, Pos>> {
        let mut from = pos + self.start_skip.find(&rest_of_line(syntax, pos))?.end();
        loop {
            let next = syntax.chars().next_line_start(from).min(syntax.end());
            let line = syntax.text().slice(from..next).to_cow();
            if let Some(m) = self.end_search.find(&line) {
                return Some(Ok(from + m.end()));
            }
            if next >= syntax.end() {
                return Some(Err(syntax.end()));
            }
            from = next;
        }
    }

    fn comment(&self, syntax: &Syntax<'_>, first: u32, last: u32, tab_width: u32) -> Vec<TextEdit> {
        let text = syntax.text();
        let lines: Vec<(Range<Pos>, String)> = (first..=last)
            .map(|line| {
                let range = text.line_range(line);
                let content = text.slice(range.clone()).to_string();
                (range, content)
            })
            .collect();
        let Some(indent) = lines
            .iter()
            .filter(|(_, line)| !is_blank(line))
            .map(|(_, line)| indentation_width(line, tab_width))
            .min()
        else {
            return Vec::new();
        };
        let start = self.insert_start();
        let end = self.insert_end();
        let mut edits = Vec::new();
        for (range, line) in lines.iter().filter(|(_, line)| !is_blank(line)) {
            let split = column_split(line, indent, tab_width);
            let at = range.start + split.offset;
            let (replaced, text) = match split.tab {
                // A tab spans the column: it becomes spaces, with the starter among them.
                Some((before, after)) => (
                    at..at + 1,
                    format!(
                        "{}{start}{}",
                        " ".repeat(before as usize),
                        " ".repeat(after as usize)
                    ),
                ),
                None => (at..at, start.clone()),
            };
            edits.push(TextEdit {
                range: replaced,
                text,
            });
            if !end.is_empty() {
                edits.push(TextEdit {
                    range: range.end..range.end,
                    text: end.clone(),
                });
            }
        }
        edits
    }

    fn uncomment(&self, syntax: &Syntax<'_>, begin: Pos, end: Pos) -> Vec<TextEdit> {
        let mut edits = Vec::new();
        let mut pos = begin;
        while pos < end {
            let Some((start, inside)) = self.search_comment(syntax, pos, end) else {
                break;
            };
            let Some((comment_end, closed)) = self.comment_end(syntax, start) else {
                break;
            };
            if comment_end <= start {
                break;
            }
            let (starter_end, ender) = if self.lua_long_comments
                && let Some((body, end)) = lua_comment_body(&rest_of_line(syntax, start))
            {
                (start + body.start, Some(start + body.end..start + end))
            } else {
                let ender = if closed {
                    self.ender(syntax, start, comment_end)
                } else {
                    None
                };
                let limit = ender.as_ref().map_or(comment_end, |range| range.start);
                (self.starter_end(syntax, start, inside).min(limit), ender)
            };
            edits.push(TextEdit {
                range: start..starter_end,
                text: String::new(),
            });
            if let Some(ender) = ender {
                edits.push(TextEdit {
                    range: ender,
                    text: String::new(),
                });
            }
            pos = comment_end;
        }
        edits
    }

    /// Return the starter's position and the position past it and its padding.
    fn search_comment(&self, syntax: &Syntax<'_>, from: Pos, limit: Pos) -> Option<(Pos, Pos)> {
        let text = syntax.text();
        if !self.use_syntax {
            let rest = text.slice(from..limit).to_cow();
            let found = self.start_search.find(&rest)?;
            return Some((from + found.start(), from + found.end()));
        }
        let mut state = syntax.scan_to_comment(ParseState::default(), from, limit);
        if let (Some(string), Some(_)) = (state.string(), state.comment_or_string_start()) {
            // The search ended inside a string: try again as if `from` were inside that string.
            state = syntax.scan_to_comment(ParseState::in_string(string), from, limit);
        }
        state.comment()?;
        let start = state.comment_or_string_start().filter(|&start| start >= from)?;
        // `start_skip` can begin before the starter found by the syntax table.
        let line_start = syntax.line_start(start);
        let mut at = start;
        loop {
            if let Some(m) = self.start_skip.find(&rest_of_line(syntax, at)) {
                return Some((start, (at + m.end()).min(limit.max(start))));
            }
            if at <= line_start {
                return Some((start, start));
            }
            at = syntax.prev(at);
        }
    }

    /// Reaching the syntax range's end counts, but only a matched closer can
    /// be removed. A line comment can end in literal `*/`.
    fn comment_end(&self, syntax: &Syntax<'_>, start: Pos) -> Option<(Pos, bool)> {
        let (after, skipped) = syntax.forward_comment(start, 1);
        if skipped {
            return Some((after, true));
        }
        if !self.use_syntax
            && let Some(found) = self.regex_comment_end(syntax, start)
        {
            return Some(match found {
                Ok(end) => (end, true),
                Err(end) => (end, false),
            });
        }
        (after >= syntax.end()).then_some((after, false))
    }

    /// Remove at most one padding space so extra indentation survives uncommenting.
    fn starter_end(&self, syntax: &Syntax<'_>, start: Pos, inside: Pos) -> Pos {
        if let Some(m) = self.starter.find(&rest_of_line(syntax, start)) {
            return start + m.end();
        }
        let at = syntax.chars().skip_blanks_back(inside, start);
        let padded = syntax
            .text()
            .get_slice(at..at + self.padding.len())
            .is_some_and(|after| after.to_cow() == self.padding);
        if padded { at + self.padding.len() } else { at }
    }

    fn ender(&self, syntax: &Syntax<'_>, content_start: Pos, comment_end: Pos) -> Option<Range<Pos>> {
        let text = syntax.text();
        let line_start = syntax.line_start(comment_end);
        if line_start == comment_end {
            // The comment took its line break: nothing to remove at its end.
            return None;
        }
        let from = line_start.max(content_start);
        let tail = text.slice(from..comment_end).to_cow();
        let m = self.end_skip.find(&tail)?;
        let mut start = from + m.start();
        let rest_blank = text
            .slice(start..comment_end)
            .to_cow()
            .chars()
            .all(char::is_whitespace);
        if rest_blank {
            return None;
        }
        if start == line_start && start > content_start {
            // An ender on a line of its own goes with the line break before it.
            start = syntax.prev(start);
        }
        Some(start..comment_end)
    }
}

/// A Lua long comment uses the same number of equals signs in both delimiters.
fn lua_comment_body(line: &str) -> Option<(Range<usize>, usize)> {
    let line = line.trim_end_matches([' ', '\t']);
    let after = line.strip_prefix("--[")?;
    let equals = after.len() - after.trim_start_matches('=').len();
    let rest = after[equals..].strip_prefix('[')?;
    let close = format!("]{}]", &after[..equals]);
    let body = rest.strip_suffix(&close)?;
    if body.contains(&close) {
        return None;
    }
    let start = line.len() - rest.len() + usize::from(body.starts_with(' '));
    let end = line.len() - close.len() - usize::from(body.ends_with(' '));
    Some((start..end.max(start), line.len()))
}

fn rest_of_line<'t>(syntax: &Syntax<'t>, pos: Pos) -> Cow<'t, str> {
    let end = syntax.line_end(pos).min(syntax.end()).max(pos);
    syntax.text().slice(pos..end).to_cow()
}

fn padded_right(start: &str, padding: &str) -> String {
    let own = &start[start.trim_end().len()..];
    let extra = &padding[own.len().min(padding.len())..];
    format!("{own}{extra}")
}

fn is_blank(line: &str) -> bool {
    line.chars().all(|c| c == ' ' || c == '\t')
}

struct ColumnSplit {
    offset: usize,
    /// When a tab spans the column: the spaces it becomes before the column and after it.
    tab: Option<(u32, u32)>,
}

fn column_split(line: &str, target: u32, tab_width: u32) -> ColumnSplit {
    let mut column = 0;
    for (offset, c) in line.char_indices() {
        if column >= target {
            return ColumnSplit { offset, tab: None };
        }
        let next = if c == '\t' {
            next_tab_stop(column, tab_width)
        } else {
            column + 1
        };
        if next > target {
            return ColumnSplit {
                offset,
                tab: Some((target - column, next - target)),
            };
        }
        column = next;
    }
    ColumnSplit {
        offset: line.len(),
        tab: None,
    }
}

#[cfg(test)]
mod tests {
    use ned_text::Text;

    use super::*;
    use crate::syntax::lang::builtin;
    use crate::syntax::{Overrides, PpssCache};

    #[test]
    fn only_a_block_comment_loses_a_closing_delimiter_at_eof() {
        let lang = builtin("c").unwrap();
        let spec = lang.comment.as_ref().unwrap();
        for (source, expected) in [
            (r#"/* "strict": true, */"#, r#""strict": true,"#),
            (r#"// "x": 1, /* note */"#, r#""x": 1, /* note */"#),
        ] {
            let text = Text::from(source);
            let (cache, overrides) = (PpssCache::new(), Overrides::new());
            let syntax = Syntax::new(&text, &lang.syntax, &overrides, &cache);
            let plan = spec.comment_lines(&syntax, 0, 0, 4);
            let embedded = Text::from(format!("{source}\n```").as_str());
            let bounded =
                Syntax::new(&embedded, &lang.syntax, &overrides, &cache).narrowed(embedded.line_range(0));
            assert_eq!(spec.comment_lines(&bounded, 0, 0, 4), plan);
            let mut result = source.to_owned();
            for edit in plan.edits.into_iter().rev() {
                result.replace_range(edit.range, &edit.text);
            }
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn lua_long_comments_lose_only_a_complete_pair_on_one_line() {
        let lang = builtin("lua").unwrap();
        let spec = lang.comment.as_ref().unwrap();
        for (source, expected) in [
            ("--[[1]]\n", "1\n"),
            ("--[[ print(42) ]]\n", "print(42)\n"),
            ("  --[==[  a ]] b  ]==]", "   a ]] b "),
            ("--[[ ]]", ""),
            ("--[=[ x ]=] \t", "x \t"),
            ("--[=[ x ]]", "[=[ x ]]"),
            ("--[[ one\ntwo ]]\n", "[[ one\ntwo ]]\n"),
        ] {
            let text = Text::from(source);
            let (cache, overrides) = (PpssCache::new(), Overrides::new());
            let syntax = Syntax::new(&text, &lang.syntax, &overrides, &cache);
            let mut result = source.to_owned();
            for edit in spec.comment_lines(&syntax, 0, 0, 4).edits.into_iter().rev() {
                result.replace_range(edit.range, &edit.text);
            }
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn uncommenting_a_dash_comment_preserves_brackets_in_other_languages() {
        for name in ["haskell", "sql"] {
            let files = crate::pack::builtin()
                .iter()
                .find(|p| p.name() == name)
                .unwrap()
                .files();
            let pack = crate::Pack::parse(ned_base::LanguageId(0), &files).unwrap();
            let lang = &pack.def.syntax;
            let spec = lang.comment.as_ref().unwrap();
            let text = Text::from("--[[1]]\n");
            let (cache, overrides) = (PpssCache::new(), Overrides::new());
            let syntax = Syntax::new(&text, &lang.syntax, &overrides, &cache);
            let plan = spec.comment_lines(&syntax, 0, 0, 4);
            assert!(plan.uncomment, "{name}");
            assert_eq!(
                plan.edits,
                [TextEdit {
                    range: 0..2,
                    text: String::new()
                }],
                "{name}"
            );
        }
    }

    #[test]
    fn zero_width_skip_cannot_repeat_a_comment() {
        let spec = CommentSpec::new(CommentSyntax {
            start: "# ",
            end: "",
            start_skip: "^",
            end_skip: "^",
            use_syntax: false,
            add: 0,
        })
        .unwrap();
        let lang = builtin("c").unwrap();
        let text = Text::from("é");
        let (cache, overrides) = (PpssCache::new(), Overrides::new());
        let syntax = Syntax::new(&text, &lang.syntax, &overrides, &cache);
        assert_eq!(spec.skip_comments(&syntax, 0), 0);
        assert_eq!(spec.skip_comments(&syntax, 2), 2);
    }
}
