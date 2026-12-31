// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! C-family rules are derived from GNU Emacs's `c-ts-mode.el` and `c-ts-common.el` (GPL-3.0-or-later).

use std::sync::LazyLock;

use regex::Regex;
use tree_sitter::Node;

use super::rules::{Context, Indentation, Line, prev_sibling};
use crate::syntax::node::last_child;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinRule {
    CParenthesizedExpression,
    CForLoop,
    CLabels,
    /// Handle a compound statement after an expression statement, as in a macro call followed by a block.
    CMacroHeuristic,
    CBaseline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinMatcher {
    LookingAtStar,
    Comment2ndLine,
    /// NODE's previous sibling is absent or on PARENT's first line.
    ShaderFirstSibling,
    /// A blank line after a line holding only `else`.
    ShaderElseHeuristic,
    /// A `compound_statement` with children.
    SlangAccessorGroup,
    /// tree-sitter-glsl wraps `#undef` and `#pragma` with arguments in an `ERROR`.
    CErrorDirective,
    /// Match even when the grammar misses the directive.
    CAfterDirectiveLine,
    CDirective,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinAnchor {
    /// The nearest ancestor starting a line, skipping preprocessor nodes and labels.
    CStandaloneParent,
    /// A previous named sibling, looking inside labels and preprocessor branches.
    CPrevSibling,
    CommentStartAfterFirstStar,
    Comment2ndLine,
    ShaderStandaloneGrandparent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinOffset {
    /// Zero at top level, otherwise the language's offset.
    CPreprocOffset,
}

impl BuiltinRule {
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "c.parenthesized_expression" => Self::CParenthesizedExpression,
            "c.for_loop" => Self::CForLoop,
            "c.labels" => Self::CLabels,
            "c.macro_heuristic" => Self::CMacroHeuristic,
            "c_common.baseline" => Self::CBaseline,
            _ => return None,
        })
    }
}

impl BuiltinMatcher {
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "c_common.looking_at_star" => Self::LookingAtStar,
            "c_common.comment_2nd_line" => Self::Comment2ndLine,
            "shader.first_sibling" => Self::ShaderFirstSibling,
            "shader.else_heuristic" => Self::ShaderElseHeuristic,
            "slang.accessor_group" => Self::SlangAccessorGroup,
            "c.error_directive" => Self::CErrorDirective,
            "c.after_directive_line" => Self::CAfterDirectiveLine,
            "c.directive" => Self::CDirective,
            _ => return None,
        })
    }
}

impl BuiltinAnchor {
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "c.standalone_parent" => Self::CStandaloneParent,
            "c.prev_sibling" => Self::CPrevSibling,
            "c_common.comment_start_after_first_star" => Self::CommentStartAfterFirstStar,
            "c_common.comment_2nd_line" => Self::Comment2ndLine,
            "shader.standalone_grandparent" => Self::ShaderStandaloneGrandparent,
            _ => return None,
        })
    }
}

impl BuiltinOffset {
    pub fn named(name: &str) -> Option<Self> {
        (name == "c.preproc_offset").then_some(Self::CPreprocOffset)
    }
}

