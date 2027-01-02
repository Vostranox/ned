// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Structural selections and surround commands. Tree objects use `runtime/lua/ned/lang/match_objects.lua`.
//! Word and paragraph objects use character classes and blank lines regardless of mode.
//! Replacing or deleting surrounds requires a distinct pair at every cursor.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, Pos, Version, ViewId};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::prompt::buffer::in_secret;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::{SelCx, each::run_each_selecting, run_each};
use ned_core::syntax::barrier::await_fresh;
use ned_core::syntax::composed::Composed;
use ned_core::syntax::languages::languages;
use ned_core::syntax::matching::{self, MatchObjects, PAIRS, is_delimiter, pair_of};
use ned_core::syntax::state::{self, with_syntax};
use ned_lang::syntax::node::{cursor_at, first_child_for_pos, goto_first_child_for_pos, last_child};
use ned_lang::syntax::{Class, Syntax};
use ned_lang::thing::Nav;
use ned_lang::{Parsed, SyntaxTree};
use ned_text::{Selection, Text};
use regex::Regex;
use tree_sitter::Node;

use crate::insert::edit_error;
use crate::motion::text_of;
use crate::structure::{activate, primary_mark, remember_mark, wrap_rows};

const NO_OBJECT: &str = "No matching text object here";
const NO_DELIMITER: &str = "No matching delimiter here";
const NO_SURROUND: &str = "No matching surround here";
const NO_SURROUND_EVERY: &str = "No matching surround at every cursor";
const SHARED_SURROUND: &str = "Multiple cursors share the same surround";
const NO_LARGER: &str = "No larger matching scope here";
const NO_FUNCTION_AFTER: &str = "No function after point";
const BAD_COUNT: &str = "The match count must be positive";

const TREE_OBJECTS: &str = "ftacTex";

/// Anchor inside the node so switching from around to inside keeps the same object.
const ANCHORED: &str = "ftTx";

/// A separate memo key for `select.definition`, which includes attached comments that
/// `select.match_around` with `f` leaves out.
const FUNCTION_KEY: char = 'F';

const NO_GROWTH: &str = "wWpace";

fn prev_char(text: &Text, pos: Pos) -> Pos {
    if pos == 0 {
        0
    } else {
        text.floor_char_boundary(pos - 1)
    }
}

/// In a forward region the block cursor covers the character before point.
fn match_position(text: &Text, s: &Selection, active: bool) -> Pos {
    match s.mark {
        Some(mark) if active && s.head > mark => prev_char(text, s.head),
        _ => s.head,
    }
}

fn char_len(text: &Text, range: &Range<Pos>) -> usize {
    let rope = text.rope();
    rope.byte_to_char(range.end.min(text.len())) - rope.byte_to_char(range.start.min(text.len()))
}

fn char_at(text: &Text, pos: Pos) -> Option<char> {
    if pos >= text.len() {
        return None;
    }
    let rope = text.rope();
    rope.get_char(rope.byte_to_char(pos))
}

fn width_at(text: &Text, pos: Pos) -> usize {
    char_at(text, pos).map_or(1, char::len_utf8)
}

