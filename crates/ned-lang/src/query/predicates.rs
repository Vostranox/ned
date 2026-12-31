// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The cursor handles `#eq?`, `#match?`, `#any-of?` and their variants.
//! Tree-sitter leaves general predicates to the host. Ignoring one can silently
//! introduce extra matches. A predicate on an absent capture holds, as it does
//! for tree-sitter's own text predicates.

use std::ops::Range;

use ned_base::ColumnUnit;
use ned_text::Text;
use regex::Regex;
use tree_sitter::{Language, Node, QueryCapture, QueryPredicate, QueryPredicateArg};

use super::compat;

#[derive(Debug)]
pub(crate) enum Predicate {
    Match {
        capture: u32,
        regex: regex::bytes::Regex,
        negate: bool,
        any: bool,
    },
    Ancestor {
        capture: u32,
        kinds: KindSet,
        negate: bool,
    },
    Parent {
        capture: u32,
        kinds: KindSet,
        negate: bool,
    },
    Kind {
        capture: u32,
        kinds: KindSet,
        negate: bool,
    },
    Contains {
        capture: u32,
        needles: Box<[Box<str>]>,
    },
    SameLine {
        a: u32,
        b: u32,
        negate: bool,
    },
    OneLine {
        capture: u32,
        negate: bool,
    },
}

/// Directives change what a match reports without affecting whether it matches.
#[derive(Debug)]
pub(crate) enum Directive {
    /// `#offset!`: rows and byte columns added to the start and the end of the capture's range.
    Offset {
        capture: u32,
        start: (i64, i64),
        end: (i64, i64),
    },
    /// `#trim!` takes two flags for the start and two for the end, each pair in the order
    /// `(blank lines, whitespace)`.
    /// Without arguments, trim only trailing blank lines.
    Trim {
        capture: u32,
        start_lines: bool,
        start_chars: bool,
        end_lines: bool,
        end_chars: bool,
    },
    Strip {
        capture: u32,
        regex: Regex,
    },
    /// Keep the run ending next to the anchor. Adjacent nodes can overlap or
    /// end and start on consecutive rows (tree-sitter-tags).
    SelectAdjacent {
        items: u32,
        anchor: u32,
    },
}

#[derive(Debug)]
pub(crate) enum Compiled {
    Predicate(Predicate),
    Directive(Directive),
}

#[derive(Debug)]
pub(crate) enum PredicateError {
    Unknown,
    Bad(String),
}

pub(crate) fn compile(p: &QueryPredicate, language: &Language) -> Result<Compiled, PredicateError> {
    let op = &*p.operator;
    let (any, rest) = op.strip_prefix("any-").map_or((false, op), |rest| (true, rest));
    let (negate, base) = rest
        .strip_prefix("not-")
        .map_or((false, rest), |base| (true, base));
    let args = &p.args;
    let predicate = match (base, any, negate) {
        ("lua-match?", _, _) => {
            let [capture, pattern] = two(args)?;
            Predicate::Match {
                capture: capture_arg(capture)?,
                regex: lua_regex(string(pattern)?)?,
                negate,
                any,
            }
        }
        ("has-ancestor?" | "has-parent?" | "kind-eq?", false, _) => {
            let (capture, kinds) = capture_and_strings(args)?;
            let kinds = KindSet::new(language, &kinds);
            match base {
                "has-ancestor?" => Predicate::Ancestor {
                    capture,
                    kinds,
                    negate,
                },
                "has-parent?" => Predicate::Parent {
                    capture,
                    kinds,
                    negate,
                },
                _ => Predicate::Kind {
                    capture,
                    kinds,
                    negate,
                },
            }
        }
        ("contains?", false, false) => {
            let (capture, needles) = capture_and_strings(args)?;
            Predicate::Contains {
                capture,
                needles: needles.into_iter().map(Box::from).collect(),
            }
        }
        ("same-line?", false, _) => {
            let [a, b] = two(args)?;
            Predicate::SameLine {
                a: capture_arg(a)?,
                b: capture_arg(b)?,
                negate,
            }
        }
        ("one-line?", false, _) => {
            let [capture] = args.as_ref() else {
                return Err(PredicateError::Bad("takes one capture".to_owned()));
            };
            Predicate::OneLine {
                capture: capture_arg(capture)?,
                negate,
            }
        }
        _ => return directive(op, args).map(Compiled::Directive),
    };
    Ok(Compiled::Predicate(predicate))
}

