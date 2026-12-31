// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only the rule engine needs a parse tree. Other indenters use the syntax table.

pub mod brace;
pub mod lang;
pub mod lisp;
pub mod luadata;
pub mod preproc;
pub mod presets;
pub mod python;
pub mod relative;
pub mod rules;

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use ned_base::Pos;
use tree_sitter::Node;

use crate::electric::Electric;
use crate::syntax::columns::{display_column, indentation_width};
use crate::syntax::{CharCursor, IndentWidths, Syntax};
pub use rules::{CompiledRules, Indentation, RuleError, RuleSet};

#[derive(Clone, Debug)]
pub struct IndentSpec {
    pub engine: Engine,
    /// The indentation step, in columns.
    pub offset: u32,
    pub tab_width: u32,
    pub use_tabs: bool,
    pub electric: Electric,
}

impl IndentSpec {
    pub fn plain() -> Self {
        Self {
            engine: Engine::Relative { after_colon: None },
            offset: 4,
            tab_width: 4,
            use_tabs: false,
            electric: Electric {
                chars: "\n".to_owned(),
                inhibit: false,
                can_reindent: false,
                c_labels: false,
            },
        }
    }

    pub fn widths(&self) -> IndentWidths {
        IndentWidths {
            offset: self.offset,
            tab_width: self.tab_width,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Engine {
    Rules(&'static LazyLock<Arc<RuleSet>>),
    Python,
    Relative {
        /// Extra columns after a line ending in `:`.
        after_colon: Option<u32>,
    },
    Brace,
    Lisp(Arc<lisp::LispIndent>),
    /// Only new blank lines copy the previous indentation.
    None,
    /// Without a region, `\[edit.indent_for_tab]` inserts a tab or spaces to the next
    /// stop. Preserve recipe tabs in regions and copy them onto new blank lines.
    InsertTab,
}

impl Engine {
    pub fn tab_inserts(&self) -> bool {
        matches!(self, Engine::InsertTab)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Line,
    /// Repeating `\[edit.indent_for_tab]` cycles Python's levels.
    Tab {
        repeated: bool,
    },
}

#[derive(Clone, Copy)]
pub struct TreeRules<'r> {
    /// The root node of a parse of exactly this text.
    pub root: Node<'r>,
    /// The language's rules compiled for the tree's grammar.
    pub rules: &'r CompiledRules,
}

/// Whether the line starts inside a literal. Expressions inside interpolations are code.
pub fn in_literal(syntax: &Syntax<'_>, root: Option<Node<'_>>, at: Pos) -> bool {
    if let Some(root) = root {
        let mut cursor = crate::syntax::node::cursor_at(root, at, false);
        loop {
            let node = cursor.node();
            let kind = node.kind();
            if node.start_byte() <= at && at < node.end_byte() {
                if kind.contains("interpolation") || kind.contains("substitution") {
                    return false;
                }
                // C's adjacent strings and Zig's backslash-prefixed lines indent as code.
                if node.start_byte() < at
                    && !matches!(kind, "concatenated_string" | "multiline_string")
                    && (kind.contains("string")
                        || kind.contains("heredoc")
                        || kind.contains("nowdoc")
                        || kind == "template_literal")
                {
                    return true;
                }
            }
            if !cursor.goto_parent() {
                return false;
            }
        }
    }
    // A lone quote (for example in a JS regexp) can fool the syntax table across many lines.
    let state = syntax.ppss(at);
    let Some(start) = state
        .string
        .and(state.comment_or_string_start)
        .filter(|&p| p < at)
    else {
        return false;
    };
    let chars = syntax.chars();
    let quote = chars.at(start);
    let triple = matches!(quote, Some('"' | '\''))
        && ((chars.before(start) == quote && chars.before(chars.prev(start)) == quote)
            || (chars.at(start + 1) == quote && chars.at(start + 2) == quote));
    let text = syntax.text();
    quote == Some('`')
        || triple
        || chars.before(start) == Some('@')
        || text
            .line_of(at)
            .checked_sub(1)
            .is_some_and(|l| chars.before(text.line_range(l).end) == Some('\\'))
}

pub struct Indenter<'s, 'a> {
    spec: &'s IndentSpec,
    syntax: &'s Syntax<'a>,
    tree: Option<TreeRules<'s>>,
    root: Option<Node<'s>>,
    prepared: Option<&'s preproc::CodeView>,
}

impl<'s, 'a> Indenter<'s, 'a> {
    pub fn new(spec: &'s IndentSpec, syntax: &'s Syntax<'a>, tree: Option<TreeRules<'s>>) -> Self {
        Self {
            spec,
            syntax,
            tree,
            root: tree.map(|t| t.root),
            prepared: None,
        }
    }

    /// Brace languages can have a syntax tree even without compiled indentation rules.
    #[must_use]
    pub fn with_root(mut self, root: Option<Node<'s>>) -> Self {
        self.root = root;
        self
    }

    #[must_use]
    pub fn with_code_view(mut self, view: Option<&'s preproc::CodeView>) -> Self {
        self.prepared = view;
        self
    }

    /// `None` leaves the line unchanged.
    pub fn column(&self, line: u32, request: Request) -> Option<u32> {
        let tab_width = self.spec.tab_width;
        match (&self.spec.engine, request) {
            (Engine::Rules(_), _) => {
                let found = self.rule_indentation(line)?;
                Some(self.resolve(found))
            }
            (Engine::Python, _) => {
                let previous = matches!(request, Request::Tab { repeated: true });
                Some(python::PythonIndent::new(self.syntax, self.spec).indent_column(line, previous))
            }
            (Engine::Relative { after_colon }, Request::Line) => Some(relative::copy_previous(
                self.syntax.chars(),
                line,
                *after_colon,
                tab_width,
            )),
            (Engine::Relative { .. }, Request::Tab { .. }) => {
                Some(relative::next_indent_point(self.syntax.chars(), line, tab_width))
            }
            (Engine::Brace, _) => Some(brace::column(self.syntax, line, self.spec.offset)),
            (Engine::Lisp(lisp), _) => lisp.column(self.syntax, tab_width, line),
            (Engine::None | Engine::InsertTab, Request::Line) => self
                .blank(line)
                .then(|| relative::copy_previous(self.syntax.chars(), line, None, tab_width)),
            (Engine::None | Engine::InsertTab, Request::Tab { .. }) => None,
        }
    }

    /// Only estimate when error recovery lost the block. A recovered parent still has useful rules.
    pub fn unfinished(&self, line: u32) -> bool {
        let Some(tree) = self.tree else { return false };
        let rules = &tree.rules.rules;
        if rules.virtual_brace || !tree.root.has_error() {
            return false;
        }
        let bol = self.bol(line);
        let parent = self.rule_context(tree, None, bol).line_at(bol, false).parent;
        if parent != tree.root && !parent.is_error() {
            return false;
        }
        // Return reindents the line being left before estimating the next one.
        // Keep its indentation when it opens the unfinished expression itself.
        let range = self.syntax.text().line_range(line);
        if self.syntax.ppss(range.start).innermost_start.is_some()
            || self.syntax.ppss(range.end).innermost_start.is_some()
        {
            return true;
        }
        if !self.blank(line) || rules.opener.is_none() {
            return false;
        }
        // A less indented header can enclose the previous statement. Stop at the margin.
        let mut limit = u32::MAX;
        for above in (0..line).rev() {
            if self.blank(above) {
                continue;
            }
            let width = self.column_of(self.bol(above));
            if width >= limit {
                continue;
            }
            let text = self.syntax.text();
            if rules.opens_block(&text.slice(text.line_range(above)).to_cow()) {
                return true;
            }
            if width == 0 {
                break;
            }
            limit = width;
        }
        false
    }

    fn rule_indentation(&self, line: u32) -> Option<Indentation> {
        let tree = self.tree?;
        let view = self.code_view(tree, line, line);
        let bol = self.bol(line);
        tree.rules
            .indent(&self.rule_context(tree, view.as_ref(), bol), bol)
    }

    fn code_view(&self, tree: TreeRules<'_>, first: u32, last: u32) -> Option<preproc::CodeView> {
        let rules = tree.rules;
        (self.prepared.is_none() && rules.transparent_preproc())
            .then(|| preproc::CodeView::new(self.syntax, rules.language(), first..=last))
    }

    /// Use the original tree for directives even when code uses a directive-free parse.
    fn rule_context<'t>(
        &'t self,
        tree: TreeRules<'t>,
        view: Option<&'t preproc::CodeView>,
        bol: Pos,
    ) -> rules::Context<'a, 't> {
        let view = self.prepared.or(view);
        let directives = view.map_or(&[][..], preproc::CodeView::directives);
        let code = view
            .and_then(preproc::CodeView::tree)
            .filter(|_| preproc::directive_at(directives, bol).is_none());
        rules::Context {
            chars: CharCursor::new(self.syntax.text()),
            root: code.map_or(tree.root, tree_sitter::Tree::root_node),
            tab_width: self.spec.tab_width,
            offset: i64::from(self.spec.offset),
            directives,
            without_directives: code.is_some(),
        }
    }

    fn resolve(&self, indentation: Indentation) -> u32 {
        offset_column(self.column_of(indentation.anchor), indentation.offset)
    }

    fn column_of(&self, pos: Pos) -> u32 {
        display_column(self.syntax.text(), pos, self.spec.tab_width)
    }

    fn line_start(&self, line: u32) -> Pos {
        self.syntax.text().line_range(line).start
    }

    /// The first non-blank position of line `line` (its end when blank).
    fn bol(&self, line: u32) -> Pos {
        self.syntax.chars().skip_blanks(self.line_start(line))
    }

    /// Return `(line, whitespace)` changes in line order for `first..=last`.
    /// Compute rule anchors on the unchanged text, then read their columns after
    /// earlier lines have moved.
    pub fn region(&self, first: u32, last: u32) -> Vec<(u32, String)> {
        match &self.spec.engine {
            Engine::Rules(_) => self.rule_region(first, last),
            Engine::Python => python::indent_region(self.syntax, self.spec, first, last),
            Engine::Lisp(lisp) => {
                let (tab_width, use_tabs) = (self.spec.tab_width, self.spec.use_tabs);
                lisp.region(self.syntax, tab_width, first, last, |current, column| {
                    indent_line_to(current, column, tab_width, use_tabs)
                })
            }
            Engine::Brace => (first..=last)
                .filter(|&line| !self.syntax.text().line_range(line).is_empty())
                .filter(|&line| !in_literal(self.syntax, self.root, self.line_start(line)))
                .filter_map(|line| self.reindent(line, brace::column(self.syntax, line, self.spec.offset)))
                .collect(),
            Engine::Relative { .. } | Engine::None | Engine::InsertTab => Vec::new(),
        }
    }

    fn rule_region(&self, first: u32, last: u32) -> Vec<(u32, String)> {
        let Some(tree) = self.tree else { return Vec::new() };
        let view = self.code_view(tree, first, last);
        let plan: Vec<(u32, Indentation)> = (first..=last)
            .filter(|&line| {
                !self.blank(line) && !in_literal(self.syntax, Some(tree.root), self.line_start(line))
            })
            .filter_map(|line| {
                let bol = self.bol(line);
                let cx = self.rule_context(tree, view.as_ref(), bol);
                Some((line, tree.rules.indent(&cx, bol)?))
            })
            .collect();
        let mut moved = Moves::default();
        for (line, indentation) in plan {
            let column = moved.column(self, indentation);
            if let Some(change) = self.reindent(line, column) {
                moved.record(self.bol(line) - self.line_start(line), change);
            }
        }
        moved.changed
    }

    fn reindent(&self, line: u32, column: u32) -> Option<(u32, String)> {
        let current = self.current_indentation(line);
        let new = indent_line_to(&current, column, self.spec.tab_width, self.spec.use_tabs);
        (new != current).then_some((line, new))
    }

    pub fn indentation(&self, line: u32) -> String {
        self.current_indentation(line).into_owned()
    }

    fn current_indentation(&self, line: u32) -> Cow<'a, str> {
        self.syntax
            .text()
            .slice(self.line_start(line)..self.bol(line))
            .to_cow()
    }

    fn blank(&self, line: u32) -> bool {
        self.bol(line) >= self.syntax.text().line_range(line).end
    }
}

fn offset_column(column: u32, offset: i64) -> u32 {
    u32::try_from((i64::from(column) + offset).max(0)).unwrap_or(u32::MAX)
}

#[derive(Default)]
struct Moves {
    changed: Vec<(u32, String)>,
    /// The length of each changed line's old indentation, by the index of its change.
    old_lengths: Vec<usize>,
}

impl Moves {
    fn record(&mut self, old_length: usize, change: (u32, String)) {
        self.changed.push(change);
        self.old_lengths.push(old_length);
    }

    fn column(&self, indenter: &Indenter<'_, '_>, indentation: Indentation) -> u32 {
        let text = indenter.syntax.text();
        let tab = indenter.spec.tab_width;
        let line = text.line_of(indentation.anchor);
        let Ok(i) = self.changed.binary_search_by_key(&line, |&(l, _)| l) else {
            return offset_column(indenter.column_of(indentation.anchor), indentation.offset);
        };
        let (new, old) = (&self.changed[i].1, self.old_lengths[i]);
        let start = text.line_range(line).start;
        let into_line = indentation.anchor - start;
        let base = if into_line >= old {
            let rest = text.slice(start + old..indentation.anchor).to_cow();
            if rest.contains('\t') {
                // A tab after the text's start: its width depends on the new start column.
                display_width(&format!("{new}{rest}"), tab)
            } else {
                let old_width = indentation_width(&text.slice(start..start + old).to_cow(), tab);
                indentation_width(new, tab) + indenter.column_of(indentation.anchor) - old_width
            }
        } else {
            // Keep the anchor's offset within the indentation, clamped to the new length.
            indentation_width(&new[..into_line.min(new.len())], tab)
        };
        offset_column(base, indentation.offset)
    }
}

fn display_width(s: &str, tab_width: u32) -> u32 {
    display_column(&ned_text::Text::from(s), s.len(), tab_width)
}

/// Preserve existing whitespace where possible, even spaces when `use_tabs` is set.
/// Split a tab that spans the target column into spaces.
pub fn indent_line_to(current: &str, column: u32, tab_width: u32, use_tabs: bool) -> String {
    let tab = tab_width.max(1);
    let width = indentation_width(current, tab);
    if width == column {
        return current.to_owned();
    }
    if width < column {
        let mut out = current.to_owned();
        if column - (width / tab) * tab >= tab {
            while out.ends_with(' ') {
                out.pop();
            }
        }
        let mut from = indentation_width(&out, tab);
        if use_tabs && column / tab > from / tab {
            for _ in 0..(column / tab - from / tab) {
                out.push('\t');
            }
            from = (column / tab) * tab;
        }
        out.extend(std::iter::repeat_n(' ', (column - from) as usize));
        return out;
    }
    let mut out = String::new();
    let mut at = 0;
    for c in current.chars() {
        if at >= column {
            break;
        }
        let next = if c == '\t' { (at / tab + 1) * tab } else { at + 1 };
        if next > column {
            out.extend(std::iter::repeat_n(' ', (column - at) as usize));
            break;
        }
        out.push(c);
        at = next;
    }
    out
}
