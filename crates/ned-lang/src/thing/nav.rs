// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The navigation rules are derived from GNU Emacs's `treesit.el` (GPL-3.0-or-later).
//! Without an index, search leaf-first over named nodes forward and all nodes backward.

use ned_base::Pos;
use tree_sitter::{Node, TreeCursor};

use super::{Nav, Side, Tactic, Thing};
use crate::syntax::node::cursor_at;

#[derive(Clone, Copy)]
enum Target {
    Any,
    Thing(Thing),
}

impl<'t, 'a> Nav<'t, 'a> {
    pub(crate) fn node_text(&self, node: Node<'_>) -> String {
        let text = self.syntax().text();
        text.get_slice(node.byte_range())
            .map(|s| s.to_string())
            .unwrap_or_default()
    }

    pub fn is(&self, node: Node<'_>, thing: Thing) -> bool {
        self.tree()
            .and_then(|tree| tree.things.pred(thing))
            .is_some_and(|pred| pred.matches(node, &|n| self.node_text(n)))
    }

    pub fn has(&self, thing: Thing) -> bool {
        self.tree().is_some_and(|tree| tree.things.pred(thing).is_some())
    }

    /// Scans treat CRLF as one break, so a tree edge inside it snaps to the CR.
    pub fn start_of(&self, node: Node<'_>) -> Pos {
        self.syntax().chars().snap(node.start_byte())
    }

    /// A line comment can consume the CR but leave the LF. Its end snaps back to the CR.
    pub fn end_of(&self, node: Node<'_>) -> Pos {
        self.syntax().chars().snap(node.end_byte())
    }

    /// At CRLF, prefer the leaf at the LF if it covers the LF or ends there.
    pub(super) fn leaf_cursor(&self, root: Node<'t>, pos: Pos) -> TreeCursor<'t> {
        if self.syntax().chars().crlf_at(pos) {
            let at_lf = cursor_at(root, pos + 1, false);
            if at_lf.node().start_byte() <= pos + 1 {
                return at_lf;
            }
        }
        cursor_at(root, pos, false)
    }

    pub fn node_at(&self, pos: Pos) -> Option<Node<'t>> {
        self.tree().map(|tree| self.leaf_cursor(tree.root, pos).node())
    }