fn directive(op: &str, args: &[QueryPredicateArg]) -> Result<Directive, PredicateError> {
    match op {
        "offset!" => offset(args),
        "trim!" => trim(args),
        "strip!" => {
            let [capture, pattern] = two(args)?;
            Ok(Directive::Strip {
                capture: capture_arg(capture)?,
                regex: Regex::new(string(pattern)?).map_err(|e| PredicateError::Bad(e.to_string()))?,
            })
        }
        "select-adjacent!" => {
            let [items, anchor] = two(args)?;
            Ok(Directive::SelectAdjacent {
                items: capture_arg(items)?,
                anchor: capture_arg(anchor)?,
            })
        }
        _ => Err(PredicateError::Unknown),
    }
}

impl Predicate {
    pub(crate) fn holds<'t>(
        &self,
        captures: &[QueryCapture<'t>],
        ancestry: &mut Ancestry<'t>,
        text: &Text,
        scratch: &mut String,
    ) -> bool {
        match self {
            Self::Match {
                capture,
                regex,
                negate,
                any,
            } => {
                let mut seen = false;
                for node in nodes(captures, *capture) {
                    seen = true;
                    let hit =
                        regex.is_match(node_text(text, node.byte_range(), scratch).as_bytes()) != *negate;
                    if hit == *any {
                        return hit;
                    }
                }
                !seen || !*any
            }
            Self::Ancestor {
                capture,
                kinds,
                negate,
            } => every_node(captures, *capture, |node| {
                let found = ancestry.of(node).iter().any(|a| kinds.contains(a.kind_id()));
                found != *negate
            }),
            Self::Parent {
                capture,
                kinds,
                negate,
            } => every_node(captures, *capture, |node| {
                let parent = ancestry.of(node).last();
                parent.is_some_and(|p| kinds.contains(p.kind_id())) != *negate
            }),
            Self::Kind {
                capture,
                kinds,
                negate,
            } => every_node(captures, *capture, |node| {
                kinds.contains(node.kind_id()) != *negate
            }),
            Self::Contains { capture, needles } => {
                let mut seen = false;
                for node in nodes(captures, *capture) {
                    seen = true;
                    let haystack = node_text(text, node.byte_range(), scratch);
                    if needles.iter().any(|n| haystack.contains(&**n)) {
                        return true;
                    }
                }
                !seen
            }
            Self::SameLine { a, b, negate } => {
                match (nodes(captures, *a).next(), nodes(captures, *b).next()) {
                    (Some(a), Some(b)) => (a.start_position().row == b.start_position().row) != *negate,
                    _ => true,
                }
            }
            Self::OneLine { capture, negate } => every_node(captures, *capture, |node| {
                (node.start_position().row == node.end_position().row) != *negate
            }),
        }
    }
}

impl Directive {
    pub(crate) fn capture(&self) -> u32 {
        match self {
            Self::Offset { capture, .. } | Self::Trim { capture, .. } | Self::Strip { capture, .. } => {
                *capture
            }
            Self::SelectAdjacent { items, .. } => *items,
        }
    }

    pub(crate) fn range(&self, range: Range<usize>, text: &Text, scratch: &mut String) -> Range<usize> {
        match self {
            Self::Offset { start, end, .. } => {
                let at = |pos: usize, (rows, cols): (i64, i64)| {
                    let (row, col) = text.to_line_col(pos, ColumnUnit::Byte);
                    let row = u32::try_from(i64::from(row).saturating_add(rows).max(0)).unwrap_or(u32::MAX);
                    let col = u32::try_from(i64::from(col).saturating_add(cols).max(0)).unwrap_or(u32::MAX);
                    text.from_line_col(row, col, ColumnUnit::Byte)
                };
                let (s, e) = (at(range.start, *start), at(range.end, *end));
                s..e.max(s)
            }
            Self::Trim {
                start_lines,
                start_chars,
                end_lines,
                end_chars,
                ..
            } => {
                let body = node_text(text, range.clone(), scratch);
                let (mut s, mut e) = (0, body.len());
                if *end_lines {
                    while let Some(nl) = body[s..e].rfind('\n') {
                        if !body[s + nl + 1..e].trim().is_empty() {
                            break;
                        }
                        e = s + nl;
                    }
                    if body[s..e].trim().is_empty() {
                        e = s;
                    }
                }
                if *end_chars {
                    e = s + body[s..e].trim_end().len();
                }
                if *start_lines {
                    while let Some(nl) = body[s..e].find('\n') {
                        if !body[s..s + nl].trim().is_empty() {
                            break;
                        }
                        s += nl + 1;
                    }
                }
                if *start_chars {
                    s = e - body[s..e].trim_start().len();
                }
                range.start + s..range.start + e
            }
            Self::Strip { .. } | Self::SelectAdjacent { .. } => range,
        }
    }
}

