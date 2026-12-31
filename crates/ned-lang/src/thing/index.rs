// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The index must match the leaf-first search in `Nav::thing_sibling`. The first
//! enclosing thing limits the search in either direction.
//! Break ties in favour of the outermost match to reproduce the climb from the leaf.

use ned_base::Pos;
use tree_sitter::{Node, TreeCursor};

use super::{CompiledStructure, Nav, Thing};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    start: usize,
    end: usize,
}

#[derive(Clone, Debug, Default)]
struct Sorted {
    /// Named things by start, the outermost first among equal starts: for the next thing.
    by_start: Vec<Span>,
    /// All things by end, the outermost last among equal ends: for the previous thing.
    by_end: Vec<Span>,
}

const INDEXED: [Thing; 3] = [Thing::Sexp, Thing::List, Thing::Defun];

#[derive(Clone, Debug, Default)]
pub struct ThingIndex {
    things: [Option<Sorted>; 5],
}

impl ThingIndex {
    pub fn build(root: Node<'_>, structure: &CompiledStructure, text: &ned_text::Text) -> Self {
        let source = |node: Node<'_>| {
            text.get_slice(node.byte_range())
                .map(|s| s.to_string())
                .unwrap_or_default()
        };
        let mut things: [Option<Sorted>; 5] = Default::default();
        for thing in INDEXED {
            if structure.pred(thing).is_some() && structure.searched(thing) {
                things[thing as usize] = Some(Sorted::default());
            }
        }
        let mut cursor = root.walk();
        visit_all(&mut cursor, |node| {
            for thing in INDEXED {
                let (Some(sorted), Some(pred)) = (things[thing as usize].as_mut(), structure.pred(thing))
                else {
                    continue;
                };
                if !pred.accepts_kind(node.kind_id()) || !pred.matches(node, &source) {
                    continue;
                }
                let span = Span {
                    start: node.start_byte(),
                    end: node.end_byte(),
                };
                if node.is_named() {
                    sorted.by_start.push(span);
                }
                sorted.by_end.push(span);
            }
        });
        for sorted in things.iter_mut().flatten() {
            sorted
                .by_start
                .sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
            sorted
                .by_end
                .sort_by(|a, b| a.end.cmp(&b.end).then(b.start.cmp(&a.start)));
        }
        Self { things }
    }

    pub fn len(&self, thing: Thing) -> usize {
        self.things[thing as usize].as_ref().map_or(0, |s| s.by_end.len())
    }

    /// Outer `None` means `thing` is not indexed.
    pub(super) fn next<'t>(&self, nav: &Nav<'t, '_>, pos: Pos, thing: Thing) -> Option<Option<Node<'t>>> {
        let sorted = self.things[thing as usize].as_ref()?;
        Some(nav.indexed_sibling(pos, thing, false, |leaf, around| {
            let from = leaf.end_byte();
            let i = sorted.by_start.partition_point(|s| s.start < from);
            let span = sorted.by_start.get(i)?;
            around.is_none_or(|a| span.end <= a.end_byte()).then_some(*span)
        }))
    }

    /// Outer `None` means `thing` is not indexed.
    pub(super) fn prev<'t>(&self, nav: &Nav<'t, '_>, pos: Pos, thing: Thing) -> Option<Option<Node<'t>>> {
        let sorted = self.things[thing as usize].as_ref()?;
        Some(nav.indexed_sibling(pos, thing, true, |leaf, around| {
            let to = leaf.start_byte();
            let i = sorted.by_end.partition_point(|s| s.end <= to);
            let span = sorted.by_end.get(i.checked_sub(1)?)?;
            around
                .is_none_or(|a| span.start >= a.start_byte())
                .then_some(*span)
        }))
    }
}

fn visit_all<'t>(cursor: &mut TreeCursor<'t>, mut f: impl FnMut(Node<'t>)) {
    loop {
        f(cursor.node());
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

impl<'t, 'a> Nav<'t, 'a> {
    fn indexed_sibling(
        &self,
        pos: Pos,
        thing: Thing,
        prev: bool,
        search: impl Fn(Node<'t>, Option<Node<'t>>) -> Option<Span>,
    ) -> Option<Node<'t>> {
        let tree = self.tree()?;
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
        let leaf = cursor.node();
        // A search past the leaf would miss a matching ancestor on this side of point.
        let mut highest = None;
        let mut around = None;
        let mut climb = cursor.clone();
        loop {
            let node = climb.node();
            if self.is(node, thing) {
                if on_side(node) {
                    highest = Some(node);
                } else if around.is_none() && (prev || node.is_named()) {
                    around = Some(node);
                }
            }
            if !climb.goto_parent() {
                break;
            }
        }
        if highest.is_some() {
            return highest;
        }
        // The thing found is the outermost of its range: its ancestors on this side would have
        // contained the leaf.
        self.thing_with_span(tree.root, search(leaf, around)?, thing)
    }

    fn thing_with_span(&self, root: Node<'t>, span: Span, thing: Thing) -> Option<Node<'t>> {
        let deepest = root.descendant_for_byte_range(span.start, span.end)?;
        std::iter::successors(Some(deepest), Node::parent)
            .take_while(|n| n.start_byte() == span.start && n.end_byte() == span.end)
            .filter(|&n| self.is(n, thing))
            .last()
    }
}