    /// The smallest `thing` enclosing `pos`: it starts at or before `pos`
    /// (strictly before if `strict`) and ends after it.
    pub fn thing_at(&self, pos: Pos, thing: Thing, strict: bool) -> Option<Node<'t>> {
        let tree = self.tree()?;
        tree.things.pred(thing)?;
        let mut cursor = self.leaf_cursor(tree.root, pos);
        loop {
            let node = cursor.node();
            let starts = if strict {
                self.start_of(node) < pos
            } else {
                self.start_of(node) <= pos
            };
            if starts && pos < self.end_of(node) && self.is(node, thing) {
                return Some(node);
            }
            if !cursor.goto_parent() {
                return None;
            }
        }
    }

    pub fn parent_until(&self, node: Node<'t>, thing: Thing) -> Option<Node<'t>> {
        std::iter::successors(node.parent(), Node::parent).find(|&n| self.is(n, thing))
    }

    /// The highest ancestor of `node`, including `node` itself, that is a `thing`.
    pub fn top_level(&self, node: Node<'t>, thing: Thing) -> Option<Node<'t>> {
        std::iter::successors(Some(node), Node::parent)
            .filter(|&n| self.is(n, thing))
            .last()
    }

    /// The previous `thing`: it ends at or before `pos`.
    pub fn thing_prev(&self, pos: Pos, thing: Thing) -> Option<Node<'t>> {
        match self.tree()?.index.and_then(|index| index.prev(self, pos, thing)) {
            Some(found) => found,
            None => self.thing_sibling(pos, thing, true),
        }
    }

    /// The next `thing`: it starts at or after `pos`.
    pub fn thing_next(&self, pos: Pos, thing: Thing) -> Option<Node<'t>> {
        match self.tree()?.index.and_then(|index| index.next(self, pos, thing)) {
            Some(found) => found,
            None => self.thing_sibling(pos, thing, false),
        }
    }

    pub(super) fn thing_sibling(&self, pos: Pos, thing: Thing, prev: bool) -> Option<Node<'t>> {
        let tree = self.tree()?;
        tree.things.pred(thing)?;
        let on_side = |n: Node<'_>| {
            if prev {
                self.end_of(n) <= pos
            } else {
                self.start_of(n) >= pos
            }
        };
        let mut cursor = self.leaf_cursor(tree.root, pos);
        while !on_side(cursor.node()) {
            if !self.search_forward_goto(&mut cursor, prev, prev, true) {
                return None;
            }
        }
        while on_side(cursor.node()) {
            let found = self.highest(&cursor, |n| self.is(n, thing) && on_side(n));
            if found.is_some() {
                return found;
            }
            if !self.search_forward(&mut cursor, Target::Thing(thing), prev, prev) {
                return None;
            }
        }
        None
    }

    fn highest(&self, cursor: &TreeCursor<'t>, accept: impl Fn(Node<'t>) -> bool) -> Option<Node<'t>> {
        let mut climb = cursor.clone();
        let mut found = None;
        loop {
            let node = climb.node();
            if accept(node) {
                found = Some(node);
            }
            if !climb.goto_parent() {
                return found;
            }
        }
    }

    /// Skip the starting node and its subtree, visiting named nodes only unless `all`.
    fn search_forward(&self, cursor: &mut TreeCursor<'t>, target: Target, backward: bool, all: bool) -> bool {
        let named = !all;
        let matches = |node: Node<'t>| {
            (!named || node.is_named())
                && match target {
                    Target::Any => true,
                    Target::Thing(thing) => self.is(node, thing),
                }
        };
        let mut initial = true;
        loop {
            if !initial && matches(cursor.node()) {
                return true;
            }
            initial = false;
            while !step_sibling(cursor, !backward, named) {
                if !cursor.goto_parent() {
                    return false;
                }
                if matches(cursor.node()) {
                    return true;
                }
            }
            while if backward {
                cursor.goto_last_child()
            } else {
                cursor.goto_first_child()
            } {}
        }
    }

    pub(super) fn search_forward_goto(
        &self,
        cursor: &mut TreeCursor<'t>,
        start: bool,
        backward: bool,
        all: bool,
    ) -> bool {
        let edge = |node: Node<'_>| if start { node.start_byte() } else { node.end_byte() };
        let from = edge(cursor.node());
        loop {
            if !self.search_forward(cursor, Target::Any, backward, all) {
                return false;
            }
            let at = edge(cursor.node());
            if if backward { at < from } else { at > from } {
                return true;
            }
        }
    }

    pub fn navigate_thing(
        &self,
        pos: Pos,
        arg: i64,
        side: Side,
        thing: Thing,
        tactic: Tactic,
    ) -> Option<Pos> {
        self.navigate(pos, arg, side, thing, tactic, false)
    }

    fn navigate(
        &self,
        mut pos: Pos,
        arg: i64,
        side: Side,
        thing: Thing,
        tactic: Tactic,
        recursing: bool,
    ) -> Option<Pos> {
        let edge = |node: Node<'_>| match side {
            Side::Beg => self.start_of(node),
            Side::End => self.end_of(node),
        };
        for _ in 0..arg.unsigned_abs() {
            let mut parent = self.thing_at(pos, thing, true);
            // Only restricted motion needs both neighbours to decide whether to use the parent.
            let to_parent = matches!(tactic, Tactic::TopLevel | Tactic::ParentFirst) && parent.is_some();
            let restricted = tactic == Tactic::Restricted;
            let neighbour = |prev: bool| {
                let found = if prev {
                    self.thing_prev(pos, thing)
                } else {
                    self.thing_next(pos, thing)
                };
                found.filter(|&n| parent.is_none_or(|p| enclosed(n, p)))
            };
            let prev = (!to_parent && (arg < 0 || restricted))
                .then(|| neighbour(true))
                .flatten();
            let next = (!to_parent && (arg > 0 || restricted))
                .then(|| neighbour(false))
                .flatten();
            if tactic == Tactic::TopLevel && parent.is_some() {
                parent = parent.and_then(|p| self.top_level(p, thing));
            }
            pos = if tactic == Tactic::Restricted {
                let target = match (prev, next) {
                    (None, None) => parent,
                    _ if arg > 0 => next,
                    _ => prev,
                };
                edge(target?)
            } else if arg > 0 {
                // Already at the beginning of the next thing (or inside a parent): step past it first.
                let step_out = side == Side::Beg
                    && match next {
                        Some(next) => !recursing && pos == edge(next),
                        None => parent.is_some(),
                    };
                let target = next.or(parent)?;
                if step_out {
                    self.navigate(self.end_of(target), 1, Side::Beg, thing, tactic, true)?
                } else {
                    edge(target)
                }
            } else {
                let step_out = side == Side::End
                    && match prev {
                        Some(prev) => !recursing && pos == edge(prev),
                        None => parent.is_some(),
                    };
                let target = prev.or(parent)?;
                if step_out {
                    self.navigate(self.start_of(target), -1, Side::End, thing, tactic, true)?
                } else {
                    edge(target)
                }
            };
        }
        Some(pos)
    }
}

fn step_sibling(cursor: &mut TreeCursor<'_>, forward: bool, named: bool) -> bool {
    loop {
        let moved = if forward {
            cursor.goto_next_sibling()
        } else {
            cursor.goto_previous_sibling()
        };
        if !moved {
            return false;
        }
        if !named || cursor.node().is_named() {
            return true;
        }
    }
}

pub(crate) fn enclosed(inner: Node<'_>, outer: Node<'_>) -> bool {
    outer.start_byte() <= inner.start_byte() && inner.end_byte() <= outer.end_byte()
}
