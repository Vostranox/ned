// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep the descent path in a `TreeCursor` for cheap climbs. Each `Node::parent`
//! lookup otherwise descends from the root again.

use ned_base::Pos;
use tree_sitter::{Node, TreeCursor};

/// Find the first eligible child ending after `pos`, leaving the cursor in place
/// on failure. `goto_first_child_for_byte` can miss a child, hence the fallback.
pub fn goto_first_child_for_pos(cursor: &mut TreeCursor<'_>, pos: Pos, named: bool) -> bool {
    // No child ends after its parent. At the end of the text this avoids a fallback walk over
    // every top-level node.
    if cursor.node().end_byte() <= pos {
        return false;
    }
    if cursor.goto_first_child_for_byte(pos).is_none() && !cursor.goto_first_child() {
        return false;
    }
    loop {
        let node = cursor.node();
        if node.end_byte() > pos && (!named || node.is_named()) {
            return true;
        }
        if !cursor.goto_next_sibling() {
            cursor.goto_parent();
            return false;
        }
    }
}

fn goto_last_child(cursor: &mut TreeCursor<'_>, named: bool) -> bool {
    if !cursor.goto_last_child() {
        return false;
    }
    while named && !cursor.node().is_named() {
        if !cursor.goto_previous_sibling() {
            cursor.goto_parent();
            return false;
        }
    }
    true
}

pub fn first_child_for_pos<'t>(node: Node<'t>, pos: Pos, named: bool) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    goto_first_child_for_pos(&mut cursor, pos, named).then(|| cursor.node())
}

/// Prefer a leaf covering `pos`, then one ending there, then the next leaf.
/// At EOF use the last leaf. With `named`, anonymous punctuation selects
/// its enclosing named node.
pub fn cursor_at<'t>(root: Node<'t>, pos: Pos, named: bool) -> TreeCursor<'t> {
    let mut cursor = root.walk();
    while goto_first_child_for_pos(&mut cursor, pos, named) {
        if named && anonymous_before_covers(cursor.node(), pos) {
            cursor.goto_parent();
            break;
        }
    }
    if cursor.depth() == 0 {
        while goto_last_child(&mut cursor, named) {}
        return cursor;
    }
    if cursor.node().start_byte() <= pos {
        return cursor;
    }
    let mut before = root.walk();
    let just_before = pos.saturating_sub(1);
    while goto_first_child_for_pos(&mut before, just_before, named) {}
    if before.node().end_byte() == pos {
        before
    } else {
        cursor
    }
}

fn anonymous_before_covers(node: Node<'_>, pos: Pos) -> bool {
    let mut sibling = node.prev_sibling();
    while let Some(s) = sibling.filter(|s| s.end_byte() > pos) {
        if s.start_byte() <= pos && !s.is_named() {
            return true;
        }
        sibling = s.prev_sibling();
    }
    false
}

pub fn node_at(root: Node<'_>, pos: Pos, named: bool) -> Node<'_> {
    cursor_at(root, pos, named).node()
}

/// The largest non-root node starting at `pos`, with its parent, or `None` when the leaf at `pos` starts
/// elsewhere.
pub fn largest_node_at(root: Node<'_>, pos: Pos) -> Option<(Node<'_>, Node<'_>)> {
    let mut cursor = cursor_at(root, pos, false);
    let mut largest = None;
    while cursor.depth() > 0 && cursor.node().start_byte() == pos {
        largest = Some(cursor.node());
        cursor.goto_parent();
    }
    // The climb leaves the cursor on the parent, saving another descent from the root.
    largest.map(|node| (node, cursor.node()))
}

/// The smallest node covering `start..end`, or `root` if none does.
pub fn node_on(root: Node<'_>, start: Pos, end: Pos) -> Node<'_> {
    root.descendant_for_byte_range(start, end).unwrap_or(root)
}

pub fn field_name<'t>(node: Node<'t>) -> Option<&'t str> {
    let parent = node.parent()?;
    let mut cursor = parent.walk();
    if !cursor.goto_first_child() {
        return None;
    }
    loop {
        if cursor.node() == node {
            return cursor.field_name();
        }
        if !cursor.goto_next_sibling() {
            return None;
        }
    }
}

pub fn child_index(node: Node<'_>) -> usize {
    std::iter::successors(node.prev_sibling(), Node::prev_sibling).count()
}

pub fn last_child(node: Node<'_>, named: bool) -> Option<Node<'_>> {
    if named {
        node.named_child(node.named_child_count().checked_sub(1)?.try_into().ok()?)
    } else {
        node.child(node.child_count().checked_sub(1)?)
    }
}
