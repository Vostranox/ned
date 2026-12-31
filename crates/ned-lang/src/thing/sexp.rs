// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Mode-aware expression motion can use the syntax table, the tree, or the tree for
//! groups and the syntax table for atoms. The expression commands always use the syntax table.

use ned_base::Pos;
use tree_sitter::Node;

use super::{MoveError, Nav, SexpMotion, Side, Tactic, Thing};
use crate::syntax::node::last_child;
use crate::syntax::{PpssCache, Syntax};

impl<'t, 'a> Nav<'t, 'a> {
    pub fn forward_sexp(&self, pos: Pos, count: i64) -> Result<Pos, MoveError> {
        match self.structure().sexp {
            SexpMotion::Things if self.has(Thing::Sexp) => self.forward_sexp_things(pos, count),
            SexpMotion::Lists if self.has(Thing::List) => self.forward_sexp_lists(pos, count),
            SexpMotion::Json => self.json_forward_sexp(pos, count),
            _ => Ok(self.syntax().forward_sexp(pos, count)?),
        }
    }

    fn json_forward_sexp(&self, mut pos: Pos, count: i64) -> Result<Pos, MoveError> {
        let syntax = self.syntax();
        let step = count.signum();
        for _ in 0..count.unsigned_abs() {
            pos = if syntax.ppss(pos).comment_or_string_start.is_some() {
                // A scan by another table needs no parse states: a cache of its own stays empty.
                let cache = PpssCache::new();
                let string_def = crate::syntax::lang::json_string();
                Syntax::new(syntax.text(), string_def, syntax.overrides(), &cache)
                    .narrowed(syntax.begin()..syntax.end())
                    .forward_sexp(pos, step)?
            } else {
                syntax.forward_sexp(pos, step)?
            };
        }
        Ok(pos)
    }

    fn forward_sexp_things(&self, pos: Pos, count: i64) -> Result<Pos, MoveError> {
        if let Some(node) = self.node_at(pos)
            && self.start_of(node) < pos
            && pos < self.end_of(node)
            && self.is(node, Thing::Text)
        {
            return Ok(self.syntax().forward_sexp(pos, count)?);
        }
        let side = if count > 0 { Side::End } else { Side::Beg };
        if let Some(to) = self.navigate_thing(pos, count, side, Thing::Sexp, Tactic::Restricted) {
            return Ok(to);
        }
        self.scan_error(pos, Thing::Sexp, count)?;
        Ok(pos)
    }

    fn forward_sexp_lists(&self, mut pos: Pos, count: i64) -> Result<Pos, MoveError> {
        let step = count.signum();
        for _ in 0..count.unsigned_abs() {
            let default = self.syntax().forward_sexp(pos, step).ok();
            let parent = self.thing_at(pos, Thing::List, true);
            let sibling = if step > 0 {
                self.thing_next(pos, Thing::List)
            } else {
                self.thing_prev(pos, Thing::List)
            }
            .filter(|&s| parent.is_none_or(|p| super::nav::enclosed(s, p)));
            let at = if step > 0 { pos } else { self.syntax().prev(pos) };
            let at_default = self.node_at(at).is_some_and(|n| self.is(n, Thing::SexpDefault));
            if let Some(to) = default.filter(|_| at_default) {
                pos = to;
            } else if let Some(to) = default.filter(|&to| {
                let before_sibling = sibling.is_none_or(|s| {
                    if step > 0 {
                        to <= self.start_of(s)
                    } else {
                        to >= self.end_of(s)
                    }
                });
                let inside_parent = parent.is_none_or(|p| {
                    if step > 0 {
                        to < self.end_of(p)
                    } else {
                        to > self.start_of(p)
                    }
                });
                before_sibling && inside_parent
            }) {
                pos = to;
            } else if let Some(sibling) = sibling {
                pos = if step > 0 {
                    self.end_of(sibling)
                } else {
                    self.start_of(sibling)
                };
            } else {
                self.scan_error(pos, Thing::List, step)?;
            }
        }
        Ok(pos)
    }

    /// At the enclosing thing's limit, report the range of its edge child.
    pub(super) fn scan_error(&self, pos: Pos, thing: Thing, count: i64) -> Result<(), MoveError> {
        let Some(parent) = self.thing_at(pos, thing, true) else {
            return Ok(());
        };
        let boundary: Option<Node<'_>> = if count > 0 {
            last_child(parent, false)
        } else {
            parent.child(0)
        };
        match boundary {
            Some(child) => Err(MoveError::Scan {
                message: no_more(thing),
                start: self.start_of(child),
                end: self.end_of(child),
            }),
            None => Ok(()),
        }
    }
}

fn no_more(thing: Thing) -> &'static str {
    match thing {
        Thing::Sexp => "No more sexp to move across",
        Thing::List => "No more list to move across",
        Thing::Text => "No more text to move across",
        Thing::SexpDefault => "No more sexp-default to move across",
        Thing::Defun => "No more defun to move across",
    }
}