fn is_wordish(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// Around takes trailing spaces and tabs, falling back to leading ones.
pub fn word_bounds(syntax: &Syntax<'_>, long: bool, around: bool, pos: Pos) -> Option<Range<Pos>> {
    let c = syntax.char_at(pos)?;
    if syntax.class(pos) == Class::Whitespace {
        return None;
    }
    let class: fn(char) -> bool = if long {
        |c| !is_blank(c)
    } else if is_wordish(c) {
        is_wordish
    } else {
        |c| !is_wordish(c) && !is_blank(c)
    };
    let mut beg = skip_back(syntax, pos, class);
    let mut end = skip_forward(syntax, pos, class);
    if around {
        let spaced = skip_forward(syntax, end, |c| c == ' ' || c == '\t');
        if spaced > end {
            end = spaced;
        } else {
            beg = skip_back(syntax, beg, |c| c == ' ' || c == '\t');
        }
    }
    Some(beg..end)
}

fn skip_forward(syntax: &Syntax<'_>, mut pos: Pos, class: impl Fn(char) -> bool) -> Pos {
    while let Some(c) = syntax.char_at(pos) {
        if !class(c) {
            break;
        }
        pos = syntax.next(pos);
    }
    pos
}

fn skip_back(syntax: &Syntax<'_>, mut pos: Pos, class: impl Fn(char) -> bool) -> Pos {
    while pos > syntax.begin() {
        let before = syntax.prev(pos);
        if !syntax.char_at(before).is_some_and(&class) {
            break;
        }
        pos = before;
    }
    pos
}

pub(crate) fn blank_line(text: &Text, line: u32) -> bool {
    let range = text.line_range(line);
    text.slice(range)
        .chunks()
        .all(|chunk| chunk.bytes().all(|b| b == b' ' || b == b'\t'))
}

/// On a blank line, select the next paragraph or the last one at EOF.
pub fn paragraph_bounds(text: &Text, around: bool, count: usize, pos: Pos) -> Option<Range<Pos>> {
    let len = text.len();
    let lines = text.line_count();
    let start_of = |line: u32| -> Pos {
        if line >= lines {
            len
        } else {
            text.line_range(line).start
        }
    };
    let eob = |line: u32| start_of(line) >= len;
    let blank = |line: u32| eob(line) || blank_line(text, line);
    let mut line = text.line_of(pos);
    while !eob(line) && blank_line(text, line) {
        line += 1;
    }
    if eob(line) {
        let rope = text.rope();
        let mut back = len;
        while back > 0 && matches!(rope.byte(back - 1), b' ' | b'\t' | b'\r' | b'\n') {
            back -= 1;
        }
        line = text.line_of(back);
    }
    if blank(line) {
        return None;
    }
    while line > 0 && !blank_line(text, line - 1) {
        line -= 1;
    }
    let beg = start_of(line);
    let mut end = beg;
    for _ in 0..count {
        if eob(line) {
            end = len;
            break;
        }
        while !eob(line) && !blank_line(text, line) {
            line += 1;
        }
        end = start_of(line);
        while !eob(line) && blank_line(text, line) {
            line += 1;
        }
    }
    Some(beg..if around { start_of(line) } else { end })
}

/// `m` ranks all pair types together by character count. Unrecognized symbols pair with themselves.
pub fn pair_bounds(
    ed: &mut Editor,
    b: BufferId,
    object: char,
    count: usize,
    pos: Pos,
    enclose: Option<&Range<Pos>>,
) -> Option<Range<Pos>> {
    find_pair(ed, b, object, count, pos, enclose, NO_OBJECT).ok()
}

fn find_pair(
    ed: &mut Editor,
    b: BufferId,
    object: char,
    count: usize,
    pos: Pos,
    enclose: Option<&Range<Pos>>,
    missing: &'static str,
) -> Result<Range<Pos>, CmdError> {
    let pairs: Vec<(char, char)> = if object == 'm' {
        PAIRS.to_vec()
    } else {
        vec![pair_of(object)]
    };
    let mut bounds = Vec::new();
    let mut limited = false;
    for pair in pairs {
        let scan = matching::scan_pairs(ed, b, pair, pos, count, enclose);
        limited |= scan.limited;
        bounds.extend(scan.bounds);
    }
    if let Some(region) = enclose {
        bounds.retain(|r| r.start <= region.start && r.end >= region.end);
    }
    let text = ed.buffers.get(b).ok_or_else(|| CmdError::user(missing))?.text();
    bounds.sort_by_cached_key(|r| char_len(text, r));
    count
        .checked_sub(1)
        .and_then(|i| bounds.into_iter().nth(i))
        .ok_or_else(|| {
            if limited {
                CmdError::user(format!(
                    "No matching closing delimiter found within {} MiB",
                    matching::PAIR_SCAN_LIMIT >> 20
                ))
            } else {
                CmdError::user(missing)
            }
        })
}

enum TreeOutcome {
    /// The buffer has no parser: the syntax table's fallbacks apply.
    NoParser,
    Bounds(Option<Range<Pos>>),
}

#[derive(Default)]
struct TestRules {
    name: Option<Regex>,
    go_name: Option<Regex>,
    attribute: Option<Regex>,
}

type TestSources = [Arc<str>; 3];

thread_local! {
    /// Cache by pattern to avoid recompiling for every cursor and repeat.
    static COMPILED_TESTS: RefCell<Option<(TestSources, Rc<TestRules>)>> = const { RefCell::new(None) };
}

impl TestRules {
    fn of(objects: &MatchObjects, object: char) -> Rc<Self> {
        if object != 'T' {
            return Rc::new(Self::default());
        }
        let sources: TestSources = [
            Arc::clone(&objects.test_name),
            Arc::clone(&objects.go_test_name),
            Arc::clone(&objects.test_attribute),
        ];
        COMPILED_TESTS.with_borrow_mut(|compiled| {
            if let Some((cached, rules)) = compiled.as_ref()
                && *cached == sources
            {
                return Rc::clone(rules);
            }
            let rules = Rc::new(Self {
                name: Regex::new(&sources[0]).ok(),
                go_name: Regex::new(&sources[1]).ok(),
                attribute: Regex::new(&sources[2]).ok(),
            });
            *compiled = Some((sources, Rc::clone(&rules)));
            rules
        })
    }
}

struct TreeAt<'t> {
    root: Node<'t>,
    text: &'t Text,
    go: bool,
}

struct TreeLookup<'a, 't> {
    objects: &'a MatchObjects,
    tests: &'a TestRules,
    change: &'a Composed,
    tree: TreeAt<'t>,
}

/// Slang can parse an attributed return type as a complete statement, leaving
/// the declarator and body in a separate, untyped function definition.
fn split_slang_function(mut node: Node<'_>, pos: Pos) -> Option<(Node<'_>, Pos)> {
    // In whitespace between siblings, only the enclosing list covers the cursor.
    if matches!(
        node.kind(),
        "translation_unit" | "declaration_list" | "field_declaration_list"
    ) {
        node = first_child_for_pos(node, pos, false).filter(|n| n.start_byte() > pos)?;
    }
    let prefix = |n: &Node<'_>| {
        matches!(
            n.kind(),
            "hlsl_attribute"
                | "visibility_modifier"
                | "primitive_type"
                | "type_identifier"
                | "template_type"
                | "qualified_identifier"
                | "sized_type_specifier"
        )
    };
    while prefix(&node) {
        node = node.next_sibling()?;
    }
    if node.kind() != "function_definition" || node.child_by_field_name("type").is_some() {
        return None;
    }
    let mut first = node;
    while let Some(previous) = first.prev_sibling().filter(prefix) {
        first = previous;
    }
    (first != node && first.start_byte() <= pos).then_some((node, first.start_byte()))
}