/// Tree-sitter finds parents by descending from the root, so walking up costs
/// O(depth²). Descend once and reuse shared ancestors across nearby captures.
pub(crate) struct Ancestry<'t> {
    root: Node<'t>,
    path: Vec<Node<'t>>,
    /// Several predicates in one match can ask for the same node's ancestors.
    last: Option<usize>,
}

impl<'t> Ancestry<'t> {
    pub(crate) fn new(root: Node<'t>) -> Self {
        Self {
            root,
            path: Vec::new(),
            last: None,
        }
    }

    /// The ancestors of `node`, the root first and its parent last; empty for the root.
    pub(crate) fn of(&mut self, node: Node<'t>) -> &[Node<'t>] {
        if self.last == Some(node.id()) {
            return &self.path;
        }
        self.last = Some(node.id());
        if node.id() == self.root.id() {
            self.path.clear();
            return &self.path;
        }
        let (start, end) = (node.start_byte(), node.end_byte());
        // Below the root require strict containment. A node with the same extent
        // could be a child as easily as a parent.
        let mut keep = self.path.len().min(1);
        for (i, n) in self.path.iter().enumerate().skip(1) {
            if n.id() == node.id() {
                self.path.truncate(i);
                return &self.path;
            }
            let (s, e) = (n.start_byte(), n.end_byte());
            if s > start || e < end || (s, e) == (start, end) {
                break;
            }
            keep = i + 1;
        }
        self.path.truncate(keep);
        if self.path.is_empty() {
            self.path.push(self.root);
        }
        while let Some(&last) = self.path.last() {
            match last.child_with_descendant(node) {
                Some(child) if child.id() != node.id() => self.path.push(child),
                _ => break,
            }
        }
        &self.path
    }
}

/// Include every ID with a matching name so aliases count too.
#[derive(Debug)]
pub(crate) struct KindSet {
    bits: Box<[u64]>,
    error: bool,
}

impl KindSet {
    fn new(language: &Language, names: &[&str]) -> Self {
        let count = language.node_kind_count();
        let mut bits = vec![0u64; count.div_ceil(64)];
        for id in 0..count {
            let named = u16::try_from(id)
                .ok()
                .and_then(|id| language.node_kind_for_id(id))
                .is_some_and(|kind| names.contains(&kind));
            if named {
                bits[id / 64] |= 1 << (id % 64);
            }
        }
        Self {
            bits: bits.into_boxed_slice(),
            error: names.contains(&"ERROR"),
        }
    }

    fn contains(&self, id: u16) -> bool {
        if id == u16::MAX {
            return self.error;
        }
        let id = usize::from(id);
        self.bits
            .get(id / 64)
            .is_some_and(|word| word & (1 << (id % 64)) != 0)
    }
}

pub(crate) fn nodes<'a, 't>(
    captures: &'a [QueryCapture<'t>],
    index: u32,
) -> impl Iterator<Item = Node<'t>> + 'a {
    captures.iter().filter(move |c| c.index == index).map(|c| c.node)
}

fn every_node<'t>(captures: &[QueryCapture<'t>], index: u32, test: impl FnMut(Node<'t>) -> bool) -> bool {
    nodes(captures, index).all(test)
}

/// Borrow a single chunk or copy into `scratch`. Out-of-bounds ranges read as empty.
pub(crate) fn node_text<'a>(text: &'a Text, range: Range<usize>, scratch: &'a mut String) -> &'a str {
    let Some(slice) = text.get_slice(range) else {
        return "";
    };
    let mut chunks = slice.chunks();
    match (chunks.next(), chunks.next()) {
        (None, _) => "",
        (Some(only), None) => only,
        (Some(first), Some(second)) => {
            scratch.clear();
            scratch.push_str(first);
            scratch.push_str(second);
            scratch.extend(chunks);
            scratch
        }
    }
}

fn lua_regex(pattern: &str) -> Result<regex::bytes::Regex, PredicateError> {
    let translated = compat::lua_pattern_to_regex(pattern).map_err(PredicateError::Bad)?;
    regex::bytes::Regex::new(&translated).map_err(|e| PredicateError::Bad(e.to_string()))
}

fn two(args: &[QueryPredicateArg]) -> Result<[&QueryPredicateArg; 2], PredicateError> {
    match args {
        [a, b] => Ok([a, b]),
        _ => Err(PredicateError::Bad(format!(
            "takes 2 arguments, not {}",
            args.len()
        ))),
    }
}