/// `None` means no match. `Some(None)` matches but leaves the line alone.
pub(super) fn apply_rule(
    rule: BuiltinRule,
    cx: &Context<'_, '_>,
    line: Line<'_>,
) -> Option<Option<Indentation>> {
    let found =
        |anchor: Option<usize>, offset: i64| Some(anchor.map(|anchor| Indentation { anchor, offset }));
    let Line {
        node, parent, bol, ..
    } = line;
    match rule {
        BuiltinRule::CParenthesizedExpression => {
            if !matches_type(parent, "binary_expression") && !matches_type(parent, "conditional_expression") {
                return None;
            }
            let paren = std::iter::successors(Some(parent), Node::parent)
                .find(|n| n.kind().contains("parenthesized_expression"))?;
            found(paren.named_child(0).map(|n| n.start_byte()), 0)
        }
        BuiltinRule::CForLoop => {
            if !parent.kind().contains("for_statement") {
                return None;
            }
            let node = node?;
            if Some(node) == last_child(parent, true) {
                return found(c_common_standalone_parent(cx, parent), cx.offset);
            }
            if node.is_named() {
                let index = named_index(node);
                if index == 0 {
                    return found(parent.child(1).map(|c| c.start_byte()), 1);
                }
                if (1..=2).contains(&index) {
                    return found(node.prev_named_sibling().map(|s| s.start_byte()), 0);
                }
            }
            if node.kind().contains(')') {
                return found(parent.child(1).map(|c| c.start_byte()), 0);
            }
            None
        }
        BuiltinRule::CLabels => {
            if node.is_some_and(|n| n.kind().contains("labeled_statement")) {
                return found(c_standalone_parent(cx, parent), 0);
            }
            if parent.kind().contains("labeled_statement") {
                return found(c_standalone_parent(cx, parent), cx.offset);
            }
            let node = node?;
            if !node.kind().contains('}')
                && node
                    .prev_sibling()
                    .is_some_and(|s| s.kind().contains("labeled_statement"))
            {
                return found(c_prev_sibling(cx, line), 0);
            }
            None
        }
        BuiltinRule::CMacroHeuristic => {
            let after_expression = parent
                .prev_sibling()
                .is_some_and(|s| s.kind().contains("expression_statement"));
            if !parent.kind().contains("compound_statement") || !after_expression {
                return None;
            }
            let parent_bol = cx.indentation_of(parent.start_byte());
            if node.is_some_and(|n| n.kind().contains('}')) {
                return found(Some(parent_bol), 0);
            }
            if node.is_some() && parent.named_child(0) == node {
                return found(Some(parent_bol), cx.offset);
            }
            None
        }
        BuiltinRule::CBaseline => Some(baseline(cx, node, parent, bol)),
    }
}

fn baseline(
    cx: &Context<'_, '_>,
    node: Option<Node<'_>>,
    parent: Node<'_>,
    bol: usize,
) -> Option<Indentation> {
    let at = |anchor: Option<usize>, offset: i64| anchor.map(|anchor| Indentation { anchor, offset });
    let is = |n: Option<Node<'_>>, pattern: &str| n.is_some_and(|n| matches_type(n, pattern));
    let first = parent.child(0);
    let closer = |n: Option<Node<'_>>| n.is_some_and(|n| n.kind().contains(')') || n.kind().contains(']'));
    if is(node, "}") && is(first, "{") {
        return at(c_common_standalone_parent(cx, parent), 0);
    }
    // Blank lines have no node and must follow the surrounding structure.
    let prev_line = node.and_then(|_| cx.prev_line_node(bol));
    if prev_line.and_then(|p| p.parent()) == Some(parent) && !closer(node) {
        return at(prev_line.map(|p| p.start_byte()), 0);
    }
    if first.is_some_and(|f| f.kind().contains('(') || f.kind().contains('[')) {
        let mut first_sibling = parent.named_child(0);
        while let Some(sibling) = first_sibling.filter(|s| is_comment(*s)) {
            first_sibling = sibling.next_named_sibling();
        }
        let opener = first.map(|f| f.start_byte());
        if closer(node) {
            return at(opener, 0);
        }
        if node.is_some() && node == first_sibling {
            return at(opener, 1);
        }
        let Some(node) = node else {
            return match first_sibling {
                Some(sibling) => at(Some(sibling.start_byte()), 0),
                None => at(opener, 1),
            };
        };
        return at(
            c_common_prev_standalone_sibling(cx, node).or_else(|| first_sibling.map(|s| s.start_byte())),
            0,
        );
    }
    if is(first, "{") && node.and_then(|n| n.prev_named_sibling()).is_some() {
        let first_named = parent.named_child(0);
        if first_named.is_some_and(is_comment) {
            return at(c_common_standalone_parent(cx, parent), cx.offset);
        }
        return at(first_named.map(|n| n.start_byte()), 0);
    }
    if node.is_some_and(|n| parent_ignoring_preproc(n) == Some(cx.root)) {
        return at(Some(cx.chars.line_start(bol)), 0);
    }
    at(c_common_standalone_parent(cx, parent), cx.offset)
}

fn matches_type(node: Node<'_>, pattern: &str) -> bool {
    node.kind().contains(pattern)
}

fn is_comment(node: Node<'_>) -> bool {
    ["comment", "line_comment", "block_comment", "//", "/*"]
        .iter()
        .any(|t| node.kind().contains(t))
}