impl<'t> TreeLookup<'_, 't> {
    /// Leave insertions at either edge outside the object. Only a range that started empty
    /// (a search position or an empty inner object) may stay empty.
    fn to_current(&self, range: Range<Pos>) -> Option<Range<Pos>> {
        let end = self.change.end_to_new(range.end);
        if range.is_empty() {
            return Some(end..end);
        }
        let start = self.change.to_new(range.start);
        (start < end).then_some(start..end)
    }

    fn is(&self, node: Node<'_>, types: &[Arc<str>]) -> bool {
        types.iter().any(|t| **t == *node.kind())
    }

    fn node_text(&self, node: Node<'_>) -> String {
        self.tree.text.slice(node.byte_range()).to_string()
    }

    fn enclosing(&self, pos: Pos) -> impl Iterator<Item = Node<'t>> {
        let mut cursor = cursor_at(self.tree.root, pos, false);
        std::iter::successors(Some(cursor.node()), move |_| {
            cursor.goto_parent().then(|| cursor.node())
        })
        .filter(move |n| n.start_byte() <= pos && pos < n.end_byte())
    }

    fn bounds(&self, object: char, around: bool, mut count: usize, pos: Pos) -> Option<Range<Pos>> {
        let lists = self.objects.lists_of(object);
        let slang = object == 'f' && self.tree.root.language().name() == Some("slang");
        for n in self.enclosing(pos) {
            if !lists.is_empty() {
                if self.is(n, lists) {
                    return self.list_bounds(n, object, around, count, pos);
                }
                continue;
            }
            let split = if slang { split_slang_function(n, pos) } else { None };
            let n = split.map_or(n, |(function, _)| function);
            if self.matches(n, object) {
                count -= 1;
                if count == 0 {
                    if around && let Some((_, start)) = split {
                        return Some(start..n.end_byte());
                    }
                    return self.object_bounds(n, object, around, pos);
                }
            }
        }
        None
    }

    fn first_from(&self, types: &[Arc<str>], from: Pos, accept: impl Fn(Pos) -> bool) -> Option<Pos> {
        let mut cursor = self.tree.root.walk();
        if !goto_first_child_for_pos(&mut cursor, from, false) {
            return None;
        }
        loop {
            let node = cursor.node();
            if node.end_byte() > from {
                let start = node.start_byte();
                if start >= from && self.is(node, types) && accept(start) {
                    return Some(start);
                }
                if cursor.goto_first_child() {
                    continue;
                }
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return None;
                }
            }
        }
    }

    fn attribute_at(&self, at: Pos) -> Option<Range<Pos>> {
        self.enclosing(at)
            .find(|n| self.is(*n, &self.objects.attributes))
            .map(|n| n.byte_range())
    }

    fn matches(&self, node: Node<'_>, object: char) -> bool {
        if object == 'T' {
            self.is_test(node)
        } else {
            self.is(node, self.objects.types_of(object))
        }
    }

    fn is_test(&self, node: Node<'_>) -> bool {
        if !self.is(node, self.objects.types_of('f')) {
            return false;
        }
        let rule = if self.tree.go {
            &self.tests.go_name
        } else {
            &self.tests.name
        };
        if let (Some(name), Some(rule)) = (node.child_by_field_name("name"), rule)
            && rule.is_match(&self.node_text(name))
        {
            return true;
        }
        let mut previous = node.prev_named_sibling();
        let mut found = false;
        while let Some(p) = previous {
            let attribute = self.is(p, &self.objects.attributes);
            if !attribute && !self.is(p, &self.objects.test_comments) {
                break;
            }
            if attribute
                && let Some(rule) = &self.tests.attribute
                && rule.is_match(&self.node_text(p))
            {
                found = true;
            }
            previous = p.prev_named_sibling();
        }
        found
    }

    /// Between entries, select the preceding one. An outer selection includes the following comma.
    fn list_bounds(
        &self,
        node: Node<'_>,
        object: char,
        around: bool,
        count: usize,
        pos: Pos,
    ) -> Option<Range<Pos>> {
        let comments = self.objects.types_of('c');
        let mut cursor = node.walk();
        let children: Vec<Node<'_>> = node
            .named_children(&mut cursor)
            .filter(|child| !self.is(*child, comments))
            .collect();
        let from = children
            .iter()
            .rposition(|child| child.start_byte() <= pos)
            .unwrap_or(0);
        let selected = &children[from..];
        let first = *selected.first()?;
        let last = *selected.get(count - 1)?;
        let (mut beg, mut end) = (first.start_byte(), last.end_byte());
        if object == 'e' && !around && *first.kind() == *self.objects.entry_pair && first.id() == last.id() {
            let part = first_child_for_pos(first, pos, true).or_else(|| last_child(first, true));
            if let Some(part) = part {
                (beg, end) = (part.start_byte(), part.end_byte());
            }
        }
        if around {
            let rope = self.tree.text.rope();
            let mut at = end;
            while at < node.end_byte() && matches!(rope.byte(at), b' ' | b'\t' | b'\n' | b'\r') {
                at += 1;
            }
            if at < self.tree.text.len() && rope.byte(at) == b',' {
                end = at + 1;
            }
        }
        Some(beg..end)
    }

    fn object_bounds(&self, node: Node<'_>, object: char, around: bool, pos: Pos) -> Option<Range<Pos>> {
        let comments = self.objects.types_of('c');
        if object == 'c' && around {
            let (mut beg, mut end) = (node.start_byte(), node.end_byte());
            let mut previous = node.prev_named_sibling();
            while let Some(p) = previous.filter(|p| self.is(*p, comments)) {
                beg = p.start_byte();
                previous = p.prev_named_sibling();
            }
            let mut next = node.next_named_sibling();
            while let Some(n) = next.filter(|n| self.is(*n, comments)) {
                end = n.end_byte();
                next = n.next_named_sibling();
            }
            return Some(beg..end);
        }
        if object == 'x' && !around {
            let opening = node.child(0)?;
            let closing = last_child(node, false)?;
            let starts = self.is(opening, &self.objects.start_tags);
            return (starts && *closing.kind() == *self.objects.end_tag)
                .then(|| opening.end_byte()..closing.start_byte());
        }
        if object == 't' && !around && *node.kind() == *self.objects.type_declaration {
            let spec = first_child_for_pos(node, pos, true)?;
            let ty = spec.child_by_field_name("type")?;
            return match ty.kind() {
                "struct_type" => ty.named_child(0).map(|fields| fields.byte_range()),
                "interface_type" => {
                    let first = ty.named_child(0)?;
                    let last = last_child(ty, true)?;
                    Some(first.start_byte()..last.end_byte())
                }
                _ => None,
            };
        }
        if "ftT".contains(object) && !around {
            return node
                .child_by_field_name(&*self.objects.body_field)
                .map(|body| body.byte_range());
        }
        let mut node = node;
        while let Some(parent) = node.parent().filter(|p| self.is(*p, &self.objects.decorated)) {
            node = parent;
        }
        let (mut beg, end) = (node.start_byte(), node.end_byte());
        if "fT".contains(object) {
            let mut previous = node.prev_named_sibling();
            while let Some(p) = previous {
                let attribute = self.is(p, &self.objects.attributes);
                if !(attribute || (object == 'T' && self.is(p, &self.objects.test_comments))) {
                    break;
                }
                beg = p.start_byte();
                previous = p.prev_named_sibling();
            }
        }
        Some(beg..end)
    }
}

fn tree_bounds(
    ed: &Editor,
    b: BufferId,
    objects: &MatchObjects,
    object: char,
    around: bool,
    count: usize,
    pos: Pos,
) -> TreeOutcome {
    on_trees(ed, b, objects, object, pos, |lookup, at| {
        lookup.bounds(object, around, count, at)
    })
}