fn capture_arg(arg: &QueryPredicateArg) -> Result<u32, PredicateError> {
    match arg {
        QueryPredicateArg::Capture(index) => Ok(*index),
        QueryPredicateArg::String(s) => Err(PredicateError::Bad(format!("expects a capture, not \"{s}\""))),
    }
}

fn string(arg: &QueryPredicateArg) -> Result<&str, PredicateError> {
    match arg {
        QueryPredicateArg::String(s) => Ok(s),
        QueryPredicateArg::Capture(_) => {
            Err(PredicateError::Bad("expects a string, not a capture".to_owned()))
        }
    }
}

fn capture_and_strings(args: &[QueryPredicateArg]) -> Result<(u32, Vec<&str>), PredicateError> {
    let (first, rest) = args
        .split_first()
        .ok_or_else(|| PredicateError::Bad("takes a capture and strings".to_owned()))?;
    if rest.is_empty() {
        return Err(PredicateError::Bad(
            "takes a capture and at least one string".to_owned(),
        ));
    }
    let strings = rest.iter().map(string).collect::<Result<Vec<_>, _>>()?;
    Ok((capture_arg(first)?, strings))
}

fn number(arg: &QueryPredicateArg) -> Result<i64, PredicateError> {
    let s = string(arg)?;
    s.parse()
        .map_err(|_| PredicateError::Bad(format!("expects a number, not \"{s}\"")))
}

fn offset(args: &[QueryPredicateArg]) -> Result<Directive, PredicateError> {
    let [capture, start_row, start_col, end_row, end_col] = args else {
        return Err(PredicateError::Bad("takes a capture and 4 numbers".to_owned()));
    };
    Ok(Directive::Offset {
        capture: capture_arg(capture)?,
        start: (number(start_row)?, number(start_col)?),
        end: (number(end_row)?, number(end_col)?),
    })
}

fn trim(args: &[QueryPredicateArg]) -> Result<Directive, PredicateError> {
    let (capture, flags) = args
        .split_first()
        .ok_or_else(|| PredicateError::Bad("takes a capture".to_owned()))?;
    let capture = capture_arg(capture)?;
    let directive = match flags {
        [] => Directive::Trim {
            capture,
            start_lines: false,
            start_chars: false,
            end_lines: true,
            end_chars: false,
        },
        [start_lines, start_chars, end_lines, end_chars] => Directive::Trim {
            capture,
            start_lines: number(start_lines)? == 1,
            start_chars: number(start_chars)? == 1,
            end_lines: number(end_lines)? == 1,
            end_chars: number(end_chars)? == 1,
        },
        _ => return Err(PredicateError::Bad("takes a capture and 0 or 4 flags".to_owned())),
    };
    Ok(directive)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestry_finds_what_walking_up_finds_in_any_order() {
        let source = "struct s { int a; };\nint main(void) { if (f(1, g(2))) { return h[3].x; } }\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&crate::grammar::builtin::language("c").expect("c is static"))
            .expect("c loads");
        let tree = parser.parse(source, None).expect("a tree");
        let mut nodes = Vec::new();
        let mut cursor = tree.root_node().walk();
        'walk: loop {
            nodes.push(cursor.node());
            if cursor.goto_first_child() || cursor.goto_next_sibling() {
                continue;
            }
            while cursor.goto_parent() {
                if cursor.goto_next_sibling() {
                    continue 'walk;
                }
            }
            break;
        }
        let mut ancestry = Ancestry::new(tree.root_node());
        let orders = [
            nodes.clone(),
            nodes.iter().rev().copied().collect(),
            nodes.iter().step_by(2).copied().collect(),
        ];
        for order in orders {
            for node in order {
                let mut expected = Vec::new();
                let mut up = node.parent();
                while let Some(parent) = up {
                    expected.push(parent.id());
                    up = parent.parent();
                }
                expected.reverse();
                for _ in 0..2 {
                    let found: Vec<usize> = ancestry.of(node).iter().map(Node::id).collect();
                    assert_eq!(found, expected, "{}", node.to_sexp());
                }
            }
        }
    }

    #[test]
    fn extreme_offsets_clamp_in_both_directions() {
        let text = Text::from("a\nbc\nd");
        let offset = Directive::Offset {
            capture: 0,
            start: (i64::MIN, i64::MIN),
            end: (i64::MAX, i64::MAX),
        };
        assert_eq!(offset.range(3..4, &text, &mut String::new()), 0..text.len());
    }
}
