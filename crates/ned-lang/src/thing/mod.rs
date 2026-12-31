// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Tree-sitter structural motion. Group and definition motions use the syntax tree.
//! Expression motion, selection and killing use the syntax table.
//! [`Nav::forward_sexp`] also exposes language-aware expression motion.

pub mod defun;
pub mod index;
pub mod lang;
pub mod nav;
pub mod pred;
pub mod sexp;
pub mod updown;

use ned_base::{ErrorKind, Kinded, Pos};
use thiserror::Error;
use tree_sitter::{Language, Node};

use crate::syntax::{IndentWidths, ScanError, Syntax};
pub use index::ThingIndex;
pub use pred::{Check, CompiledPred, NodePred, PredError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SexpMotion {
    Syntax,
    /// Inside strings and comments, `.` is punctuation except when moving out of a list.
    Json,
    Things,
    /// Over `list` things, and atoms by the syntax table.
    Lists,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ListMotion {
    /// Moving out steps over sexps in JSON and when expression motion uses the tree.
    Syntax,
    /// Over `list` things, with the syntax table's answer when it lies inside them.
    Things,
    /// Move up over `sexp` things and down into `list` things without the syntax table.
    PythonBlocks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tactic {
    /// Siblings first, then out to the parent.
    Nested,
    TopLevel,
    /// Only within the enclosing thing.
    Restricted,
    ParentFirst,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Beg,
    End,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefunSpec {
    pub pred: NodePred,
    pub tactic: Tactic,
    pub skip_semicolon: bool,
    /// Run tree motion directly. Otherwise definition starts snap to the line start.
    pub remapped: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Things {
    pub sexp: Option<NodePred>,
    pub list: Option<NodePred>,
    /// Text inside code (comments, strings), where sexps fall back to the syntax table.
    pub text: Option<NodePred>,
    /// Nodes where list-based expression motion takes the syntax table's answer.
    pub sexp_default: Option<NodePred>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Structure {
    pub sexp: SexpMotion,
    pub lists: ListMotion,
    pub things: Things,
    pub defun: Option<DefunSpec>,
}

impl Structure {
    pub fn syntax_only() -> Self {
        Self {
            sexp: SexpMotion::Syntax,
            lists: ListMotion::Syntax,
            things: Things::default(),
            defun: None,
        }
    }

    /// Compile once per grammar (O(kinds × patterns)).
    pub fn compile(&self, language: &Language) -> Result<CompiledStructure, PredError> {
        let compile = |pred: Option<&NodePred>| pred.map(|p| CompiledPred::new(p, language)).transpose();
        Ok(CompiledStructure {
            preds: [
                compile(self.things.sexp.as_ref())?,
                compile(self.things.list.as_ref())?,
                compile(self.things.text.as_ref())?,
                compile(self.things.sexp_default.as_ref())?,
                compile(self.defun.as_ref().map(|d| &d.pred))?,
            ],
            sexps_searched: self.sexp == SexpMotion::Things || self.lists == ListMotion::PythonBlocks,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Thing {
    Sexp,
    List,
    Text,
    SexpDefault,
    Defun,
}

impl Thing {
    fn index(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Debug)]
pub struct CompiledStructure {
    preds: [Option<CompiledPred>; 5],
    sexps_searched: bool,
}

impl CompiledStructure {
    pub fn pred(&self, thing: Thing) -> Option<&CompiledPred> {
        self.preds[thing.index()].as_ref()
    }

    /// Index only what motions search for. In C most nodes are sexps, but no motion searches for them.
    pub fn searched(&self, thing: Thing) -> bool {
        match thing {
            Thing::Sexp => self.sexps_searched,
            Thing::List | Thing::Defun => true,
            Thing::Text | Thing::SexpDefault => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum MoveError {
    #[error("{message}")]
    Scan {
        message: &'static str,
        start: Pos,
        end: Pos,
    },
    #[error("{0}")]
    User(&'static str),
}

impl Kinded for MoveError {
    fn kind(&self) -> ErrorKind {
        match self {
            MoveError::Scan { .. } => ErrorKind::InvalidArgument,
            MoveError::User(_) => ErrorKind::User,
        }
    }
}

impl From<ScanError> for MoveError {
    fn from(error: ScanError) -> Self {
        Self::Scan {
            message: error.message,
            start: error.last_good,
            end: error.at,
        }
    }
}

/// The index must come from this parse and the predicates from its grammar.
#[derive(Clone, Copy)]
pub struct TreeView<'a> {
    pub root: Node<'a>,
    pub things: &'a CompiledStructure,
    pub index: Option<&'a ThingIndex>,
}

/// Without a tree, group and expression motions use the syntax table even while parsing.
pub struct Nav<'t, 'a> {
    syntax: &'t Syntax<'a>,
    structure: &'t Structure,
    widths: IndentWidths,
    tree: Option<TreeView<'t>>,
    no_tree_for_good: bool,
}

impl<'t, 'a> Nav<'t, 'a> {
    pub fn new(
        syntax: &'t Syntax<'a>,
        structure: &'t Structure,
        widths: IndentWidths,
        tree: Option<TreeView<'t>>,
    ) -> Self {
        Self {
            syntax,
            structure,
            widths,
            tree,
            no_tree_for_good: false,
        }
    }

    /// A missing tree normally means parsing is in progress and definition motion stays put.
    /// Set this when no tree will come so motion can use column-zero openers.
    #[must_use]
    pub fn without_tree_for_good(mut self, for_good: bool) -> Self {
        self.no_tree_for_good = for_good;
        self
    }

    fn tree_to_come(&self) -> bool {
        !(self.no_tree_for_good && self.tree.is_none())
    }

    fn tree_defuns(&self) -> bool {
        self.structure.defun.as_ref().is_some_and(|defun| defun.remapped) && self.tree_to_come()
    }

    pub fn syntax(&self) -> &'t Syntax<'a> {
        self.syntax
    }

    pub fn structure(&self) -> &'t Structure {
        self.structure
    }

    pub fn widths(&self) -> IndentWidths {
        self.widths
    }

    pub fn tree(&self) -> Option<TreeView<'t>> {
        self.tree
    }
}
