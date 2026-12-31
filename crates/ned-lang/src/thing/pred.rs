// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Thing predicates determine which nodes count as sexps, lists or defuns. They compile to node-kind
//! bitsets for each grammar.
//! A type pattern is an unanchored, case-sensitive regex search on the node type.

use ned_base::{ErrorKind, Kinded};
use regex::Regex;
use thiserror::Error;
use tree_sitter::{Language, Node};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodePred {
    Types(Vec<String>),
    Regex(String),
    /// The type contains any of these characters.
    Contains(String),
    Named,
    Anonymous,
    Not(Box<NodePred>),
    Or(Vec<NodePred>),
    And(Vec<NodePred>),
    RegexWith(String, Check),
    Check(Check),
}

impl NodePred {
    pub fn types(types: &[&str]) -> Self {
        Self::Types(types.iter().map(|&t| t.to_owned()).collect())
    }

    pub fn regex(pattern: &str) -> Self {
        Self::Regex(pattern.to_owned())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Check {
    /// The C grammar parses a `DEFUN` macro call and its body as sibling statements.
    CDefunValid,
    /// GLSL interface blocks are declarations with a body, e.g. `uniform Name { … };`.
    GlslDefunValid,
    GoSwitchChild,
    ShaderDefunValid,
    /// Match `${` or `$(` in the type pattern. This check only tests the parent.
    BashExpansionStart,
}

impl Check {
    fn holds(self, node: Node<'_>, source: &dyn Fn(Node<'_>) -> String) -> bool {
        match self {
            Self::CDefunValid => c_defun_valid(node, source),
            Self::GlslDefunValid => {
                if node.kind() == "declaration" {
                    let mut cursor = node.walk();
                    let has_body = node
                        .children(&mut cursor)
                        .any(|c| c.kind() == "field_declaration_list");
                    has_body && c_defun_valid(node, source)
                } else {
                    c_defun_valid(node, source)
                }
            }
            Self::GoSwitchChild => node
                .parent()
                .is_some_and(|p| p.kind() == "expression_switch_statement"),
            Self::ShaderDefunValid => shader_defun_valid(node),
            Self::BashExpansionStart => node
                .parent()
                .is_some_and(|p| matches!(p.kind(), "expansion" | "command_substitution")),
        }
    }
}

fn c_defun_valid(node: Node<'_>, source: &dyn Fn(Node<'_>) -> String) -> bool {
    // The test uses substring matches, so `declaration_list` and `field_declaration` count as
    // `declaration`: a struct inside a namespace or a class is not top-level either.
    const NESTING: [&str; 6] = [
        "function_definition",
        "type_definition",
        "struct_specifier",
        "enum_specifier",
        "union_specifier",
        "declaration",
    ];
    let top_level = |n: Node<'_>| {
        std::iter::successors(n.parent(), Node::parent)
            .all(|p| !NESTING.iter().any(|kind| p.kind().contains(kind)))
    };
    match node.kind() {
        "expression_statement" => node
            .child(0)
            .and_then(|call| call.child(0))
            .and_then(|call| call.child_by_field_name("function"))
            .is_some_and(|function| source(function) == "DEFUN"),
        "compound_statement" => node
            .prev_sibling()
            .is_some_and(|p| p.kind() == "expression_statement" && c_defun_valid(p, source)),
        "struct_specifier" | "enum_specifier" | "union_specifier" => top_level(node),
        "declaration" => {
            node.child_by_field_name("declarator")
                .is_none_or(|d| d.kind() != "function_declarator")
                && top_level(node)
        }
        _ => true,
    }
}

