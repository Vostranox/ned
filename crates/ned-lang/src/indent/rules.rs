// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Rule evaluation is derived from GNU Emacs's `treesit.el` (GPL-3.0-or-later).
//! The first match wins, even if its anchor or offset leaves the line unchanged.
//! Type patterns are unanchored regex searches (`block` also matches `match_block`).

use std::cell::RefCell;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{ErrorKind, Kinded};
use regex::Regex;
use streaming_iterator::StreamingIterator;
use thiserror::Error;
use tree_sitter::{Language, Node, Query, QueryCursor};

use super::luadata::{Data, DataError, Table};
use super::preproc;
use super::presets::{self, BuiltinAnchor, BuiltinMatcher, BuiltinOffset, BuiltinRule};
use crate::syntax::columns::display_column;
use crate::syntax::node::{child_index, field_name, largest_node_at, last_child, node_on};

/// Add `offset` to the display column of byte position `anchor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Indentation {
    pub anchor: usize,
    pub offset: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum RuleError {
    #[error(transparent)]
    Data(#[from] DataError),
    #[error("rule {index}: {message}")]
    Rule {
        /// The 1-based index of the rule, or 0 for an error in the enclosing table.
        index: usize,
        message: String,
    },
    #[error("rule query {query:?}: {message}")]
    Query { query: String, message: String },
}

impl Kinded for RuleError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

#[derive(Clone, Debug)]
enum NodeTest {
    Any,
    Null,
    Type(Regex),
}

#[derive(Clone, Debug)]
enum Matcher {
    Match {
        node: NodeTest,
        parent: Option<Regex>,
        field: Option<Regex>,
        min: Option<usize>,
        max: Option<usize>,
    },
    NodeIs(Regex),
    ParentIs(Regex),
    FieldIs(Regex),
    NodeParentGrandParent {
        node: Option<Regex>,
        parent: Option<Regex>,
        grand_parent: Option<Regex>,
    },
    PrevLineIs(Regex),
    NoNode,
    CatchAll,
    /// A query run on PARENT captures NODE; the number indexes the compiled queries.
    Query(usize),
    And(Vec<Matcher>),
    Or(Vec<Matcher>),
    Not(Box<Matcher>),
    Builtin(BuiltinMatcher),
}

#[derive(Clone, Debug)]
enum Anchor {
    Parent,
    ParentBol,
    GrandParent,
    GreatGrandParent,
    FirstSibling,
    NthSibling(u32, bool),
    PrevSibling,
    StandaloneParent,
    PrevLine,
    Column0,
    NoIndent,
    PrevAdaptivePrefix,
    And(Vec<Anchor>),
    Builtin(BuiltinAnchor),
}

#[derive(Clone, Copy, Debug)]
enum Offset {
    Columns(i64),
    Language,
    Nil,
    Builtin(BuiltinOffset),
}

#[derive(Clone, Debug)]
enum Rule {
    Simple {
        matcher: Matcher,
        anchor: Anchor,
        offset: Offset,
    },
    Function(BuiltinRule),
}

#[derive(Clone, Debug)]
pub struct RuleSet {
    rules: Vec<Rule>,
    queries: Vec<String>,
    /// Use the parent of a zero-width `}` inserted by error recovery on a blank line.
    pub(super) virtual_brace: bool,
    /// Unclosed headers the parser cannot yet place in a block.
    pub(super) opener: Option<Regex>,
    /// Whether code indents as it would without the preprocessor directives' lines ([`super::preproc`]).
    transparent_preproc: bool,
}

/// Compile queries once per grammar.
pub struct CompiledRules {
    pub(super) rules: Arc<RuleSet>,
    queries: Vec<Query>,
    language: Language,
}

thread_local! {
    /// Reuse the cursor to avoid allocating one per line.
    static QUERY_CURSOR: RefCell<QueryCursor> = RefCell::new(QueryCursor::new());
}

fn regex(data: &Data) -> Result<Regex, String> {
    let pattern = data.as_str().ok_or("a type pattern is a string")?;
    Regex::new(pattern).map_err(|e| format!("bad pattern {pattern:?}: {e}"))
}

impl RuleSet {
    pub fn opens_block(&self, line: &str) -> bool {
        self.opener.as_ref().is_some_and(|r| r.is_match(line))
    }

    pub fn from_lua(source: &str) -> Result<Self, RuleError> {
        Self::from_data(&super::luadata::parse(source)?)
    }

    /// Accept a list or a table with `rules` and optional `opener`, `virtual_brace` and `transparent_preproc`.
    pub fn from_data(data: &Data) -> Result<Self, RuleError> {
        let invalid = |message: &str| RuleError::Rule {
            index: 0,
            message: message.to_owned(),
        };
        let table = data
            .as_table()
            .ok_or_else(|| invalid("a rule table is a Lua table"))?;
        let flag = |name: &str| table.get(name) == Some(&Data::Bool(true));
        let (list, virtual_brace, transparent_preproc) = match table.get("rules") {
            Some(rules) => (
                rules.as_table().ok_or_else(|| invalid("`rules` is a list"))?,
                flag("virtual_brace"),
                flag("transparent_preproc"),
            ),
            None => (table, false, false),
        };
        let mut set = Self {
            rules: Vec::with_capacity(list.list.len()),
            queries: Vec::new(),
            opener: table
                .get("opener")
                .map(regex)
                .transpose()
                .map_err(|e| invalid(&e))?,
            virtual_brace,
            transparent_preproc,
        };
        for (i, rule) in list.list.iter().enumerate() {
            let rule = set.rule(rule).map_err(|message| RuleError::Rule {
                index: i + 1,
                message,
            })?;
            set.rules.push(rule);
        }
        Ok(set)
    }

    pub fn compile(self: &Arc<Self>, language: &Language) -> Result<CompiledRules, RuleError> {
        let queries = self
            .queries
            .iter()
            .map(|source| {
                Query::new(language, source).map_err(|e| RuleError::Query {
                    query: source.clone(),
                    message: e.message,
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(CompiledRules {
            rules: Arc::clone(self),
            queries,
            language: language.clone(),
        })
    }

    fn rule(&mut self, data: &Data) -> Result<Rule, String> {
        if let Some(name) = data.as_str() {
            return BuiltinRule::named(name)
                .map(Rule::Function)
                .ok_or_else(|| format!("unknown rule function {name:?}"));
        }
        let table = data
            .as_table()
            .ok_or("a rule is a table or the name of a rule function")?;
        let anchor = anchor(table.get("anchor").ok_or("a rule needs an anchor")?)?;
        let offset = offset(table.get("offset"))?;
        let matcher = self.matcher(table)?;
        Ok(Rule::Simple {
            matcher,
            anchor,
            offset,
        })
    }

    /// Only the first matcher key counts. Use `and` or `or` to combine matchers.
    fn matcher(&mut self, table: &Table) -> Result<Matcher, String> {
        let optional = |key: &str, t: &Table| t.get(key).map(regex).transpose();
        for (key, value) in &table.fields {
            let matcher = match key.as_str() {
                "match" => {
                    let m = value.as_table().ok_or("`match` takes a table")?;
                    Matcher::Match {
                        node: match (m.get("node"), m.get("no_node")) {
                            (_, Some(Data::Bool(true))) => NodeTest::Null,
                            (Some(node), _) => NodeTest::Type(regex(node)?),
                            (None, _) => NodeTest::Any,
                        },
                        parent: optional("parent", m)?,
                        field: optional("field", m)?,
                        min: index(m.get("min"))?,
                        max: index(m.get("max"))?,
                    }
                }
                "node_is" => Matcher::NodeIs(regex(value)?),
                "parent_is" => Matcher::ParentIs(regex(value)?),
                "field_is" => Matcher::FieldIs(regex(value)?),
                "n_p_gp" => {
                    let m = value.as_table().ok_or("`n_p_gp` takes a table")?;
                    Matcher::NodeParentGrandParent {
                        node: optional("node", m)?,
                        parent: optional("parent", m)?,
                        grand_parent: optional("grand_parent", m)?,
                    }
                }
                "prev_line_is" => Matcher::PrevLineIs(regex(value)?),
                "no_node" => Matcher::NoNode,
                "catch_all" => Matcher::CatchAll,
                "query" => {
                    self.queries
                        .push(value.as_str().ok_or("`query` takes a string")?.to_owned());
                    Matcher::Query(self.queries.len() - 1)
                }
                "and" | "or" => {
                    let parts = value.as_table().ok_or("`and` and `or` take a list")?;
                    let parts = parts
                        .list
                        .iter()
                        .map(|p| self.matcher(p.as_table().ok_or("a matcher is a table")?))
                        .collect::<Result<Vec<_>, _>>()?;
                    if key == "and" {
                        Matcher::And(parts)
                    } else {
                        Matcher::Or(parts)
                    }
                }
                "not" => Matcher::Not(Box::new(
                    self.matcher(value.as_table().ok_or("`not` takes a matcher")?)?,
                )),
                "fn" => {
                    let name = value.as_str().ok_or("`fn` takes a name")?;
                    Matcher::Builtin(
                        BuiltinMatcher::named(name).ok_or_else(|| format!("unknown matcher {name:?}"))?,
                    )
                }
                _ => continue,
            };
            return Ok(matcher);
        }
        Err("a rule needs a matcher".to_owned())
    }
}

fn index(data: Option<&Data>) -> Result<Option<usize>, String> {
    data.map(|d| {
        d.as_int()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| "an index is a number ≥ 0".to_owned())
    })
    .transpose()
}

fn anchor(data: &Data) -> Result<Anchor, String> {
    if let Some(table) = data.as_table() {
        if let Some(n) = table.get("nth_sibling") {
            let n = n
                .as_int()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or("`nth_sibling` takes a number")?;
            return Ok(Anchor::NthSibling(
                n,
                table.get("named") == Some(&Data::Bool(true)),
            ));
        }
        if let Some(all) = table.get("and").and_then(Data::as_table) {
            return Ok(Anchor::And(
                all.list.iter().map(anchor).collect::<Result<_, _>>()?,
            ));
        }
        return Err("an anchor table is `{ nth_sibling = n }` or `{ and = { … } }`".to_owned());
    }
    let name = data.as_str().ok_or("an anchor is a name")?;
    Ok(match name {
        "parent" => Anchor::Parent,
        "parent-bol" => Anchor::ParentBol,
        "grand-parent" => Anchor::GrandParent,
        "great-grand-parent" => Anchor::GreatGrandParent,
        "first-sibling" => Anchor::FirstSibling,
        "prev-sibling" => Anchor::PrevSibling,
        "standalone-parent" => Anchor::StandaloneParent,
        "prev-line" => Anchor::PrevLine,
        "column-0" => Anchor::Column0,
        "no-indent" => Anchor::NoIndent,
        "prev-adaptive-prefix" => Anchor::PrevAdaptivePrefix,
        other => {
            Anchor::Builtin(BuiltinAnchor::named(other).ok_or_else(|| format!("unknown anchor {other:?}"))?)
        }
    })
}

fn offset(data: Option<&Data>) -> Result<Offset, String> {
    Ok(match data {
        None | Some(Data::Nil) => Offset::Nil,
        Some(Data::Str(name)) if name == "offset" => Offset::Language,
        Some(Data::Str(name)) => {
            Offset::Builtin(BuiltinOffset::named(name).ok_or_else(|| format!("unknown offset {name:?}"))?)
        }
        Some(other) => Offset::Columns(other.as_int().ok_or("an offset is a number, a name or nil")?),
    })
}

#[derive(Clone, Copy, Debug)]
pub struct Line<'t> {
    /// The largest node starting at BOL, `None` on a blank line or inside a token.
    pub node: Option<Node<'t>>,
    /// NODE's parent, or the smallest node covering BOL.
    pub parent: Node<'t>,
    /// The first non-blank position of the line (its end when blank).
    pub bol: usize,
    /// BOL as the tree sees it ([`Context::tree_pos`]), for node lookups.
    pub tree_bol: usize,
}

pub struct Context<'a, 't> {
    pub chars: crate::syntax::CharCursor<'a>,
    pub root: Node<'t>,
    pub tab_width: u32,
    pub offset: i64,
    /// Keep directive ranges in source order for `preproc::directive_at`.
    pub directives: &'t [Range<usize>],
    /// Skip directive lines in previous-line lookups on the directive-free tree.
    pub without_directives: bool,
}

impl<'t> Context<'_, 't> {
    pub fn column(&self, pos: usize) -> u32 {
        display_column(self.chars.text(), pos, self.tab_width)
    }

    pub fn indentation_of(&self, pos: usize) -> usize {
        self.chars.indentation_of(pos)
    }

    pub fn starts_line(&self, pos: usize) -> bool {
        self.indentation_of(pos) >= pos
    }

    /// The byte position for tree lookups. Map the CR in a CRLF pair to the LF, since the grammar treats
    /// the CR as whitespace before the line break.
    pub fn tree_pos(&self, pos: usize) -> usize {
        if self.chars.crlf_at(pos) { pos + 1 } else { pos }
    }

    pub fn line_at(&self, bol: usize, virtual_brace: bool) -> Line<'t> {
        let tree_bol = self.tree_pos(bol);
        let (node, mut parent) = match largest_node_at(self.root, tree_bol) {
            // A missing closer at EOF still belongs to the block, but the line is blank.
            Some((node, parent)) => ((!node.is_missing()).then_some(node), parent),
            None => (None, node_on(self.root, tree_bol, tree_bol)),
        };
        if virtual_brace && node.is_none() {
            let smallest = crate::syntax::node::node_at(self.root, tree_bol, false);
            if smallest.kind() == "}"
                && smallest.start_byte() == smallest.end_byte()
                && let Some(p) = smallest.parent()
            {
                parent = p;
            }
        }
        Line {
            node,
            parent,
            bol,
            tree_bol,
        }
    }

    pub fn prev_line_start(&self, pos: usize) -> Option<usize> {
        let mut line_start = self.chars.line_start(pos);
        loop {
            if line_start == 0 {
                return None;
            }
            line_start = self.chars.line_start(self.chars.prev(line_start));
            match preproc::directive_at(self.directives, line_start) {
                Some(directive) if self.without_directives => line_start = directive.start,
                _ => return Some(line_start),
            }
        }
    }

    pub fn starts_directive(&self, bol: usize) -> bool {
        preproc::directive_at(self.directives, bol)
            .is_some_and(|directive| directive.start == self.chars.line_start(bol))
    }

    pub fn prev_line_node(&self, bol: usize) -> Option<Node<'t>> {
        let prev = self.indentation_of(self.prev_line_start(bol)?);
        largest_node_at(self.root, self.tree_pos(prev)).map(|(node, _)| node)
    }
}