fn tree_function_after(ed: &Editor, b: BufferId, objects: &MatchObjects, pos: Pos) -> TreeOutcome {
    on_trees(ed, b, objects, 'f', pos, |lookup, at| {
        let types = lookup.objects.types_of('f');
        // Inserted bytes can map back to the very node the search just passed.
        let start = lookup.first_from(types, at, |start| lookup.change.end_to_new(start) >= pos)?;
        Some(start..start)
    })
}

/// Search in parse coordinates, then map the result back to the current text.
fn on_trees(
    ed: &Editor,
    b: BufferId,
    objects: &MatchObjects,
    object: char,
    pos: Pos,
    find: impl Fn(&TreeLookup<'_, '_>, Pos) -> Option<Range<Pos>>,
) -> TreeOutcome {
    let Some(state) = state::state(ed, b) else {
        return TreeOutcome::NoParser;
    };
    let named = |names: &[Arc<str>]| names.iter().any(|n| **n == *state.def().name);
    if state.blocked().is_some() || named(&objects.no_parser) {
        return TreeOutcome::NoParser;
    }
    let layers = named(&objects.layer_hosts);
    let Some(whole) = state.whole() else {
        return TreeOutcome::Bounds(None);
    };
    let at = whole.change.backward(pos);
    let tests = TestRules::of(objects, object);
    let go = |tree: &SyntaxTree| {
        languages(ed)
            .get(tree.language())
            .is_some_and(|def| &*def.name == "go")
    };
    for tree in trees_at(&whole.parsed, at, layers) {
        let lookup = TreeLookup {
            objects,
            tests: &tests,
            change: &whole.change,
            tree: TreeAt {
                root: tree.root(),
                text: tree.text(),
                go: go(tree),
            },
        };
        if let Some(found) = find(&lookup, at) {
            return TreeOutcome::Bounds(lookup.to_current(found));
        }
    }
    TreeOutcome::Bounds(None)
}

/// Search injections deepest first, then the host.
fn trees_at(parsed: &Parsed, pos: Pos, layers: bool) -> Vec<&SyntaxTree> {
    let mut layers: Vec<_> = parsed
        .injections
        .layers()
        .iter()
        .filter(|layer| layers && layer.ranges().any(|r| r.start <= pos && pos < r.end))
        .collect();
    layers.sort_by_key(|layer| std::cmp::Reverse(layer.depth()));
    let mut trees: Vec<&SyntaxTree> = layers.into_iter().map(|layer| layer.tree()).collect();
    trees.push(&parsed.tree);
    trees
}

/// To find the definition around `orig`, move to its end and back to its start.
/// If that start lies after `orig`, try moving to the start first and then to the end.
fn definition_around(nav: &Nav<'_, '_>, orig: Pos) -> Option<Range<Pos>> {
    let end = nav.end_of_defun(orig, 1).ok()?;
    let beg = nav.beginning_of_defun(end, 1);
    if beg <= orig {
        let real_end = nav.end_of_defun(beg, 1).ok()?;
        return (orig <= real_end && beg < real_end).then_some(beg..real_end);
    }
    let start = nav.beginning_of_defun(orig, 1);
    let end = nav.end_of_defun(start, 1).ok()?;
    let real_beg = nav.beginning_of_defun(end, 1);
    (real_beg <= orig && orig <= end && real_beg < end).then_some(real_beg..end)
}

/// Without a parser, an inner definition includes the braces around its body.
fn definition_bounds(syntax: &Syntax<'_>, around: bool, pos: Pos) -> Option<Range<Pos>> {
    let structure = ned_lang::thing::Structure::syntax_only();
    let widths = ned_lang::indent::IndentSpec::plain().widths();
    let nav = Nav::new(syntax, &structure, widths, None);
    let bounds = definition_around(&nav, pos)?;
    let beg = skip_forward(syntax, bounds.start, |c| matches!(c, ' ' | '\t' | '\r' | '\n'));
    let end = skip_back(syntax, bounds.end, |c| matches!(c, ' ' | '\t' | '\r' | '\n'));
    if !(beg <= pos && pos < end) {
        return None;
    }
    if around {
        return Some(beg..end);
    }
    if syntax.char_at(syntax.prev(end)) != Some('}') {
        return None;
    }
    let open = syntax.forward_sexp(end, -1).ok()?;
    (syntax.char_at(open) == Some('{')).then_some(open..end)
}

/// Look ahead two characters to catch a comment opener at `pos`.
fn comment_bounds(syntax: &Syntax<'_>, around: bool, pos: Pos) -> Option<Range<Pos>> {
    let state = syntax.ppss(pos);
    let state = if state.comment.is_some() {
        state
    } else {
        syntax.ppss(syntax.next(syntax.next(pos)).min(syntax.end()))
    };
    state.comment?;
    let mut beg = state.comment_or_string_start.filter(|beg| *beg <= pos)?;
    let (mut end, _) = syntax.forward_comment(beg, 1);
    if around {
        loop {
            let (next, found) = syntax.forward_comment(end, 1);
            if !found || next <= end {
                break;
            }
            end = next;
        }
        loop {
            let (previous, found) = syntax.forward_comment(beg, -1);
            if !found || previous >= beg {
                break;
            }
            beg = previous;
        }
    }
    Some(beg..end)
}

fn names_object(object: char) -> bool {
    matches!(object, 'w' | 'W' | 'p' | 'm')
        || TREE_OBJECTS.contains(object)
        || !(object.is_alphanumeric() || object.is_whitespace())
}

