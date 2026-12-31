// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lisp indentation follows Emacs's `calculate-lisp-indent` and clojure-mode.
//! Use syntax tables so indentation works before the pack's grammar is built.
//! Each line sees the new indentation of earlier lines in the region.

use std::collections::HashMap;

use ned_base::{ColumnUnit, Pos};

use super::luadata::{self, Data, Table};
use crate::syntax::{Class, Flags, Ppss, Syntax};

const COMMENT_COLUMN: u32 = 40;

/// Common Lisp counts the innermost form as the first level in the method search.
const MAX_BACKTRACKING: usize = 3;

/// Built-in methods treat later positions alike. Cap the count to avoid walking long lists.
const POSITION_LIMIT: usize = 64;

/// cl-indent.el's settings, at their defaults.
const TAG_INDENTATION: u32 = 1;
const TAG_BODY_INDENTATION: u32 = 3;
const LOOP_KEYWORD_INDENTATION: u32 = 6;
const LOOP_FORMS_INDENTATION: u32 = 6;
const SIMPLE_LOOP_INDENTATION: u32 = 1;
const LAMBDA_LIST_KEYWORD_PARAMETER_INDENTATION: u32 = 2;

/// clojure-mode's `clojure-special-arg-indent-factor`.
const CLOJURE_SPECIAL_ARG_FACTOR: u32 = 2;

/// clojure-mode's `clojure-max-backtracking`.
const CLOJURE_MAX_BACKTRACKING: usize = 3;