impl CompiledRules {
    pub fn transparent_preproc(&self) -> bool {
        self.rules.transparent_preproc
    }

    pub fn language(&self) -> &Language {
        &self.language
    }

    pub fn indent(&self, cx: &Context<'_, '_>, bol: usize) -> Option<Indentation> {
        let line = cx.line_at(bol, self.rules.virtual_brace);
        for rule in &self.rules.rules {
            match rule {
                Rule::Function(function) => {
                    if let Some(found) = presets::apply_rule(*function, cx, line) {
                        return found;
                    }
                }
                Rule::Simple {
                    matcher,
                    anchor,
                    offset,
                } => {
                    if self.matches(matcher, cx, line) {
                        let anchor = self.anchor(anchor, cx, line)?;
                        let offset = match offset {
                            Offset::Columns(n) => *n,
                            Offset::Language => cx.offset,
                            Offset::Nil => return None,
                            Offset::Builtin(builtin) => presets::offset(*builtin, cx, line)?,
                        };
                        return Some(Indentation { anchor, offset });
                    }
                }
            }
        }
        None
    }

    fn matches(&self, matcher: &Matcher, cx: &Context<'_, '_>, line: Line<'_>) -> bool {
        match matcher {
            Matcher::Match {
                node,
                parent,
                field,
                min,
                max,
            } => {
                let node_ok = match node {
                    NodeTest::Any => true,
                    NodeTest::Null => line.node.is_none(),
                    NodeTest::Type(regex) => regex.is_match(kind(line.node)),
                };
                node_ok
                    && parent.as_ref().is_none_or(|r| r.is_match(line.parent.kind()))
                    && field
                        .as_ref()
                        .is_none_or(|r| r.is_match(line.node.and_then(field_name).unwrap_or("")))
                    && min.is_none_or(|m| line.node.is_some_and(|n| child_index(n) >= m))
                    && max.is_none_or(|m| line.node.is_some_and(|n| child_index(n) <= m))
            }
            Matcher::NodeIs(regex) => regex.is_match(kind(line.node)),
            Matcher::ParentIs(regex) => regex.is_match(line.parent.kind()),
            Matcher::FieldIs(regex) => regex.is_match(line.node.and_then(field_name).unwrap_or("")),
            Matcher::NodeParentGrandParent {
                node,
                parent,
                grand_parent,
            } => {
                node.as_ref().is_none_or(|r| r.is_match(kind(line.node)))
                    && parent.as_ref().is_none_or(|r| r.is_match(line.parent.kind()))
                    && grand_parent
                        .as_ref()
                        .is_none_or(|r| line.parent.parent().is_some_and(|g| r.is_match(g.kind())))
            }
            Matcher::PrevLineIs(regex) => cx
                .prev_line_node(line.bol)
                .is_some_and(|n| regex.is_match(n.kind())),
            Matcher::NoNode => line.node.is_none(),
            Matcher::CatchAll => true,
            Matcher::Query(i) => self.captured(*i, cx, line),
            Matcher::And(all) => all.iter().all(|m| self.matches(m, cx, line)),
            Matcher::Or(any) => any.iter().any(|m| self.matches(m, cx, line)),
            Matcher::Not(inner) => !self.matches(inner, cx, line),
            Matcher::Builtin(builtin) => presets::matches(*builtin, cx, line),
        }
    }