pub fn object_bounds(
    ed: &mut Editor,
    b: BufferId,
    objects: &MatchObjects,
    object: char,
    around: bool,
    count: usize,
    pos: Pos,
) -> Result<Option<Range<Pos>>, CmdError> {
    if count == 0 {
        return Err(CmdError::user(BAD_COUNT));
    }
    match object {
        'w' | 'W' => {
            Ok(with_syntax(ed, b, |syntax, _| word_bounds(syntax, object == 'W', around, pos)).flatten())
        }
        'p' => Ok(ed
            .buffers
            .get(b)
            .and_then(|buffer| paragraph_bounds(buffer.text(), around, count, pos))),
        _ if TREE_OBJECTS.contains(object) => {
            Ok(match tree_bounds(ed, b, objects, object, around, count, pos) {
                TreeOutcome::Bounds(found) => found,
                TreeOutcome::NoParser => with_syntax(ed, b, |syntax, _| match object {
                    'f' => definition_bounds(syntax, around, pos),
                    'c' => comment_bounds(syntax, around, pos),
                    _ => None,
                })
                .flatten(),
            })
        }
        _ => {
            if !names_object(object) {
                return Err(CmdError::user(format!("Unknown text object: {object}")));
            }
            let Some(found) = pair_bounds(ed, b, object, count, pos, None) else {
                return Ok(None);
            };
            if around {
                return Ok(Some(found));
            }
            let text = ed
                .buffers
                .get(b)
                .map(|buffer| buffer.text().clone())
                .unwrap_or_default();
            let open = width_at(&text, found.start);
            let close = found.end - prev_char(&text, found.end);
            Ok(Some(
                found.start + open..(found.end - close).max(found.start + open),
            ))
        }
    }
}

/// Per-cursor selections that can grow on the next invocation in this view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchMemo {
    /// Closing delimiters share the opener's key.
    pub key: char,
    pub around: bool,
    pub version: Version,
    pub ranges: Vec<Range<Pos>>,
}

impl MatchMemo {
    fn holds(&self, version: Version, region: Option<&Range<Pos>>) -> bool {
        self.version == version && region.is_some_and(|r| self.ranges.contains(r))
    }
}

#[derive(Debug, Default)]
pub struct MatchMemos(Vec<(ViewId, MatchMemo)>);

impl MatchMemos {
    pub fn get(&self, view: ViewId) -> Option<&MatchMemo> {
        self.0.iter().find(|(v, _)| *v == view).map(|(_, memo)| memo)
    }

    fn set(&mut self, view: ViewId, memo: MatchMemo) {
        match self.0.iter_mut().find(|(v, _)| *v == view) {
            Some(slot) => slot.1 = memo,
            None => self.0.push((view, memo)),
        }
    }
}

fn char_arg(args: &Args, i: usize) -> Result<char, CmdError> {
    match args.get(i) {
        Some(ArgValue::Char(c)) => Ok(*c),
        _ => Err(CmdError::user("No character given")),
    }
}

fn count(inv: &Invocation) -> Result<usize, CmdError> {
    usize::try_from(inv.prefix.numeric())
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| CmdError::user(BAD_COUNT))
}

fn match_inside(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    select_match(core, inv, args, false)
}

fn match_around(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    select_match(core, inv, args, true)
}

fn select_match(
    core: AsyncCx,
    inv: Invocation,
    args: Args,
    around: bool,
) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let object = char_arg(&args, 0)?;
        let count = count(&inv)?;
        if !names_object(object) && core.read(|r| in_secret(r.editor(), &inv))? {
            // `Messages` keeps the refusal, and no key of a secret belongs there.
            return Err(CmdError::user("Unknown text object"));
        }
        if TREE_OBJECTS.contains(object) {
            await_fresh(&core, inv.buffer).await?;
        }
        core.update(|cx| select_objects(cx, &inv, object, around, count))?
    })
}

struct Seen {
    region: Option<Range<Pos>>,
    pos: Pos,
}

#[expect(
    clippy::too_many_arguments,
    reason = "the command's arguments and the cursor's state"
)]
pub fn select_one(
    ed: &mut Editor,
    b: BufferId,
    objects: &MatchObjects,
    object: char,
    around: bool,
    count: usize,
    sel: &Selection,
    active: bool,
    memo: Option<&MatchMemo>,
) -> Result<Range<Pos>, CmdError> {
    let (version, text) = match ed.buffers.get(b) {
        Some(buffer) => (buffer.version(), buffer.text().clone()),
        None => return Err(CmdError::user("No such buffer")),
    };
    let key = pair_of(object).0;
    // The memo compares the active region even when empty. The position and anchoring
    // use the region only when it is nonempty.
    let mut seen = Seen {
        region: sel.range().filter(|_| active),
        pos: match_position(&text, sel, active),
    };
    if ANCHORED.contains(object)
        && let Some(region) = seen.region.as_ref().filter(|r| !r.is_empty())
        && memo.is_some_and(|m| {
            (m.key == object || (object == 'f' && m.key == FUNCTION_KEY)) && m.holds(version, Some(region))
        })
    {
        seen.pos = prev_char(&text, region.end);
        // A template declaration owns the semicolon beyond its class body.
        if object == 't' && char_at(&text, seen.pos) == Some(';') {
            seen.pos = prev_char(&text, seen.pos);
        }
    }
    let grows = count == 1
        && !NO_GROWTH.contains(object)
        && memo.is_some_and(|m| m.key == key && m.around == around && m.holds(version, seen.region.as_ref()));
    let found = if grows {
        grow(ed, b, objects, object, around, &seen)?
    } else {
        object_bounds(ed, b, objects, object, around, count, seen.pos)?
    };
    found
        .filter(|r| r.start <= r.end && r.end <= text.len())
        .ok_or_else(|| CmdError::user(NO_OBJECT))
}

pub(crate) fn select_objects(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    object: char,
    around: bool,
    count: usize,
) -> CmdResult {
    select_each(
        cx,
        inv,
        pair_of(object).0,
        around,
        |ed, objects, sel, active, memo| {
            select_one(ed, inv.buffer, objects, object, around, count, sel, active, memo)
        },
    )
}

pub(crate) fn select_function(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    next_definition: &dyn Fn(&mut Editor, Pos) -> Option<Pos>,
) -> CmdResult {
    let b = inv.buffer;
    select_each(cx, inv, FUNCTION_KEY, true, |ed, objects, sel, active, memo| {
        let (version, text) = match ed.buffers.get(b) {
            Some(buffer) => (buffer.version(), buffer.text().clone()),
            None => return Err(CmdError::user("No such buffer")),
        };
        let region = sel.range().filter(|_| active);
        let grows = memo.is_some_and(|m| m.key == FUNCTION_KEY && m.holds(version, region.as_ref()));
        let found = if grows {
            // Start inside the function because the selection can begin in an attached comment.
            let pos = region
                .as_ref()
                .filter(|r| !r.is_empty())
                .map_or(sel.head, |r| prev_char(&text, r.end));
            grow(ed, b, objects, 'f', true, &Seen { region, pos })?
        } else {
            function_near(
                ed,
                b,
                objects,
                match_position(&text, sel, active),
                next_definition,
            )?
        };
        let found = found.ok_or_else(|| CmdError::user(NO_FUNCTION_AFTER))?;
        Ok(unit_start(ed, b, objects, found.start)..found.end)
    })
}