fn named_index(node: Node<'_>) -> usize {
    std::iter::successors(node.prev_named_sibling(), Node::prev_named_sibling).count()
}

fn parent_ignoring_preproc(node: Node<'_>) -> Option<Node<'_>> {
    std::iter::successors(node.parent(), Node::parent).find(|p| !p.kind().contains("preproc"))
}

/// A leading `.` in a method chain can serve as a standalone anchor.
fn c_common_standalone(cx: &Context<'_, '_>, node: Node<'_>) -> Option<usize> {
    let start = node.start_byte();
    let indentation = cx.indentation_of(start);
    if indentation >= start || (cx.chars.at(indentation) == Some('.') && cx.chars.next(indentation) >= start)
    {
        return Some(start);
    }
    (cx.chars.at(indentation) == Some('.')).then_some(indentation)
}

fn c_common_standalone_parent(cx: &Context<'_, '_>, parent: Node<'_>) -> Option<usize> {
    std::iter::successors(Some(parent), Node::parent).find_map(|n| c_common_standalone(cx, n))
}

fn c_common_prev_standalone_sibling(cx: &Context<'_, '_>, node: Node<'_>) -> Option<usize> {
    let mut sibling = node.prev_named_sibling();
    while let Some(s) = sibling {
        if let Some(anchor) = c_common_standalone(cx, s) {
            return Some(anchor);
        }
        sibling = s.prev_named_sibling();
    }
    None
}

fn c_standalone_parent(cx: &Context<'_, '_>, parent: Node<'_>) -> Option<usize> {
    std::iter::successors(Some(parent), Node::parent)
        .find(|n| {
            !n.kind().contains("preproc")
                && !n.kind().contains("labeled_statement")
                && cx.starts_line(n.start_byte())
        })
        .map(|n| n.start_byte())
}

/// Look inside labels and preprocessor branches for a sibling that starts a line
/// or is the parent's first named child.
fn c_prev_sibling(cx: &Context<'_, '_>, line: Line<'_>) -> Option<usize> {
    let parent = line.parent;
    let mut sibling = prev_sibling(line);
    loop {
        let s = sibling?;
        sibling = match s.kind() {
            "labeled_statement" => s.child(2),
            "preproc_if" | "preproc_ifdef" => s.child(s.child_count().checked_sub(2)?),
            "preproc_elif" | "preproc_else" => last_child(s, false),
            "#elif" | "#else" => s.parent()?.prev_named_sibling(),
            _ => {
                if cx.starts_line(s.start_byte()) || parent.named_child(0) == Some(s) {
                    return Some(s.start_byte());
                }
                s.prev_sibling()
            }
        };
    }
}

/// The `prev-adaptive-prefix` anchor ends after the previous line's prefix (bullets, comment stars and
/// blanks) when that line is inside the comment PARENT and not blank.
pub(super) fn prev_adaptive_prefix(cx: &Context<'_, '_>, parent: Node<'_>, bol: usize) -> Option<usize> {
    let comment_line_start = cx.chars.line_start(parent.start_byte());
    let prev = cx
        .prev_line_start(bol)
        .unwrap_or_else(|| cx.chars.line_start(bol));
    if prev < comment_line_start {
        return None;
    }
    let mut end = prev;
    while cx.chars.at(end).is_some_and(|c| "-–!|#%;>*·•‣⁃◦ \t".contains(c)) {
        end = cx.chars.next(end);
    }
    let blank = cx.chars.line_end(prev) == cx.indentation_of(prev);
    (!blank).then_some(end)
}

pub(super) fn matches(matcher: BuiltinMatcher, cx: &Context<'_, '_>, line: Line<'_>) -> bool {
    let Line {
        node, parent, bol, ..
    } = line;
    match matcher {
        BuiltinMatcher::LookingAtStar => cx.chars.at(bol) == Some('*'),
        BuiltinMatcher::Comment2ndLine => {
            parent.kind() == "comment" && previous_indentation(cx, bol) == Some(parent.start_byte())
        }
        BuiltinMatcher::ShaderFirstSibling => match node.and_then(|n| n.prev_named_sibling()) {
            None => true,
            Some(sibling) => {
                let start = sibling.start_byte();
                cx.chars.line_start(start) <= parent.start_byte()
                    && parent.start_byte() <= cx.chars.line_end(start)
            }
        },
        BuiltinMatcher::ShaderElseHeuristic => {
            static ELSE_LINE: LazyLock<Regex> = LazyLock::new(|| {
                #[expect(clippy::expect_used, reason = "the pattern is a constant")]
                Regex::new(r"^[ \t]*else[ \t]*$").expect("a valid pattern")
            });
            node.is_none() && previous_line_text(cx, bol).is_some_and(|text| ELSE_LINE.is_match(&text))
        }
        BuiltinMatcher::SlangAccessorGroup => {
            node.is_some_and(|n| n.kind() == "compound_statement" && n.child(0).is_some())
        }
        BuiltinMatcher::CErrorDirective => node.is_some_and(|n| {
            n.kind() == "ERROR" && n.named_child(0).is_some_and(|c| c.kind() == "preproc_directive")
        }),
        BuiltinMatcher::CAfterDirectiveLine => {
            previous_indentation(cx, bol).is_some_and(|at| cx.chars.at(at) == Some('#'))
        }
        BuiltinMatcher::CDirective => cx.starts_directive(bol),
    }
}

fn previous_line_text(cx: &Context<'_, '_>, bol: usize) -> Option<String> {
    let prev = cx.prev_line_start(bol)?;
    Some(cx.chars.string(prev, cx.chars.line_end(prev)))
}

fn previous_indentation(cx: &Context<'_, '_>, bol: usize) -> Option<usize> {
    Some(cx.indentation_of(cx.prev_line_start(bol)?))
}

pub(super) fn anchor(anchor: BuiltinAnchor, cx: &Context<'_, '_>, line: Line<'_>) -> Option<usize> {
    let Line { parent, bol, .. } = line;
    match anchor {
        BuiltinAnchor::CStandaloneParent => c_standalone_parent(cx, parent),
        BuiltinAnchor::CPrevSibling => c_prev_sibling(cx, line),
        BuiltinAnchor::CommentStartAfterFirstStar => {
            let start = parent.start_byte();
            let opens = cx.chars.at(start) == Some('/') && cx.chars.at(cx.chars.next(start)) == Some('*');
            Some(if opens {
                cx.chars.next(cx.chars.next(start))
            } else {
                start
            })
        }
        BuiltinAnchor::Comment2ndLine => comment_2nd_line_anchor(cx, bol),
        BuiltinAnchor::ShaderStandaloneGrandparent => std::iter::successors(parent.parent(), Node::parent)
            .find(|n| cx.starts_line(n.start_byte()))
            .map(|n| n.start_byte()),
    }
}

/// With text after the opener, anchor one character before it.
/// Otherwise a leading `*` shifts the anchor one place right.
fn comment_2nd_line_anchor(cx: &Context<'_, '_>, bol: usize) -> Option<usize> {
    let start = previous_indentation(cx, bol)?;
    let chars = &cx.chars;
    if chars.at(start) != Some('/') {
        return None;
    }
    let mark = chars.at(chars.next(start)).filter(|c| matches!(c, '/' | '*'))?;
    let mut end = chars.next(start);
    while chars.at(end) == Some(mark) {
        end = chars.next(end);
    }
    while matches!(chars.at(end), Some(' ' | '\t' | '\x0c')) {
        end = chars.next(end);
    }
    if chars.skip_blanks(end) < chars.line_end(start) {
        return Some(chars.prev(end));
    }
    let after = chars.skip_blanks_back(end, start);
    Some(if chars.at(bol) == Some('*') {
        after
    } else {
        chars.prev(after)
    })
}

pub(super) fn offset(offset: BuiltinOffset, cx: &Context<'_, '_>, line: Line<'_>) -> Option<i64> {
    match offset {
        BuiltinOffset::CPreprocOffset => {
            let node = crate::syntax::node::node_on(cx.root, line.tree_bol, line.tree_bol);
            let top = node
                .parent()
                .and_then(|p| p.parent())
                .is_some_and(|g| g.kind() == "translation_unit");
            Some(if top { 0 } else { cx.offset })
        }
    }
}