    /// Only matches overlapping NODE can capture it, even when PARENT spans the file.
    fn captured(&self, index: usize, cx: &Context<'_, '_>, line: Line<'_>) -> bool {
        let Some(node) = line.node else { return false };
        let text = cx.chars.text();
        let source = |n: Node<'_>| text.chunks(n.byte_range()).map(str::as_bytes);
        // A zero-width NODE still needs a byte for the range to meet it.
        let range = node.start_byte()..node.end_byte().max(node.start_byte() + 1);
        QUERY_CURSOR.with_borrow_mut(|cursor| {
            cursor.set_byte_range(range);
            let mut captures = cursor.captures(&self.queries[index], line.parent, source);
            while let Some((found, i)) = captures.next() {
                if found.captures()[*i].node == node {
                    return true;
                }
            }
            false
        })
    }

    fn anchor(&self, anchor: &Anchor, cx: &Context<'_, '_>, line: Line<'_>) -> Option<usize> {
        let parent = line.parent;
        Some(match anchor {
            Anchor::Parent => parent.start_byte(),
            Anchor::ParentBol => cx.indentation_of(parent.start_byte()),
            Anchor::GrandParent => parent.parent()?.start_byte(),
            Anchor::GreatGrandParent => parent.parent()?.parent()?.start_byte(),
            Anchor::FirstSibling => parent.child(0)?.start_byte(),
            Anchor::NthSibling(n, named) => {
                if *named {
                    parent.named_child(*n)?.start_byte()
                } else {
                    parent.child(*n)?.start_byte()
                }
            }
            Anchor::PrevSibling => prev_sibling(line)?.start_byte(),
            Anchor::StandaloneParent => std::iter::successors(Some(parent), Node::parent)
                .find(|n| cx.starts_line(n.start_byte()))?
                .start_byte(),
            Anchor::PrevLine => cx.indentation_of(cx.prev_line_start(line.bol).unwrap_or(line.bol)),
            Anchor::Column0 => cx.chars.line_start(line.bol),
            Anchor::NoIndent => line.bol,
            Anchor::PrevAdaptivePrefix => presets::prev_adaptive_prefix(cx, parent, line.bol)?,
            Anchor::And(all) => {
                let mut last = None;
                for anchor in all {
                    last = Some(self.anchor(anchor, cx, line)?);
                }
                last?
            }
            Anchor::Builtin(builtin) => presets::anchor(*builtin, cx, line)?,
        })
    }
}

fn kind<'t>(node: Option<Node<'t>>) -> &'t str {
    node.map_or("", |n| n.kind())
}

/// Blank lines have no NODE. Use the child spanning or following BOL to find a sibling.
pub(super) fn prev_sibling(line: Line<'_>) -> Option<Node<'_>> {
    line.node
        .and_then(|n| n.prev_named_sibling())
        .or_else(|| {
            crate::syntax::node::first_child_for_pos(line.parent, line.tree_bol, false)?.prev_named_sibling()
        })
        .or_else(|| last_child(line.parent, true))
}