/// Leading comments, attributes and indentation belong to the next function.
/// Prefer an inner function when both start on the same line.
fn function_near(
    ed: &mut Editor,
    b: BufferId,
    objects: &MatchObjects,
    pos: Pos,
    next_definition: &dyn Fn(&mut Editor, Pos) -> Option<Pos>,
) -> Result<Option<Range<Pos>>, CmdError> {
    let text = ed.buffers.get(b).map(|b| b.text().clone()).unwrap_or_default();
    let mut from = text.line_range(text.line_of(pos)).start;
    let mut next = None;
    while let Some(start) = function_start_after(ed, b, objects, from, next_definition) {
        if let Some(found) = object_bounds(ed, b, objects, 'f', true, 1, start)?
            && found.end > pos
        {
            next = Some(found);
            break;
        }
        from = start + 1;
    }
    let around = object_bounds(ed, b, objects, 'f', true, 1, pos)?;
    if let Some(found) = &next {
        let start = unit_start(ed, b, objects, found.start);
        let line_start = text.line_range(text.line_of(start)).start;
        let lead = if skip_blanks(&text, line_start) == start {
            line_start
        } else {
            start
        };
        let holds_around = around
            .as_ref()
            .is_some_and(|a| found.start <= a.start && a.end <= found.end);
        if lead <= pos && !holds_around {
            return Ok(next);
        }
    }
    Ok(around.or(next))
}

fn function_start_after(
    ed: &mut Editor,
    b: BufferId,
    objects: &MatchObjects,
    from: Pos,
    next_definition: &dyn Fn(&mut Editor, Pos) -> Option<Pos>,
) -> Option<Pos> {
    match tree_function_after(ed, b, objects, from) {
        TreeOutcome::Bounds(found) => found.map(|r| r.start),
        TreeOutcome::NoParser => {
            // From the position before, so that a definition starting at `from` counts.
            let before = from.saturating_sub(1);
            let at = next_definition(ed, before).filter(|at| *at > before)?;
            let text = ed.buffers.get(b).map(|b| b.text().clone()).unwrap_or_default();
            Some(skip_blanks(&text, at))
        }
    }
}

fn skip_blanks(text: &Text, mut pos: Pos) -> Pos {
    while matches!(char_at(text, pos), Some(' ' | '\t')) {
        pos += 1;
    }
    pos
}

/// Standalone attributes and attached comments can alternate above a function.
fn unit_start(ed: &mut Editor, b: BufferId, objects: &MatchObjects, start: Pos) -> Pos {
    let mut top = comments_start(ed, b, start);
    loop {
        let text = ed.buffers.get(b).map(|b| b.text().clone()).unwrap_or_default();
        let line = text.line_of(top);
        if line == 0 || skip_blanks(&text, text.line_range(line).start) != top {
            return top;
        }
        let above = text.line_range(line - 1);
        let mut end = above.end;
        while end > above.start
            && matches!(
                char_at(&text, prev_char(&text, end)),
                Some(' ' | '\t' | '\r' | '\n')
            )
        {
            end = prev_char(&text, end);
        }
        if end == above.start {
            return top;
        }
        let last = prev_char(&text, end);
        let TreeOutcome::Bounds(Some(attribute)) =
            on_trees(ed, b, objects, 'f', last, |lookup, at| lookup.attribute_at(at))
        else {
            return top;
        };
        let own_line = text.line_range(text.line_of(attribute.start)).start;
        if attribute.end != end || skip_blanks(&text, own_line) != attribute.start {
            return top;
        }
        top = comments_start(ed, b, attribute.start);
    }
}

fn comments_start(ed: &mut Editor, b: BufferId, start: Pos) -> Pos {
    with_syntax(ed, b, |syntax, _| attached_comments(syntax, start)).unwrap_or(start)
}

/// A blank line or code before a comment breaks attachment, even for multiline comments.
fn attached_comments(syntax: &Syntax<'_>, start: Pos) -> Pos {
    let text = syntax.text();
    let blank = |c: char| matches!(c, ' ' | '\t');
    let mut line = text.line_of(start);
    if skip_forward(syntax, text.line_range(line).start, blank) != start {
        return start;
    }
    let mut top = start;
    while line > 0 {
        let last = text.line_range(line - 1);
        let ppss = syntax.ppss(last.start);
        let first_line = match (ppss.comment, ppss.comment_or_string_start) {
            (Some(_), Some(open)) => text.line_of(open),
            _ if ppss.string.is_some() => break,
            _ => line - 1,
        };
        let first = skip_forward(syntax, text.line_range(first_line).start, blank);
        // The comments from top onwards have already been checked.
        let comment = first < last.end
            && (first == last.start || syntax.ppss(first).string.is_none())
            && syntax.narrowed(first..top).forward_comment(first, i64::MAX).0 > last.end;
        if !comment {
            break;
        }
        top = first;
        line = first_line;
    }
    top
}