/// Emacs Lisp indents local definitions in these forms like `defun`.
const ELISP_LOCAL_DEFFORMS: [&str; 5] = [
    "cl-flet",
    "cl-labels",
    "cl-macrolet",
    "cl-flet*",
    "cl-symbol-macrolet",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Style {
    #[default]
    Elisp,
    Scheme,
    CommonLisp,
    Clojure,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Method {
    /// `defun` (`:defn` in Clojure): a body after the first line.
    Defun,
    /// N distinguished arguments, then a body.
    Count(u32),
    /// A named `let` in Scheme has two distinguished arguments.
    SchemeLet,
    /// A Common Lisp method list (`(4 &lambda &body)`), or a Clojure spec list (`(2 nil nil (:defn))`:
    /// the form's own spec, then those of the lists among its arguments).
    List(Vec<Elem>),
    Function(ClFunction),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Elem {
    /// `nil`: the default indentation.
    Nil,
    /// An explicit indentation from the list's open paren.
    Int(i64),
    /// `&lambda`: a lambda list, indented by 4.
    Lambda,
    Body,
    /// `&rest`: the next element applies to every remaining argument.
    Rest,
    /// `(&whole X . REST)`: X for the argument itself, REST for its elements.
    Whole(Box<Elem>, Vec<Elem>),
    Function(ClFunction),
    Defn,
    List(Vec<Elem>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClFunction {
    Tagbody,
    Do,
    /// Qualifiers can shift the lambda list past its usual position.
    Defmethod,
    /// Indent `lambda` bodies within a `function` form or on their own.
    LambdaHack,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LispIndent {
    style: Style,
    forms: HashMap<Box<str>, Method>,
    body_indent: u32,
    /// Whether `[` and `{` open data whose elements line up one column after the bracket (vectors and
    /// maps in Fennel and Janet).
    data_brackets: bool,
    lone_comment_column: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LispIndentError(String);

impl LispIndent {
    pub fn new(style: Style, forms: impl IntoIterator<Item = (String, Method)>) -> Self {
        Self {
            style,
            forms: forms
                .into_iter()
                .map(|(name, m)| (name.into_boxed_str(), m))
                .collect(),
            body_indent: 2,
            data_brackets: false,
            lone_comment_column: true,
        }
    }

    /// Use the string `"nil"` to keep a default argument position in a method list.
    pub fn from_lua(source: &str) -> Result<Self, LispIndentError> {
        let data = luadata::parse(source).map_err(|e| LispIndentError(e.to_string()))?;
        let table = data
            .as_table()
            .ok_or_else(|| LispIndentError("indent.lua returns no table".to_owned()))?;
        let style = match table.get("style").and_then(Data::as_str) {
            None | Some("elisp") => Style::Elisp,
            Some("scheme") => Style::Scheme,
            Some("common-lisp") => Style::CommonLisp,
            Some("clojure") => Style::Clojure,
            Some(other) => return Err(LispIndentError(format!("unknown style {other:?}"))),
        };
        let mut forms = Vec::new();
        if let Some(Data::Table(t)) = table.get("forms") {
            for (name, value) in &t.fields {
                let method = method(value)
                    .ok_or_else(|| LispIndentError(format!("form {name:?}: bad method {value:?}")))?;
                forms.push((name.clone(), method));
            }
        }
        let mut indent = Self::new(style, forms);
        if let Some(n) = table.get("body_indent").and_then(Data::as_int) {
            indent.body_indent =
                u32::try_from(n).map_err(|_| LispIndentError("bad body_indent".to_owned()))?;
        }
        indent.data_brackets = matches!(table.get("data_brackets"), Some(Data::Bool(true)));
        indent.lone_comment_column = match table.get("lone_comment").and_then(Data::as_str) {
            None | Some("column") => true,
            Some("keep") => false,
            Some(other) => return Err(LispIndentError(format!("unknown lone_comment {other:?}"))),
        };
        Ok(indent)
    }

    pub fn style(&self) -> Style {
        self.style
    }

    pub fn method(&self, name: &str) -> Option<&Method> {
        self.forms.get(name)
    }

    /// `None` leaves string contents, `;;;` lines and any preserved lone comments in place.
    pub fn column(&self, syntax: &Syntax<'_>, tab_width: u32, line: u32) -> Option<u32> {
        let cx = Cx::new(syntax, tab_width);
        let bol = syntax.text().line_range(line).start;
        let state = cx.lisp_ppss(bol);
        let indent = self.calculate(&cx, bol, &state)?;
        cx.comment_line(bol, indent.column(), self.lone_comment_column)
    }

    /// Skip empty lines and lines starting in a string, but indent whitespace-only lines.
    pub fn region(
        &self,
        syntax: &Syntax<'_>,
        tab_width: u32,
        first: u32,
        last: u32,
        to: impl Fn(&str, u32) -> String,
    ) -> Vec<(u32, String)> {
        let mut cx = Cx::new(syntax, tab_width);
        let text = syntax.text();
        let mut changes = Vec::new();
        let start = text.line_range(first).start;
        let initial = cx.lisp_ppss(start);
        // The cached indentation per depth, innermost last.
        let mut stack: Vec<Option<u32>> = vec![None; usize::try_from(initial.depth.max(0)).unwrap_or(0) + 1];
        let mut depth = initial.depth;
        for line in first..=last {
            let range = text.line_range(line);
            let bol = range.start;
            let state = if line == first {
                initial.clone()
            } else {
                cx.lisp_ppss(bol)
            };
            if state.string.is_some() {
                continue;
            }
            let indent = if line == first {
                self.calculate(&cx, bol, &state).map(Indent::column)
            } else {
                let delta = state.depth - depth;
                depth = state.depth;
                if delta < 0 {
                    let keep = stack
                        .len()
                        .saturating_sub(usize::try_from(-delta).unwrap_or(usize::MAX));
                    stack.truncate(keep);
                } else {
                    stack.extend(std::iter::repeat_n(None, usize::try_from(delta).unwrap_or(0)));
                }
                match stack.last().copied() {
                    None => {
                        // A syntax error above left a negative depth. Restart the indentation stack here.
                        stack.push(None);
                        None
                    }
                    Some(Some(cached)) => Some(cached),
                    Some(None) => match self.calculate(&cx, bol, &state) {
                        Some(Indent::Column(c)) => {
                            if let Some(top) = stack.last_mut() {
                                *top = Some(c);
                            }
                            Some(c)
                        }
                        Some(Indent::Rest(c, _)) => Some(c),
                        None => None,
                    },
                }
            };
            if range.is_empty() {
                continue;
            }
            let Some(column) = indent.and_then(|c| cx.comment_line(bol, c, self.lone_comment_column)) else {
                continue;
            };
            let current = cx.indentation(line);
            let new = to(&current, column);
            if new != current {
                cx.moved.insert(line, (current.len(), new.clone()));
                changes.push((line, new));
            }
        }
        changes
    }

    fn calculate(&self, cx: &Cx<'_, '_>, indent_point: Pos, state: &Ppss) -> Option<Indent> {
        if state.string.is_some() {
            return None;
        }
        let (Some(containing), true) = (state.innermost_start, state.depth > 0) else {
            return Some(Indent::Column(0));
        };
        let syntax = cx.syntax;
        let after_open = syntax.next(containing);
        let Some(last_sexp) = state.last_sexp_start.filter(|&l| l >= after_open) else {
            return Some(Indent::Column(cx.column(after_open)));
        };
        let whitespace_after_open = syntax.class(after_open) == Class::Whitespace;
        let first = cx.skip_to_sexp(after_open, last_sexp);
        let point = if syntax.class(first) == Class::Open {
            first
        } else if cx.next_line_start(first) > last_sexp {
            let under = if first == last_sexp || whitespace_after_open {
                first
            } else {
                let after = syntax.forward_sexp(first, 1).unwrap_or(last_sexp);
                cx.skip_to_sexp(after, last_sexp)
            };
            syntax.backward_prefix_chars(under)
        } else {
            let from = syntax.line_start(last_sexp);
            syntax.backward_prefix_chars(cx.skip_to_sexp(from, last_sexp))
        };
        let normal = cx.column(point);
        if self.data_brackets && matches!(syntax.char_at(containing), Some('[' | '{')) {
            return Some(Indent::Column(cx.column(after_open)));
        }
        let call = Call {
            indent_point,
            state,
            containing,
            last_sexp,
            normal,
        };
        self.indent_function(cx, &call)
            .or_else(|| cx.keyword_alignment(&call).map(Indent::Column))
            .or(Some(Indent::Column(normal)))
    }

    fn indent_function(&self, cx: &Cx<'_, '_>, call: &Call<'_>) -> Option<Indent> {
        match self.style {
            Style::Elisp | Style::Scheme => self.elisp_indent(cx, call),
            Style::CommonLisp => self.cl_indent(cx, call),
            Style::Clojure => self.clojure_indent(cx, call),
        }
    }

    fn elisp_indent(&self, cx: &Cx<'_, '_>, call: &Call<'_>) -> Option<Indent> {
        let syntax = cx.syntax;
        let head = cx.skip_to_sexp(syntax.next(call.containing), call.last_sexp);
        if !cx.symbol_at(head) {
            if self.style == Style::Elisp && cx.local_defform(call.state) {
                return self.defform(cx, call);
            }
            let mut point = head;
            if cx.next_line_start(head) <= call.last_sexp {
                point = cx.skip_to_sexp(syntax.line_start(call.last_sexp), call.last_sexp);
            }
            return Some(Indent::Column(cx.column(syntax.backward_prefix_chars(point))));
        }
        let end = syntax.forward_sexp(head, 1).ok()?;
        let name = syntax.chars().string(head, end);
        let method = self.forms.get(name.as_str());
        let scheme_def = self.style == Style::Scheme
            && method.is_none()
            && name.chars().count() > 3
            && name.starts_with("def");
        if matches!(method, Some(Method::Defun))
            || scheme_def
            || (self.style == Style::Elisp && cx.local_defform(call.state))
        {
            return self.defform(cx, call);
        }
        match method? {
            Method::Count(n) => Some(self.specform(cx, call, *n)),
            Method::SchemeLet => {
                let after = cx.skip_blanks(end);
                let named = syntax
                    .char_at(after)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || "-+*/?!@$%^&_:~".contains(c));
                Some(self.specform(cx, call, if named { 2 } else { 1 }))
            }
            _ => None,
        }
    }

    fn specform(&self, cx: &Cx<'_, '_>, call: &Call<'_>, count: u32) -> Indent {
        let syntax = cx.syntax;
        let containing_column = cx.column(call.containing);
        let body = self.body_indent + containing_column;
        let mut left = i64::from(count);
        let mut pos = syntax
            .forward_sexp(syntax.next(call.containing), 1)
            .map_or(call.indent_point, |after| {
                cx.skip_to_sexp(after, call.indent_point)
            });
        while pos < call.indent_point {
            left -= 1;
            if left < 0 {
                // Later arguments all indent alike.
                break;
            }
            match syntax.forward_sexp(pos, 1) {
                Ok(after) => pos = cx.skip_to_sexp(after, call.indent_point),
                Err(_) => break,
            }
        }
        if left > 0 {
            // A distinguished argument: twice the body's step when it is the first or second.
            let column = if i64::from(count) - left <= 1 {
                containing_column + 2 * self.body_indent
            } else {
                call.normal
            };
            Indent::Rest(column, call.containing)
        } else if (count == 0 && left == 0) || (left == 0 && body <= call.normal) {
            Indent::Column(body)
        } else {
            Indent::Column(call.normal)
        }
    }

    fn defform(&self, cx: &Cx<'_, '_>, call: &Call<'_>) -> Option<Indent> {
        (cx.next_line_start(call.containing) > call.last_sexp)
            .then(|| Indent::Column(self.body_indent + cx.column(call.containing)))
    }
}

struct Call<'s> {
    indent_point: Pos,
    state: &'s Ppss,
    /// The innermost list's open paren.
    containing: Pos,
    last_sexp: Pos,
    normal: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Indent {
    /// Reusable for later lines of this list.
    Column(u32),
    /// A column for this line only.
    Rest(u32, Pos),
}

impl Indent {
    fn column(self) -> u32 {
        match self {
            Self::Column(c) | Self::Rest(c, _) => c,
        }
    }
}

struct Cx<'s, 'a> {
    syntax: &'s Syntax<'a>,
    tab_width: u32,
    /// Lines reindented earlier in a region: the length of their old indentation and the new one.
    moved: HashMap<u32, (usize, String)>,
}

impl<'s, 'a> Cx<'s, 'a> {
    fn new(syntax: &'s Syntax<'a>, tab_width: u32) -> Self {
        Self {
            syntax,
            tab_width: tab_width.max(1),
            moved: HashMap::new(),
        }
    }

    fn column(&self, pos: Pos) -> u32 {
        let text = self.syntax.text();
        let unit = ColumnUnit::Display { tab: self.tab_width };
        let (line, column) = text.to_line_col(pos, unit);
        let Some((old, new)) = self.moved.get(&line) else {
            return column;
        };
        let start = text.line_range(line).start;
        if pos < start + old {
            return column;
        }
        let rest = text.slice(start + old..pos).to_cow();
        let moved = format!("{new}{rest}");
        super::display_width(&moved, self.tab_width)
    }

    fn indentation(&self, line: u32) -> String {
        if let Some((_, new)) = self.moved.get(&line) {
            return new.clone();
        }
        let range = self.syntax.text().line_range(line);
        let content = self.syntax.chars().skip_blanks(range.start);
        self.syntax.text().slice(range.start..content).to_string()
    }

    fn lisp_ppss(&self, pos: Pos) -> Ppss {
        let mut state = self.syntax.ppss(pos);
        if state.last_sexp_start.is_none()
            && state.string.is_none()
            && let Some(open) = state.innermost_start
        {
            state.last_sexp_start = self.syntax.parse_partial_sexp(open, pos).last_sexp_start;
        }
        state
    }

    fn skip_blanks(&self, pos: Pos) -> Pos {
        self.syntax.chars().skip_blanks(pos)
    }

    fn next_line_start(&self, pos: Pos) -> Pos {
        self.syntax.chars().next_line_start(pos)
    }

    /// Skip blanks, comments and prefixes. Stop at `limit` or the list's closer.
    fn skip_to_sexp(&self, from: Pos, limit: Pos) -> Pos {
        let syntax = self.syntax;
        let mut pos = from;
        while pos < limit {
            let entry = syntax.entry(pos);
            match entry.class() {
                Class::Whitespace | Class::Punct | Class::CommentEnd => pos = syntax.next(pos),
                Class::Prefix if !self.comment_starts(pos) => pos = syntax.next(pos),
                Class::CommentStart | Class::CommentFence | Class::Prefix => {
                    let (after, moved) = syntax.forward_comment(pos, 1);
                    if !moved || after <= pos {
                        pos = syntax.next(pos);
                    } else {
                        pos = after;
                    }
                }
                _ if entry.has(Flags::COMMENT_START_FIRST) && self.comment_starts(pos) => {
                    let (after, _) = syntax.forward_comment(pos, 1);
                    pos = after.max(syntax.next(pos));
                }
                Class::Close => return pos,
                _ if entry.has(Flags::PREFIX) => pos = syntax.next(pos),
                _ => return pos,
            }
        }
        limit
    }

    fn comment_starts(&self, pos: Pos) -> bool {
        let syntax = self.syntax;
        syntax.entry(pos).has(Flags::COMMENT_START_FIRST)
            && syntax.next(pos) < syntax.end()
            && syntax.entry(syntax.next(pos)).has(Flags::COMMENT_START_SECOND)
    }

    fn symbol_at(&self, pos: Pos) -> bool {
        pos < self.syntax.end() && matches!(self.syntax.class(pos), Class::Word | Class::Symbol)
    }

    fn head(&self, open: Pos, limit: Pos) -> Option<(Pos, String)> {
        let start = self.skip_to_sexp(self.syntax.next(open), limit);
        if !self.symbol_at(start) {
            return None;
        }
        let end = self.syntax.forward_sexp(start, 1).ok()?;
        Some((end, self.syntax.chars().string(start, end)))
    }

    fn local_defform(&self, state: &Ppss) -> bool {
        let parents = &state.open_parens;
        let n = parents.len();
        if n < 3 {
            return false;
        }
        let (grandparent, parent) = (parents[n - 3], parents[n - 2]);
        let Some((after_head, head)) = self.head(grandparent, parent) else {
            return false;
        };
        ELISP_LOCAL_DEFFORMS.contains(&head.as_str()) && self.skip_to_sexp(after_head, parent) == parent
    }

    /// Align a leading `:` with a keyword on the last sexp's line.
    fn keyword_alignment(&self, call: &Call<'_>) -> Option<u32> {
        let syntax = self.syntax;
        if syntax.char_at(self.skip_blanks(call.indent_point)) != Some(':') {
            return None;
        }
        let mut last = syntax.backward_prefix_chars(call.last_sexp);
        loop {
            let before = syntax.chars().skip_blanks_back(last, syntax.line_start(last));
            if before == syntax.line_start(last) || before == syntax.next(call.containing) {
                break;
            }
            match syntax.forward_sexp(last, -1) {
                Ok(previous) if previous < last => last = syntax.backward_prefix_chars(previous),
                _ => break,
            }
        }
        let first = self.skip_to_sexp(syntax.next(call.containing), last);
        if last <= first {
            return None;
        }
        if syntax.char_at(last) == Some(':') {
            return Some(self.column(last));
        }
        let line_start = syntax.line_start(last);
        let previous = syntax.forward_sexp(last, -1).ok()?;
        (line_start < previous && syntax.char_at(previous) == Some(':')).then(|| self.column(previous))
    }

    fn comment_line(&self, bol: Pos, column: u32, lone_column: bool) -> Option<u32> {
        let syntax = self.syntax;
        let start = self.skip_blanks(bol);
        let starter = |pos: Pos| pos < syntax.end() && syntax.class(pos) == Class::CommentStart;
        if !starter(start) {
            return Some(column);
        }
        let second = syntax.next(start);
        if !starter(second) {
            return lone_column.then_some(COMMENT_COLUMN);
        }
        (!starter(syntax.next(second))).then_some(column)
    }
}

impl LispIndent {
    fn cl_indent(&self, cx: &Cx<'_, '_>, call: &Call<'_>) -> Option<Indent> {
        let syntax = cx.syntax;
        // Check the prefix right after the paren so `(loop`, `(LOOP` and `(loop-finish` all match.
        if cx.looking_at_ignoring_case(syntax.next(call.containing), "loop") {
            return Some(self.cl_loop(cx, call));
        }
        self.cl_indent_1(cx, call)
    }

    fn cl_loop(&self, cx: &Cx<'_, '_>, call: &Call<'_>) -> Indent {
        let syntax = cx.syntax;
        let loop_column = cx.column(call.containing);
        let extended = (|| {
            let after_loop = syntax.forward_sexp(syntax.next(call.containing), 1).ok()?;
            let after_first = syntax.forward_sexp(after_loop, 1).ok()?;
            let first = syntax.forward_sexp(after_first, -1).ok()?;
            Some(syntax.char_at(first) == Some(':') || syntax.class(first) == Class::Word)
        })()
        .unwrap_or(true);
        let start = cx.skip_blanks(call.indent_point);
        let keyword_line = {
            let at = |p: Pos| syntax.char_at(p);
            let word = |p: Pos| p < syntax.end() && syntax.class(p) == Class::Word;
            at(start) == Some(';') || word(start) || (at(start) == Some(':') && word(syntax.next(start)))
        };
        let column = if !extended {
            loop_column + SIMPLE_LOOP_INDENTATION
        } else if keyword_line {
            loop_column + LOOP_KEYWORD_INDENTATION
        } else {
            loop_column + LOOP_FORMS_INDENTATION
        };
        // The next line may switch between a loop keyword and a form. Recompute its indent.
        Indent::Rest(column, call.containing)
    }

    fn cl_indent_1(&self, cx: &Cx<'_, '_>, call: &Call<'_>) -> Option<Indent> {
        let syntax = cx.syntax;
        let mut normal = Indent::Column(call.normal);
        let sexp_column = cx.column(call.containing);
        // Each pair holds the first sexp and the line or nested form being indented.
        let mut levels: Vec<(Pos, Pos)> = Vec::with_capacity(MAX_BACKTRACKING);
        let mut tentative: Option<Indent> = None;
        let mut depth = 0;
        let mut containing_sexp = call.containing;
        let mut limit = call.indent_point;
        while depth < MAX_BACKTRACKING {
            let mut tentative_defun = false;
            let start = cx.skip_to_sexp(syntax.next(containing_sexp), call.indent_point);
            let mut function = None;
            let mut method = None;
            if cx.symbol_at(start)
                && let Ok(end) = syntax.forward_sexp(start, 1)
            {
                let name = syntax.chars().string(start, end).to_lowercase();
                method = self.forms.get(name.as_str()).cloned();
                if method.is_none()
                    && let Some(i) = package_qualifier(&name)
                {
                    let bare = name[i..].to_owned();
                    method = self.forms.get(bare.as_str()).cloned();
                    function = Some(bare);
                } else {
                    function = Some(name);
                }
            }
            levels.push((start, limit));
            match (&function, &method) {
                (Some(name), None) if levels.len() == 1 => {
                    if name.starts_with("def") {
                        tentative_defun = true;
                    } else if ["with-", "without-", "do-"].iter().any(|p| name.starts_with(p)) {
                        method = Some(Method::List(vec![Elem::Lambda, Elem::Body]));
                    }
                }
                (_, Some(Method::Defun)) => method = Some(defun_method()),
                _ => {}
            }
            let before = |n: usize| -> Option<char> {
                let mut pos = containing_sexp;
                for _ in 0..n {
                    if pos == syntax.begin() {
                        return None;
                    }
                    pos = syntax.prev(pos);
                }
                syntax.char_at(pos)
            };
            let (prev, prev2) = (before(1), before(2));
            let mut calculated = None;
            if prev == Some('\'') && prev2 != Some('#') {
                // A quoted list: no special indentation.
                calculated = Some(Indent::Column(sexp_column + 1));
            } else {
                let substitution = prev == Some(',') || (prev == Some('@') && prev2 == Some(','));
                if substitution {
                    // A backquote substitution stops the search for an enclosing method.
                    tentative = Some(normal);
                    depth = MAX_BACKTRACKING;
                }
                if prev == Some('#') && !substitution {
                    // A vector.
                    calculated = Some(Indent::Column(sexp_column + 1));
                } else if method.is_some() || tentative_defun {
                    // Only a method needs the argument positions, from the outer form inwards.
                    let max_position = match &method {
                        Some(Method::Count(n)) => (*n as usize).saturating_add(2),
                        Some(Method::List(elems)) => method_positions(elems),
                        _ => POSITION_LIMIT,
                    };
                    let path: Vec<usize> = levels
                        .iter()
                        .rev()
                        .map(|&(start, limit)| cx.position_in_form(start, limit, max_position))
                        .collect();
                    match &method {
                        None => {
                            if tentative_defun {
                                let defun = self.cl_call_method(
                                    cx,
                                    call,
                                    &defun_method(),
                                    &path,
                                    sexp_column,
                                    normal,
                                );
                                tentative = defun;
                                if let Some(defun) = defun {
                                    normal = defun;
                                }
                            }
                        }
                        Some(Method::Count(m)) => {
                            let m = *m as usize;
                            calculated = Some(if path.len() > 1 {
                                normal
                            } else if path[0] <= m {
                                Indent::Rest(sexp_column + 4, call.containing)
                            } else if path[0] == m + 1 {
                                Indent::Column(sexp_column + self.body_indent)
                            } else {
                                normal
                            });
                        }
                        Some(method) => {
                            calculated = self.cl_call_method(cx, call, method, &path, sexp_column, normal);
                        }
                    }
                }
            }
            if calculated.is_some() {
                return calculated;
            }
            if depth >= MAX_BACKTRACKING {
                break;
            }
            match cx.enclosing(call.state, containing_sexp) {
                Some(up) => {
                    limit = containing_sexp;
                    containing_sexp = up;
                    depth += 1;
                }
                None => break,
            }
        }
        tentative
    }

    fn cl_call_method(
        &self,
        cx: &Cx<'_, '_>,
        call: &Call<'_>,
        method: &Method,
        path: &[usize],
        sexp_column: u32,
        normal: Indent,
    ) -> Option<Indent> {
        match method {
            Method::Function(f) => self.cl_function(cx, call, *f, path, sexp_column, normal),
            Method::List(elems) => self.cl_method_list(cx, call, elems, path, sexp_column, normal),
            Method::Defun => self.cl_method_list(cx, call, &defun_elems(), path, sexp_column, normal),
            Method::Count(_) | Method::SchemeLet => Some(normal),
        }
    }

    fn cl_method_list(
        &self,
        cx: &Cx<'_, '_>,
        call: &Call<'_>,
        mut method: &[Elem],
        path: &[usize],
        sexp_column: u32,
        normal: Indent,
    ) -> Option<Indent> {
        let containing = call.containing;
        let normal_rest = match normal {
            Indent::Column(c) => Indent::Rest(c, containing),
            rest @ Indent::Rest(..) => rest,
        };
        let mut p = path;
        while let Some((&head, rest)) = p.split_first() {
            p = rest;
            let mut left = head as i64 - 1;
            let mut tail = false;
            loop {
                let Some(element) = method.first() else {
                    return Some(normal);
                };
                if tail && !matches!(element, Elem::Whole(..) | Elem::Function(_)) {
                    // The tail of a `&rest` indents as its first element did.
                    return Some(normal);
                }
                match element {
                    Elem::Body => {
                        return Some(if left == 0 && p.is_empty() {
                            Indent::Column(sexp_column + self.body_indent)
                        } else {
                            normal
                        });
                    }
                    Elem::Rest => {
                        tail = left > 0;
                        left = 0;
                        method = &method[1..];
                    }
                    _ if left > 0 => {
                        left -= 1;
                        method = &method[1..];
                    }
                    Elem::Nil | Elem::Defn | Elem::List(_) => return Some(normal_rest),
                    Elem::Lambda => {
                        return Some(if p.is_empty() {
                            Indent::Rest(sexp_column + 4, containing)
                        } else if p.len() == 1 {
                            Indent::Rest(cx.lambda_list(call, sexp_column), containing)
                        } else {
                            normal
                        });
                    }
                    Elem::Int(i) => {
                        return Some(if p.is_empty() {
                            Indent::Rest(super::offset_column(sexp_column, *i), containing)
                        } else {
                            normal
                        });
                    }
                    Elem::Function(f) => return self.cl_function(cx, call, *f, path, sexp_column, normal),
                    Elem::Whole(own, sub) => {
                        if !p.is_empty() {
                            method = sub;
                            break;
                        }
                        return Some(if tail {
                            normal
                        } else {
                            match own.as_ref() {
                                Elem::Int(i) => {
                                    Indent::Rest(super::offset_column(sexp_column, *i), containing)
                                }
                                Elem::Function(f) => {
                                    return self.cl_function(cx, call, *f, path, sexp_column, normal);
                                }
                                _ => normal_rest,
                            }
                        });
                    }
                }
            }
        }
        Some(normal)
    }

    fn cl_function(
        &self,
        cx: &Cx<'_, '_>,
        call: &Call<'_>,
        function: ClFunction,
        path: &[usize],
        sexp_column: u32,
        normal: Indent,
    ) -> Option<Indent> {
        match function {
            ClFunction::Tagbody => {
                Some(self.tagbody(cx, call, path, sexp_column, normal, TAG_BODY_INDENTATION))
            }
            ClFunction::Do => {
                if path.first().is_some_and(|&p| p >= 3) {
                    Some(self.tagbody(cx, call, path, sexp_column, normal, self.body_indent))
                } else {
                    let method = [
                        Elem::Whole(Box::new(Elem::Nil), vec![Elem::Rest]),
                        Elem::Whole(Box::new(Elem::Nil), vec![Elem::Rest, Elem::Int(1)]),
                    ];
                    self.cl_method_list(cx, call, &method, path, sexp_column, normal)
                }
            }
            ClFunction::Defmethod => {
                let qualifiers = if path.first().is_some_and(|&p| p >= 3) {
                    cx.defmethod_qualifiers(call.state)
                } else {
                    0
                };
                let method = if qualifiers > 0 {
                    let mut m = vec![Elem::Int(4); 1 + qualifiers];
                    m.extend([Elem::Lambda, Elem::Body]);
                    m
                } else {
                    defun_elems()
                };
                self.cl_method_list(cx, call, &method, path, sexp_column, normal)
            }
            ClFunction::LambdaHack => {
                if path.len() > 1 || path.first().is_some_and(|&p| p > 3) {
                    return Some(normal);
                }
                let parents = &call.state.open_parens;
                let column = match parents.len().checked_sub(2).map(|i| parents[i]) {
                    Some(parent) => {
                        let head = cx.head(parent, call.indent_point).map(|(_, h)| h);
                        if head
                            .is_some_and(|h| h == "function" || h.trim_start_matches("lisp:") == "function")
                        {
                            (cx.column(cx.syntax.next(parent)) + self.body_indent).saturating_sub(1)
                        } else {
                            sexp_column + self.body_indent
                        }
                    }
                    None => sexp_column + self.body_indent,
                };
                Some(Indent::Column(column))
            }
        }
    }

    fn tagbody(
        &self,
        cx: &Cx<'_, '_>,
        call: &Call<'_>,
        path: &[usize],
        sexp_column: u32,
        normal: Indent,
        body: u32,
    ) -> Indent {
        if path.len() > 1 {
            return normal;
        }
        let start = cx.skip_blanks(call.indent_point);
        let column = if cx.symbol_at(start) {
            sexp_column + TAG_INDENTATION
        } else {
            sexp_column + body
        };
        Indent::Rest(column, call.containing)
    }
}

impl LispIndent {
    fn clojure_indent(&self, cx: &Cx<'_, '_>, call: &Call<'_>) -> Option<Indent> {
        let syntax = cx.syntax;
        let open = call.containing;
        let containing_column = cx.column(open);
        let after = syntax.next(open);
        let not_call = !matches!(syntax.char_at(open), Some('(')) || !cx.symbol_at(after);
        if not_call {
            // Vectors, maps, sets and lists without a symbol head.
            return Some(Indent::Column(containing_column + 1));
        }
        let end = syntax.forward_sexp(after, 1).ok()?;
        let name = syntax.chars().string(after, end);
        let method = self.clojure_spec(cx, call, &name);
        match method {
            Some(Method::Count(n)) => {
                let n = n as usize;
                let position = cx.position_in_form(after, call.indent_point, n.saturating_add(2));
                Some(Indent::Column(if position == n + 1 {
                    containing_column + self.body_indent
                } else if position > n + 1 {
                    cx.clojure_normal(call)
                } else {
                    containing_column + CLOJURE_SPECIAL_ARG_FACTOR * self.body_indent
                }))
            }
            Some(Method::Defun) => Some(Indent::Column(containing_column + self.body_indent)),
            _ => {
                let bare = name.rsplit('/').next().unwrap_or(&name);
                if name.starts_with(':') {
                    Some(Indent::Column(cx.clojure_normal(call)))
                } else if (bare.starts_with("def") && !bare.starts_with("default"))
                    || bare.starts_with("with-")
                {
                    Some(Indent::Column(containing_column + self.body_indent))
                } else {
                    Some(Indent::Column(cx.clojure_normal(call)))
                }
            }
        }
    }

    fn clojure_spec(&self, cx: &Cx<'_, '_>, call: &Call<'_>, name: &str) -> Option<Method> {
        let own = self
            .forms
            .get(name)
            .or_else(|| self.forms.get(name.rsplit('/').next().unwrap_or(name)));
        match own {
            Some(Method::List(elems)) => return elems.first().and_then(spec_of),
            Some(method) => return Some(method.clone()),
            None => {}
        }
        let parents = &call.state.open_parens;
        let innermost = parents.len().checked_sub(1)?;
        spec_of(&self.clojure_outer_spec(cx, parents, innermost, 2)?)
    }

    /// Spec 0 belongs to the form, then one per argument, repeating the last.
    /// Lists without a symbol head (like the `letfn` binding vector) inherit a spec
    /// from their parent. Depth counts outwards from 1 at the innermost list.
    fn clojure_outer_spec(&self, cx: &Cx<'_, '_>, parents: &[Pos], k: usize, depth: usize) -> Option<Elem> {
        if depth > CLOJURE_MAX_BACKTRACKING + 1 {
            return None;
        }
        let (list, parent) = (parents[k], parents[k.checked_sub(1)?]);
        let first = cx.skip_to_sexp(cx.syntax.next(parent), list);
        if let Some((_, head)) = cx.head(parent, list) {
            let Some(Method::List(elems)) = self.forms.get(head.as_str()) else {
                return None;
            };
            let index = cx.position_in_form(first, list, elems.len());
            return elems.get(index).or_else(|| elems.last()).cloned();
        }
        // Limit sibling counts to keep each line of a long binding vector constant time.
        let first_sibling = || cx.position_in_form(first, list, 1) == 0;
        match self.clojure_outer_spec(cx, parents, k - 1, depth + 1)? {
            // A single nested spec applies to all siblings. A scalar applies only to the first.
            Elem::List(mut elems) if elems.len() == 1 => {
                let elem = elems.pop()?;
                (matches!(elem, Elem::List(_)) || first_sibling()).then_some(elem)
            }
            Elem::List(elems) => {
                let index = cx.position_in_form(first, list, elems.len());
                elems.get(index).or_else(|| elems.last()).cloned()
            }
            Elem::Nil => None,
            elem => first_sibling().then_some(elem),
        }
    }
}

impl Cx<'_, '_> {
    /// Count from the form's head (index 0) up to `limit` or the first position
    /// past which the method treats all arguments alike.
    fn position_in_form(&self, start: Pos, limit: Pos, max_position: usize) -> usize {
        let mut n = 0;
        let mut pos = start;
        while pos < limit && n < max_position {
            #[cfg(test)]
            tests::SEXPS_COUNTED.with(|count| count.set(count.get() + 1));
            match self.syntax.forward_sexp(pos, 1) {
                Ok(after) if pos < after && after < limit => {
                    pos = self.skip_to_sexp(after, limit);
                    n += 1;
                }
                _ => break,
            }
        }
        n
    }

    /// After an unmatched closer, the cached open parens can disagree with a backward scan.
    fn enclosing(&self, state: &Ppss, open: Pos) -> Option<Pos> {
        if !state.unmatched_close
            && let Some(i) = state.open_parens.iter().rposition(|&p| p == open)
        {
            return i.checked_sub(1).map(|i| state.open_parens[i]);
        }
        self.syntax.scan_lists(open, -1, 1, false).ok().flatten()
    }

    fn looking_at_ignoring_case(&self, pos: Pos, word: &str) -> bool {
        let syntax = self.syntax;
        let mut at = pos;
        word.chars().all(|expected| {
            let matched = syntax
                .char_at(at)
                .is_some_and(|c| c.eq_ignore_ascii_case(&expected));
            at = syntax.next(at);
            matched
        })
    }

    fn clojure_normal(&self, call: &Call<'_>) -> u32 {
        let syntax = self.syntax;
        let mut pos = call.last_sexp;
        let mut previous: Option<Pos> = None;
        loop {
            let line_start = syntax.line_start(pos);
            let before = syntax.chars().skip_blanks_back(pos, line_start);
            if before == line_start {
                return self.column(pos);
            }
            match syntax.forward_sexp(pos, -1) {
                Ok(back) if back < pos && back > call.containing => {
                    previous = Some(pos);
                    pos = back;
                }
                _ => break,
            }
        }
        let line_end = syntax.line_end(pos);
        match previous {
            Some(arg) if arg < line_end => self.column(arg),
            _ => self.column(pos),
        }
    }

    /// Align keywords at the lambda list's start and parameters after their keyword.
    fn lambda_list(&self, call: &Call<'_>, sexp_column: u32) -> u32 {
        let syntax = self.syntax;
        let text = syntax.text();
        let start = self.skip_blanks(call.indent_point);
        if is_lambda_keyword(&syntax.chars().string(start, syntax.line_end(start))) {
            return sexp_column + 1;
        }
        let line = text.line_of(call.indent_point);
        let Some(above) = line.checked_sub(1) else {
            return sexp_column + 1;
        };
        let from = call.containing;
        let to = text.line_range(above).end;
        let chunk = syntax.chars().string(from, to);
        let Some(at) = last_lambda_keyword(&chunk) else {
            return sexp_column + 1;
        };
        self.column(from + at) + LAMBDA_LIST_KEYWORD_PARAMETER_INDENTATION
    }

    fn defmethod_qualifiers(&self, state: &Ppss) -> usize {
        let syntax = self.syntax;
        let Some(&top) = state.open_parens.first() else {
            return 0;
        };
        let Ok(after_head) = syntax.forward_sexp(syntax.next(top), 1) else {
            return 0;
        };
        let Ok(mut pos) = syntax.forward_sexp(after_head, 1) else {
            return 0;
        };
        let mut n = 0;
        loop {
            pos = self.skip_blanks_and_newlines(pos);
            if !self.symbol_at(pos) {
                return n;
            }
            n += 1;
            match syntax.forward_sexp(pos, 1) {
                Ok(after) if after > pos => pos = after,
                _ => return n,
            }
        }
    }

    fn skip_blanks_and_newlines(&self, mut pos: Pos) -> Pos {
        let syntax = self.syntax;
        while let Some(c) = syntax.char_at(pos) {
            if !matches!(c, ' ' | '\t' | '\n') {
                break;
            }
            pos = syntax.next(pos);
        }
        pos
    }
}

fn defun_elems() -> Vec<Elem> {
    vec![Elem::Int(4), Elem::Lambda, Elem::Body]
}

fn defun_method() -> Method {
    Method::List(defun_elems())
}

/// The byte index after the package qualifier of a Common Lisp symbol (`cl:defun`, `foo::bar`).
fn package_qualifier(name: &str) -> Option<usize> {
    let bytes = name.as_bytes();
    (0..bytes.len())
        .find(|&i| bytes[i] == b':' && bytes.get(i + 1).is_some_and(|&b| b != b':'))
        .map(|i| i + 1)
}

fn is_lambda_keyword(rest: &str) -> bool {
    LAMBDA_KEYWORDS.iter().any(|k| {
        rest.strip_prefix(k)
            .is_some_and(|after| after.is_empty() || after.starts_with([' ', '\t', '\n']))
    })
}

const LAMBDA_KEYWORDS: [&str; 8] = [
    "&optional",
    "&rest",
    "&key",
    "&allow-other-keys",
    "&aux",
    "&whole",
    "&body",
    "&environment",
];

fn last_lambda_keyword(chunk: &str) -> Option<usize> {
    chunk
        .char_indices()
        .rev()
        .filter(|&(_, c)| c == '&')
        .map(|(i, _)| i)
        .find(|&i| is_lambda_keyword(&chunk[i..]))
}

fn spec_of(elem: &Elem) -> Option<Method> {
    match elem {
        Elem::Int(n) => u32::try_from(*n).ok().map(Method::Count),
        Elem::Defn => Some(Method::Defun),
        Elem::List(inner) => inner.first().and_then(spec_of),
        _ => None,
    }
}

fn method(value: &Data) -> Option<Method> {
    match value {
        Data::Number(_) => value
            .as_int()
            .and_then(|n| u32::try_from(n).ok())
            .map(Method::Count),
        Data::Str(s) => Some(match s.as_str() {
            "defun" | "defn" => Method::Defun,
            "scheme-let-indent" => Method::SchemeLet,
            other => Method::Function(cl_function(other)?),
        }),
        Data::Table(t) => Some(Method::List(elems(t)?)),
        _ => None,
    }
}

fn cl_function(name: &str) -> Option<ClFunction> {
    Some(match name {
        "lisp-indent-tagbody" => ClFunction::Tagbody,
        "lisp-indent-do" => ClFunction::Do,
        "lisp-indent-defmethod" => ClFunction::Defmethod,
        "lisp-indent-function-lambda-hack" => ClFunction::LambdaHack,
        _ => return None,
    })
}

/// A destructuring method can inspect a separate list at each step of the path.
fn method_positions(elems: &[Elem]) -> usize {
    let mut limit = POSITION_LIMIT.max(elems.len() + 1);
    for elem in elems {
        if let Elem::Whole(_, nested) = elem {
            limit = limit.max(method_positions(nested));
        }
    }
    limit
}

fn elems(table: &Table) -> Option<Vec<Elem>> {
    let list = &table.list;
    if list.first().and_then(Data::as_str) == Some("&whole") {
        // A destructuring list on its own: `(&whole X . REST)`.
        return Some(vec![whole(list)?]);
    }
    list.iter().map(elem).collect()
}

fn whole(list: &[Data]) -> Option<Elem> {
    let own = elem(list.get(1)?)?;
    let rest = list[2..].iter().map(elem).collect::<Option<Vec<_>>>()?;
    Some(Elem::Whole(Box::new(own), rest))
}

fn elem(value: &Data) -> Option<Elem> {
    match value {
        Data::Number(_) => value.as_int().map(Elem::Int),
        Data::Str(s) => Some(match s.as_str() {
            "nil" => Elem::Nil,
            "&lambda" => Elem::Lambda,
            "&body" => Elem::Body,
            "&rest" => Elem::Rest,
            "defn" | ":defn" => Elem::Defn,
            other => Elem::Function(cl_function(other)?),
        }),
        Data::Table(t) => {
            let list = &t.list;
            if list.first().and_then(Data::as_str) == Some("&whole") {
                whole(list)
            } else {
                Some(Elem::List(list.iter().map(elem).collect::<Option<Vec<_>>>()?))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use ned_text::Text;

    use super::*;
    use crate::syntax::lang::{FontifyTable, SyntaxDef};
    use crate::syntax::{Overrides, PpssCache, SyntaxTable};

    thread_local! {
        pub(super) static SEXPS_COUNTED: Cell<usize> = const { Cell::new(0) };
    }

    fn elisp_table() -> SyntaxDef {
        SyntaxDef {
            table: SyntaxTable::with_entries([
                ("\n", ">"),
                (";", "<"),
                ("'`,#", "'"),
                ("[", "(]"),
                ("]", ")["),
                ("!$%.:?^{}~*+-/<=>_|&", "_"),
                ("@", "_ p"),
            ])
            .expect("valid descriptors"),
            ignore_comments: true,
            overrides: None,
            fontify: FontifyTable::default(),
        }
    }

    fn indent_region(indent: &LispIndent, source: &str) -> String {
        let text = Text::from(source);
        let def = elisp_table();
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let syntax = Syntax::new(&text, &def, &overrides, &cache);
        let mut lines: Vec<String> = source.split('\n').map(str::to_owned).collect();
        let last = text.line_count() - 1;
        let changes = indent.region(&syntax, 4, 0, last, |_, column| " ".repeat(column as usize));
        for (line, whitespace) in changes {
            let line = &mut lines[line as usize];
            *line = format!("{whitespace}{}", line.trim_start_matches([' ', '\t']));
        }
        lines.join("\n")
    }

    fn elisp() -> LispIndent {
        LispIndent::from_lua(r#"return { style = "elisp", forms = { ["defun"] = "defun", ["progn"] = 0 } }"#)
            .expect("valid")
    }

    fn cl_column(source: &str, line: u32) -> Option<u32> {
        let cl = LispIndent::from_lua(
            r#"return { style = "common-lisp", forms = { ["defvar"] = 2, ["progn"] = 0 } }"#,
        )
        .expect("valid");
        let text = Text::from(source);
        let def = elisp_table();
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let syntax = Syntax::new(&text, &def, &overrides, &cache);
        cl.column(&syntax, 8, line)
    }

    #[test]
    fn heads_and_strings_with_characters_of_several_bytes_indent() {
        // Reading four bytes for `loop` can split a multibyte character.
        assert_eq!(cl_column("(list (\"äöü\"\n\"b\"))\n", 1), Some(7));
        assert_eq!(cl_column("(defvar *x* '(\"äöü\"\n\"b\"))\n", 1), Some(14));
        assert_eq!(cl_column("(lööp\nx)\n", 1), Some(1));
    }

    #[test]
    fn long_forms_are_counted_only_as_far_as_methods_look() {
        let custom = LispIndent::new(Style::CommonLisp, [("many".into(), Method::Count(64))]);
        let input = format!("(many {}\nbody)\n", "x ".repeat(64));
        assert!(indent_region(&custom, &input).ends_with("\n  body)\n"));
        let mut source = String::from("(progn\n");
        for i in 0..200 {
            source.push_str(&format!("(f {i})\n"));
        }
        source.push_str("(g))\n");
        let el = indent_region(&elisp(), &source);
        assert!(el.lines().skip(1).all(|l| l.starts_with("  (")), "{el}");
        assert_eq!(cl_column(&source, 201), Some(0));
    }

    #[test]
    fn a_long_letfn_counts_each_line_in_constant_work() {
        let clojure = LispIndent::from_lua(
            r#"return { style = "clojure", forms = { ["letfn"] = { 1, { { "defn" } }, "nil" } } }"#,
        )
        .expect("valid");
        let counted = |functions: usize| {
            let mut source = String::from("(letfn [");
            for i in 0..functions {
                source.push_str(&format!("(f{i} [x]\n(* x {i}))\n"));
            }
            source.push_str("]\n(f0 1))\n");
            SEXPS_COUNTED.with(|count| count.set(0));
            let indented = indent_region(&clojure, &source);
            assert!(indented.contains("\n          (* x 1))"), "{indented}");
            SEXPS_COUNTED.with(Cell::get)
        };
        let (small, large) = (counted(50), counted(200));
        // Scanning all preceding siblings would cost 16× for 4× the functions.
        assert!(large <= small * 5, "50 functions: {small} sexps, 200: {large}");
    }
}