fn shader_defun_valid(node: Node<'_>) -> bool {
    match node.kind() {
        "struct_specifier"
        | "class_specifier"
        | "union_specifier"
        | "enum_specifier"
        | "interface_specifier"
        | "extension_specifier" => node.child_by_field_name("body").is_some(),
        "declaration" => {
            node.child_by_field_name("declarator")
                .is_none_or(|d| d.kind() != "function_declarator")
                && node
                    .parent()
                    .is_some_and(|p| matches!(p.kind(), "translation_unit" | "declaration_list"))
        }
        _ => true,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PredError {
    #[error("invalid node type pattern {pattern:?}: {message}")]
    Pattern { pattern: String, message: String },
    #[error("a built-in check may only be a whole thing or pair with a type pattern")]
    NestedCheck,
}

impl Kinded for PredError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct KindSet {
    bits: Vec<u64>,
    /// tree-sitter's ERROR symbol, outside the grammar's kind numbering.
    error: bool,
}

const ERROR_KIND: u16 = u16::MAX;

impl KindSet {
    fn contains(&self, kind: u16) -> bool {
        if kind == ERROR_KIND {
            return self.error;
        }
        let i = usize::from(kind);
        self.bits
            .get(i / 64)
            .is_some_and(|word| word & (1 << (i % 64)) != 0)
    }

    fn from_fn(language: &Language, accepts: impl Fn(&str, bool) -> bool) -> Self {
        let count = language.node_kind_count();
        let mut bits = vec![0; count.div_ceil(64)];
        for id in 0..count {
            let Ok(kind) = u16::try_from(id) else { break };
            let Some(name) = language.node_kind_for_id(kind) else {
                continue;
            };
            if accepts(name, language.node_kind_is_named(kind)) {
                bits[id / 64] |= 1 << (id % 64);
            }
        }
        Self {
            bits,
            error: accepts("ERROR", true),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CompiledPred {
    kinds: KindSet,
    check: Option<Check>,
}

impl CompiledPred {
    /// Compile once per grammar so tree walks need only a bit lookup for the type test.
    pub fn new(pred: &NodePred, language: &Language) -> Result<Self, PredError> {
        let (test, check) = match pred {
            NodePred::RegexWith(pattern, check) => (KindTest::regex(pattern)?, Some(*check)),
            NodePred::Check(check) => (KindTest::new(&NodePred::Named.or_anonymous())?, Some(*check)),
            other => (KindTest::new(other)?, None),
        };
        Ok(Self {
            kinds: KindSet::from_fn(language, |name, named| test.accepts(name, named)),
            check,
        })
    }

    /// A check can walk ancestors or children or read node text.
    pub fn matches(&self, node: Node<'_>, source: &dyn Fn(Node<'_>) -> String) -> bool {
        self.kinds.contains(node.kind_id()) && self.check.is_none_or(|check| check.holds(node, source))
    }

    /// Whether nodes of kind `kind` can be things of this predicate (before any check).
    pub fn accepts_kind(&self, kind: u16) -> bool {
        self.kinds.contains(kind)
    }
}

impl NodePred {
    fn or_anonymous(self) -> Self {
        Self::Or(vec![self, Self::Anonymous])
    }
}

enum KindTest {
    Types(Vec<String>),
    Regex(Regex),
    Contains(Vec<char>),
    Named,
    Anonymous,
    Not(Box<KindTest>),
    Or(Vec<KindTest>),
    And(Vec<KindTest>),
}

impl KindTest {
    fn regex(pattern: &str) -> Result<Self, PredError> {
        let regex = Regex::new(pattern).map_err(|e| PredError::Pattern {
            pattern: pattern.to_owned(),
            message: e.to_string(),
        })?;
        Ok(Self::Regex(regex))
    }

    fn new(pred: &NodePred) -> Result<Self, PredError> {
        Ok(match pred {
            NodePred::Types(types) => Self::Types(types.clone()),
            NodePred::Regex(pattern) => Self::regex(pattern)?,
            NodePred::Contains(chars) => Self::Contains(chars.chars().collect()),
            NodePred::Named => Self::Named,
            NodePred::Anonymous => Self::Anonymous,
            NodePred::Not(inner) => Self::Not(Box::new(Self::new(inner)?)),
            NodePred::Or(all) => Self::Or(all.iter().map(Self::new).collect::<Result<_, _>>()?),
            NodePred::And(all) => Self::And(all.iter().map(Self::new).collect::<Result<_, _>>()?),
            NodePred::RegexWith(..) | NodePred::Check(_) => return Err(PredError::NestedCheck),
        })
    }

    fn accepts(&self, name: &str, named: bool) -> bool {
        match self {
            Self::Types(types) => types.iter().any(|t| t == name),
            Self::Regex(regex) => regex.is_match(name),
            Self::Contains(chars) => name.chars().any(|c| chars.contains(&c)),
            Self::Named => named,
            Self::Anonymous => !named,
            Self::Not(inner) => !inner.accepts(name, named),
            Self::Or(all) => all.iter().any(|t| t.accepts(name, named)),
            Self::And(all) => all.iter().all(|t| t.accepts(name, named)),
        }
    }
}