fn select_each(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    key: char,
    around: bool,
    mut find: impl FnMut(
        &mut Editor,
        &MatchObjects,
        &Selection,
        bool,
        Option<&MatchMemo>,
    ) -> Result<Range<Pos>, CmdError>,
) -> CmdResult {
    let (b, view) = (inv.buffer, inv.view);
    let ed = cx.editor();
    ed.flush(b);
    let active = ed.views.get(view).is_some_and(|v| v.sels.region.is_active());
    let old = primary_mark(ed, inv);
    let memo = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<MatchMemos>())
        .and_then(|memos| memos.get(view).cloned());
    let repeated = memo.as_ref().filter(|m| {
        active
            && m.key == key
            && m.around == around
            && ed.buffers.get(b).is_some_and(|buf| buf.version() == m.version)
    });
    let objects = matching::match_objects(ed);
    let mut chosen = Vec::new();
    run_each_selecting(cx, inv, |s| {
        let sel = s.selection();
        let found = find(s.cx().editor(), &objects, &sel, active, memo.as_ref()).inspect_err(|_| {
            // At the outermost scope, keep trying to grow while other cursors advance.
            if let Some(prev) = repeated
                && let Some(region) = sel.range()
                && prev.ranges.contains(&region)
            {
                chosen.push(region);
            }
        })?;
        s.set_mark(Some(found.end));
        s.set_head(found.start);
        chosen.push(found);
        Ok(())
    })?;
    let ed = cx.editor();
    remember_mark(ed, inv, old);
    activate(ed, inv);
    if !chosen.is_empty()
        && let Some(buffer) = ed.buffers.get_mut(b)
    {
        let version = buffer.version();
        let memos = buffer.ext.get_or_default::<MatchMemos>();
        memos.0.retain(|(id, _)| ed.views.get(*id).is_some());
        memos.set(
            view,
            MatchMemo {
                key,
                around,
                version,
                ranges: chosen,
            },
        );
    }
    Ok(())
}

fn grow(
    ed: &mut Editor,
    b: BufferId,
    objects: &MatchObjects,
    object: char,
    around: bool,
    seen: &Seen,
) -> Result<Option<Range<Pos>>, CmdError> {
    let Some(region) = &seen.region else {
        return Ok(None);
    };
    let mut count = 1;
    let mut found = object_bounds(ed, b, objects, object, around, count, seen.pos)?;
    while let Some(bounds) = found {
        let contains = bounds.start <= region.start && bounds.end >= region.end;
        if contains && (bounds.start < region.start || bounds.end > region.end) {
            return Ok(Some(bounds));
        }
        count += 1;
        found = object_bounds(ed, b, objects, object, around, count, seen.pos)?;
        if found.as_ref() == Some(&bounds) {
            found = None;
        }
    }
    Err(CmdError::user(NO_LARGER))
}

pub fn jump_target(ed: &mut Editor, b: BufferId, count: usize, pos: Pos) -> Result<Pos, CmdError> {
    let text = ed.buffers.get(b).map(|b| b.text().clone()).unwrap_or_default();
    let object = char_at(&text, pos).filter(|c| is_delimiter(*c)).unwrap_or('m');
    let found = find_pair(ed, b, object, count, pos, None, NO_DELIMITER)?;
    let closer = prev_char(&text, found.end);
    Ok(if pos == closer { found.start } else { closer })
}

fn match_pair(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let count = count(inv)?;
    let b = inv.buffer;
    cx.editor().flush(b);
    let active = cx
        .editor()
        .views
        .get(inv.view)
        .is_some_and(|v| v.sels.region.is_active());
    run_each(cx, inv, |s| {
        let text = s
            .cx()
            .editor()
            .buffers
            .get(b)
            .map(|b| b.text().clone())
            .unwrap_or_default();
        let pos = match_position(&text, &s.selection(), active);
        let to = jump_target(s.cx().editor(), b, count, pos)?;
        s.set_head(to);
        Ok(())
    })?;
    ned_core::select::ops::deactivate(cx.editor(), inv.view);
    Ok(())
}

/// Insert the closer first so both offsets stay valid, even when they coincide.
fn surround_add(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let (open, close) = pair_of(char_arg(args, 0)?);
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let old = primary_mark(ed, inv);
    wrap_rows(cx, inv, |s, region| surround_one(s, region, open, close))?;
    let ed = cx.editor();
    remember_mark(ed, inv, old);
    activate(ed, inv);
    Ok(())
}

fn surround_one(s: &mut SelCx<'_, '_>, region: Option<Range<Pos>>, open: char, close: char) -> CmdResult {
    let sel = s.selection();
    let backward = region.is_none() || sel.mark.is_some_and(|mark| sel.head < mark);
    let (beg, end) = match region {
        Some(r) => (r.start, r.end),
        None => {
            let text = text_of(s).unwrap_or_default();
            (sel.head, text.grapheme_next(sel.head))
        }
    };
    let (open, close) = (open.to_string(), close.to_string());
    s.replace(end..end, &close).map_err(edit_error)?;
    s.replace(beg..beg, &open).map_err(edit_error)?;
    let end = end + open.len() + close.len();
    if backward {
        s.set_mark(Some(end));
        s.set_head(beg);
    } else {
        s.set_mark(Some(beg));
        s.set_head(end);
    }
    Ok(())
}

fn surround_replace(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let new = pair_of(char_arg(args, 1)?);
    edit_surround(cx, inv, char_arg(args, 0)?, Some(new))
}

fn surround_delete(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    edit_surround(cx, inv, char_arg(args, 0)?, None)
}

fn edit_surround(cx: &mut Cx<'_>, inv: &Invocation, old: char, new: Option<(char, char)>) -> CmdResult {
    let count = count(inv)?;
    let (b, view) = (inv.buffer, inv.view);
    let targets = surround_targets(cx.editor(), inv, old, count)?;
    let text = cx
        .editor()
        .buffers
        .get(b)
        .map(|buffer| buffer.text().clone())
        .unwrap_or_default();
    let (open, close) = new.map_or((String::new(), String::new()), |(o, c)| {
        (o.to_string(), c.to_string())
    });
    let mut edits: Vec<(Range<Pos>, &str)> = Vec::with_capacity(targets.len() * 2);
    for target in &targets {
        edits.push((prev_char(&text, target.end)..target.end, &close));
        edits.push((target.start..target.start + width_at(&text, target.start), &open));
    }
    edits.sort_by_key(|edit| edit.0.start);
    // The growth of the text before each edit's end, so a point's shift is one binary search.
    let mut growth: Vec<isize> = Vec::with_capacity(edits.len() + 1);
    growth.push(0);
    for (range, text) in &edits {
        let last = growth.last().copied().unwrap_or(0);
        growth.push(last + text.len() as isize - range.len() as isize);
    }
    let shift = |p: Pos| -> Pos {
        let before = edits.partition_point(|(range, _)| range.start < p);
        p.saturating_add_signed(growth[before])
    };
    let selections: Vec<Selection> = cx
        .editor()
        .views
        .get(view)
        .map(|v| v.sels.as_slice().to_vec())
        .unwrap_or_default();
    let moved: Vec<(Pos, Option<Pos>)> = selections
        .iter()
        .map(|s| (shift(s.head), s.mark.map(shift)))
        .collect();
    {
        let mut tx = cx.edit(b).map_err(edit_error)?;
        // Reverse order preserves offsets.
        for (range, replacement) in edits.iter().rev() {
            tx.replace(range.clone(), replacement).map_err(edit_error)?;
        }
    }
    let ed = cx.editor();
    ed.flush(b);
    if let Some(v) = ed.views.get_mut(view) {
        v.sels.update(|i, s| {
            if let Some((head, mark)) = moved.get(i) {
                s.head = *head;
                s.mark = *mark;
            }
        });
    }
    Ok(())
}

/// A missing pair at the primary cursor takes precedence over other errors.
fn surround_targets(
    ed: &mut Editor,
    inv: &Invocation,
    old: char,
    count: usize,
) -> Result<Vec<Range<Pos>>, CmdError> {
    let (b, view) = (inv.buffer, inv.view);
    ed.flush(b);
    let Some(v) = ed.views.get(view) else {
        return Err(CmdError::user(ned_core::view::WINDOW_CLOSED));
    };
    let active = v.sels.region.is_active();
    let selections: Vec<Selection> = v.sels.as_slice().to_vec();
    let primary = v.sels.primary_index();
    let text = ed.buffers.get(b).map(|b| b.text().clone()).unwrap_or_default();
    let mut found = vec![0..0; selections.len()];
    for i in std::iter::once(primary).chain((0..selections.len()).filter(|&i| i != primary)) {
        let sel = &selections[i];
        let region = sel.range().filter(|r| active && !r.is_empty());
        let pos = match_position(&text, sel, active);
        let missing = if i == primary {
            NO_SURROUND
        } else {
            NO_SURROUND_EVERY
        };
        found[i] = find_pair(ed, b, old, count, pos, region.as_ref(), missing)?;
    }
    if shares_a_delimiter(&text, &found) {
        return Err(CmdError::user(SHARED_SURROUND));
    }
    Ok(found)
}

/// A quote can close one pair and open another. Editing both would change it twice.
fn shares_a_delimiter(text: &Text, targets: &[Range<Pos>]) -> bool {
    let mut ends: Vec<Range<Pos>> = targets
        .iter()
        .flat_map(|target| {
            [
                target.start..target.start + width_at(text, target.start),
                prev_char(text, target.end)..target.end,
            ]
        })
        .collect();
    ends.sort_unstable_by_key(|end| (end.start, end.end));
    ends.windows(2).any(|pair| pair[0].end > pair[1].start)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "select.match_inside",
            "Select inside the object the next character names: a pair, quote, word, paragraph or tree node.",
            Handler::Async(match_inside),
        )
        .with_args([ArgSpec::Char])
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "select.match_around",
            "Select around the object the next character names: a pair, quote, word, paragraph or tree node.",
            Handler::Async(match_around),
        )
        .with_args([ArgSpec::Char])
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "move.match_pair",
            "Jump to the matching delimiter, or to the closer of the enclosing pair.",
            Handler::Sync(match_pair),
        )
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.surround_add",
            "Surround the region, or the character at point, with the pair the next character names.",
            Handler::Sync(surround_add),
        )
        .with_args([ArgSpec::Delimiter])
        .with_flags(CmdFlags::REQUIRES_WRITABLE | CmdFlags::KEEP_SELECTION)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.surround_replace",
            "Replace the enclosing pair the next character names with the pair the one after names.",
            Handler::Sync(surround_replace),
        )
        .with_args([ArgSpec::Delimiter, ArgSpec::Delimiter])
        .with_flags(CmdFlags::REQUIRES_WRITABLE | CmdFlags::KEEP_SELECTION)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.surround_delete",
            "Delete the enclosing pair the next character names.",
            Handler::Sync(surround_delete),
        )
        .with_args([ArgSpec::Delimiter])
        .with_flags(CmdFlags::REQUIRES_WRITABLE | CmdFlags::KEEP_SELECTION)
        .on_text(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_run_of_comments_attaches_up_to_the_first_line_of_code() {
        use ned_lang::syntax::{Overrides, PpssCache, lang};

        let code = "int x; // separate\n";
        let docs = "// note\n".repeat(20_000);
        let source = format!("{code}{docs}/* one\n   more */ // end\nvoid f(void) {{}}\n");
        let text = Text::from(source.as_str());
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let syntax = Syntax::new(&text, &lang::builtin("c").unwrap().syntax, &overrides, &cache);
        assert_eq!(
            attached_comments(&syntax, source.find("void").unwrap()),
            code.len()
        );
    }

    #[test]
    fn a_definition_after_a_deep_expression_is_reachable() {
        let source = format!(
            "package p\nfunc before() {{}}\n\nconst d = {}1\nfunc after() {{}}\n",
            "1 +\n".repeat(20_000)
        );
        let language = ned_lang::grammar::builtin::language("go").unwrap();
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(source.as_str(), None).unwrap();
        let text = Text::from(source.as_str());
        let objects = MatchObjects::builtin();
        let lookup = TreeLookup {
            objects: &objects,
            tests: &TestRules::default(),
            change: &Composed::new(text.clone(), Version(1)),
            tree: TreeAt {
                root: tree.root_node(),
                text: &text,
                go: true,
            },
        };
        let before = source.find("\n\n").unwrap() + 1;
        let inside = source.find("1 +").unwrap();
        let after = source.find("func after").unwrap();
        let functions = objects.types_of('f');
        for from in [before, inside] {
            assert_eq!(lookup.first_from(functions, from, |_| true), Some(after));
            assert_eq!(lookup.bounds('f', true, 1, from), None);
            assert_eq!(lookup.attribute_at(from), None);
        }
        assert_eq!(lookup.first_from(functions, 0, |at| at >= after), Some(after));
        assert_eq!(lookup.first_from(functions, after + 1, |_| true), None);
    }

    #[test]
    fn excessive_paragraph_counts_stop_after_trailing_blanks() {
        let text = Text::from("a\n\n\n");
        assert_eq!(paragraph_bounds(&text, false, 1, 0), Some(0..2));
        assert_eq!(paragraph_bounds(&text, false, usize::MAX, 0), Some(0..4));
    }
}
