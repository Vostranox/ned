// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Delimiter matching for selections, jumps and surrounds. A local scan can miss openers
//! in unbalanced text, so the first walk starts at the beginning. Strings and comments
//! have separate stacks and count only at positions inside them. `->` closes a literal `<`.

use std::cell::RefCell;
use std::ops::Range;
use std::sync::{Arc, LazyLock};

use ned_base::{BufferId, FaceId, Pos, Version, ViewId};
use ned_lang::syntax::lang::SyntaxDef;
use ned_lang::syntax::{Class, Flags, Overrides, PpssCache, Syntax};
use rustc_hash::FxHashSet;

use super::state::SyntaxState;
use crate::editor::Editor;

pub const PAIRS: [(char, char); 7] = [
    ('(', ')'),
    ('[', ']'),
    ('{', '}'),
    ('<', '>'),
    ('"', '"'),
    ('\'', '\''),
    ('`', '`'),
];

/// The pair character `c` names: a known pair by either end, else `c` with itself (`*` → `*…*`).
pub fn pair_of(c: char) -> (char, char) {
    PAIRS
        .iter()
        .copied()
        .find(|&(open, close)| open == c || close == c)
        .unwrap_or((c, c))
}

pub fn is_delimiter(c: char) -> bool {
    PAIRS.iter().any(|&(open, close)| open == c || close == c)
}

/// Crossing this many bytes triggers a checkpoint at the next code token or query position.
pub const CHECKPOINT_BYTES: usize = 8 * 1024;

/// A comparison's `<` can leave the search for a closer running to the end of the file.
/// How far past the position a query looks for closers on the code stack, in bytes.
pub const PAIR_SCAN_LIMIT: usize = 1024 * 1024;

/// Beyond this distance from the last known code position, consult the parse-state cache.
const FAR_SCAN: usize = 16 * 1024;

const ASYMMETRIC: [(char, char); 4] = [('(', ')'), ('[', ']'), ('{', '}'), ('<', '>')];

/// Stack links are one-based node indices, with zero for an empty stack.
#[derive(Clone, Copy, Debug)]
struct Node {
    at: Pos,
    below: usize,
    depth: usize,
}

/// `base` links to the saved stack. `top` holds openers pushed since.
#[derive(Clone, Debug, Default)]
struct Stack {
    base: usize,
    top: Vec<Pos>,
}

impl Stack {
    fn push(&mut self, at: Pos) {
        self.top.push(at);
    }

    fn pop(&mut self, nodes: &[Node]) -> Option<Pos> {
        if let Some(at) = self.top.pop() {
            return Some(at);
        }
        let node = nodes.get(self.base.checked_sub(1)?)?;
        self.base = node.below;
        Some(node.at)
    }

    fn depth(&self, nodes: &[Node]) -> usize {
        depth_of(nodes, self.base) + self.top.len()
    }

    /// Share stack tails across checkpoints so an unclosed opener costs only one node.
    fn keep(&mut self, nodes: &mut Vec<Node>) -> usize {
        for at in self.top.drain(..) {
            let depth = depth_of(nodes, self.base) + 1;
            nodes.push(Node {
                at,
                below: self.base,
                depth,
            });
            self.base = nodes.len();
        }
        self.base
    }
}

fn depth_of(nodes: &[Node], base: usize) -> usize {
    base.checked_sub(1)
        .and_then(|i| nodes.get(i))
        .map_or(0, |node| node.depth)
}

/// Restart syntax scanning at `scan`, but resume token search with the stack just before `search`.
#[derive(Clone, Copy, Debug)]
struct Checkpoint {
    scan: Pos,
    search: Pos,
    stack: usize,
    nodes: usize,
}

#[derive(Debug, Default)]
struct Kind {
    checkpoints: Vec<Checkpoint>,
    nodes: Vec<Node>,
}

impl Kind {
    fn clear(&mut self) {
        self.checkpoints.clear();
        self.nodes.clear();
    }

    fn truncate_after(&mut self, pos: Pos) {
        let kept = self.checkpoints.partition_point(|c| c.search <= pos);
        self.checkpoints.truncate(kept);
        let nodes = self.checkpoints.last().map_or(0, |c| c.nodes);
        self.nodes.truncate(nodes);
    }
}

#[derive(Debug, Default)]
pub struct PairCheckpoints {
    inner: RefCell<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    stamp: Option<u64>,
    def: Option<usize>,
    version: Option<Version>,
    kinds: [Kind; 4],
    plain: Plain,
}

/// Without a string, comment or escape prefix or a syntax override, a walk stays in code.
#[derive(Debug)]
struct Plain {
    special: [bool; 128],
}

impl Default for Plain {
    fn default() -> Self {
        Self { special: [true; 128] }
    }
}

impl Plain {
    fn of_def(&mut self, def: &SyntaxDef) {
        for (byte, special) in self.special.iter_mut().enumerate() {
            let entry = def.table.get(char::from(u8::try_from(byte).unwrap_or(0)));
            *special = matches!(
                entry.class(),
                Class::String
                    | Class::StringFence
                    | Class::CommentStart
                    | Class::CommentFence
                    | Class::Escape
                    | Class::CharQuote
                    | Class::Inherit
            ) || entry.has(Flags::COMMENT_START_FIRST)
                || entry.has(Flags::COMMENT_START_SECOND);
        }
    }

    fn is_code(&self, bytes: &[u8], from: Pos, overrides: &Overrides) -> bool {
        if overrides
            .first_at_or_after(from)
            .is_some_and(|p| p < from + bytes.len())
        {
            return false;
        }
        bytes
            .iter()
            .all(|&b| self.special.get(usize::from(b)).is_some_and(|special| !special))
    }
}

impl Inner {
    fn follow(&mut self, syntax: &Syntax<'_>) {
        let def = def_key(syntax.def());
        if self.def != Some(def) {
            self.kinds.iter_mut().for_each(Kind::clear);
            self.plain.of_def(syntax.def());
            self.def = Some(def);
        }
        // A different text stamp invalidates the association with the buffer version.
        let stamp = syntax.text().stamp();
        if self.stamp != Some(stamp) {
            self.kinds.iter_mut().for_each(Kind::clear);
            self.stamp = Some(stamp);
            self.version = None;
        }
    }
}

/// Definitions have stable addresses in language `Arc`s or statics.
fn def_key(def: &SyntaxDef) -> usize {
    std::ptr::from_ref(def) as usize
}

impl PairCheckpoints {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn invalidate_from(&self, pos: Pos, stamp: u64, version: Version) {
        let mut inner = self.inner.borrow_mut();
        for kind in &mut inner.kinds {
            kind.truncate_after(pos);
        }
        inner.stamp = Some(stamp);
        inner.version = Some(version);
    }

    pub fn len(&self) -> usize {
        self.inner
            .borrow()
            .kinds
            .iter()
            .map(|kind| kind.checkpoints.len())
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn kept_openers(&self) -> usize {
        self.inner
            .borrow()
            .kinds
            .iter()
            .map(|kind| kind.nodes.len())
            .sum()
    }

    pub fn version(&self) -> Option<Version> {
        self.inner.borrow().version
    }

    fn code_candidates(&self, syntax: &Syntax<'_>, kind: usize, pos: Pos, want: Want<'_>) -> PairScan {
        let mut inner = self.inner.borrow_mut();
        inner.follow(syntax);
        let Inner { kinds, plain, .. } = &mut *inner;
        let kind_state = &mut kinds[kind];
        let (stack, walk) = stack_at(syntax, plain, kind_state, kind, pos);
        closers(
            syntax,
            &kind_state.nodes,
            ASYMMETRIC[kind],
            stack,
            walk,
            pos,
            want,
        )
    }
}

fn stack_at<'s, 'a>(
    syntax: &'s Syntax<'a>,
    plain: &'s Plain,
    state: &mut Kind,
    kind: usize,
    pos: Pos,
) -> (Stack, CodeWalk<'s, 'a>) {
    if state.checkpoints.is_empty() {
        state.checkpoints.push(Checkpoint {
            scan: syntax.begin(),
            search: syntax.begin(),
            stack: 0,
            nodes: 0,
        });
    }
    let i = state
        .checkpoints
        .partition_point(|c| c.search <= pos)
        .saturating_sub(1);
    let from = state.checkpoints[i];
    let mut stack = Stack {
        base: from.stack,
        top: Vec::new(),
    };
    let mut walk = CodeWalk::new(syntax, plain, ASYMMETRIC[kind], from.scan);
    walk.search_from = from.search;
    let last = i + 1 == state.checkpoints.len();
    let mut next = boundary_after(from.search);
    while let Some(token) = walk.next_before(pos) {
        if token.open {
            stack.push(token.at);
        } else {
            stack.pop(&state.nodes);
        }
        if last && walk.search_from >= next {
            checkpoint(state, &mut stack, walk.scan_from, walk.search_from);
            next = boundary_after(walk.search_from);
        }
    }
    // Checkpoint the token-free stretch too, so the next query can skip it.
    let searched = pos.min(syntax.end());
    if last && searched >= next {
        checkpoint(state, &mut stack, walk.scan_from, searched);
    }
    walk.search_from = walk.search_from.max(searched);
    (stack, walk)
}

fn boundary_after(search: Pos) -> Pos {
    (search / CHECKPOINT_BYTES + 1) * CHECKPOINT_BYTES
}

fn checkpoint(state: &mut Kind, stack: &mut Stack, scan: Pos, search: Pos) {
    let top = stack.keep(&mut state.nodes);
    state.checkpoints.push(Checkpoint {
        scan,
        search,
        stack: top,
        nodes: state.nodes.len(),
    });
}

#[derive(Clone, Copy, Debug)]
struct Want<'r> {
    count: usize,
    enclosing: Option<&'r Range<Pos>>,
}

impl Want<'_> {
    const ALL: Want<'static> = Want {
        count: usize::MAX,
        enclosing: None,
    };

    fn counts(&self, bounds: &Range<Pos>) -> bool {
        self.enclosing
            .is_none_or(|region| bounds.start <= region.start && bounds.end >= region.end)
    }
}

#[derive(Debug, Default)]
pub struct PairScan {
    pub bounds: Vec<Range<Pos>>,
    /// The forward scan stopped with an opener still waiting for a closer.
    pub limited: bool,
}

fn closers(
    syntax: &Syntax<'_>,
    nodes: &[Node],
    pair: (char, char),
    mut stack: Stack,
    mut walk: CodeWalk<'_, '_>,
    pos: Pos,
    want: Want<'_>,
) -> PairScan {
    let close_width = pair.1.len_utf8();
    let end = syntax.end();
    let cap = pos.saturating_add(PAIR_SCAN_LIMIT).min(end);
    let mut open_at_pos = stack.depth(nodes);
    let mut bounds = Vec::new();
    let mut wanted = 0;
    loop {
        // With nothing open, only an opener at `pos` itself can make a candidate.
        let limit = if open_at_pos == 0 {
            pos.saturating_add(1).min(end)
        } else {
            cap
        };
        let Some(token) = walk.next_before(limit) else {
            return PairScan {
                bounds,
                limited: open_at_pos > 0 && cap < end && walk.search_from < end,
            };
        };
        if token.open {
            stack.push(token.at);
            if token.at <= pos {
                open_at_pos += 1;
            }
            continue;
        }
        let Some(start) = stack.pop(nodes) else {
            continue;
        };
        if start <= pos {
            let found = start..token.at + close_width;
            wanted += usize::from(want.counts(&found));
            bounds.push(found);
            open_at_pos = open_at_pos.saturating_sub(1);
            // Pairs nest, so later closers can only yield larger enclosing pairs.
            if open_at_pos == 0 || wanted >= want.count {
                break;
            }
        }
    }
    PairScan {
        bounds,
        limited: false,
    }
}

#[derive(Clone, Copy, Debug)]
struct Token {
    at: Pos,
    open: bool,
}

struct CodeWalk<'s, 'a> {
    syntax: &'s Syntax<'a>,
    plain: &'s Plain,
    open: u8,
    close: u8,
    /// Rescan the token itself if it can start a comment such as `(*`.
    tokens_start_comments: bool,
    /// A position in code where the scan for strings and comments restarts at top level.
    scan_from: Pos,
    search_from: Pos,
    chunk: Option<(Pos, &'a str)>,
}

impl<'s, 'a> CodeWalk<'s, 'a> {
    fn new(syntax: &'s Syntax<'a>, plain: &'s Plain, (open, close): (char, char), from: Pos) -> Self {
        let table = &syntax.def().table;
        let starts_comment = |c: char| table.get(c).has(Flags::COMMENT_START_FIRST);
        Self {
            syntax,
            plain,
            open: ascii(open),
            close: ascii(close),
            tokens_start_comments: starts_comment(open) || starts_comment(close),
            scan_from: from,
            search_from: from,
            chunk: None,
        }
    }

    /// A cached chunk can start before `pos`.
    fn chunk_at(&mut self, pos: Pos) -> Option<(Pos, &'a str)> {
        if let Some((start, chunk)) = self.chunk
            && start <= pos
            && pos < start + chunk.len()
        {
            return Some((start, chunk));
        }
        let chunk = self.syntax.text().chunks(pos..self.syntax.end()).next()?;
        self.chunk = Some((pos, chunk));
        self.chunk
    }

    fn find(&mut self, limit: Pos) -> Option<Found> {
        let limit = limit.min(self.syntax.end());
        while self.search_from < limit {
            let (start, chunk) = self.chunk_at(self.search_from)?;
            let bytes = chunk.as_bytes();
            let from = self.search_from - start;
            let to = (limit - start).min(bytes.len());
            if let Some(i) = memchr::memchr2(self.open, self.close, &bytes[from..to]) {
                let i = from + i;
                let at = start + i;
                let before = match i.checked_sub(1) {
                    Some(j) => bytes.get(j).copied(),
                    None => (at > self.syntax.begin()).then(|| self.syntax.text().rope().byte(at - 1)),
                };
                return Some(Found {
                    at,
                    byte: bytes[i],
                    after_backslash: before == Some(b'\\'),
                });
            }
            self.search_from = start + to;
        }
        None
    }

    fn plainly_code(&self, at: Pos) -> bool {
        let Some((start, chunk)) = self.chunk else {
            return false;
        };
        let (Some(from), Some(to)) = (self.scan_from.checked_sub(start), at.checked_sub(start)) else {
            return false;
        };
        chunk
            .as_bytes()
            .get(from..to)
            .is_some_and(|gap| self.plain.is_code(gap, self.scan_from, self.syntax.overrides()))
    }

    fn next_before(&mut self, limit: Pos) -> Option<Token> {
        loop {
            let found = self.find(limit)?;
            let at = found.at;
            if !self.plainly_code(at) {
                let state = if at - self.scan_from.min(at) > FAR_SCAN {
                    self.syntax.ppss(at)
                } else {
                    self.syntax.parse_partial_sexp(self.scan_from, at)
                };
                if let Some(start) = state.comment_or_string_start {
                    let end = context_end(self.syntax, start, state.string.is_some());
                    self.scan_from = end;
                    self.search_from = end.max(at + 1);
                    continue;
                }
            }
            self.search_from = at + 1;
            self.scan_from = if self.tokens_start_comments { at } else { at + 1 };
            if found.after_backslash && escaped(self.syntax, at) {
                continue;
            }
            return Some(Token {
                at,
                open: found.byte == self.open,
            });
        }
    }
}

fn ascii(c: char) -> u8 {
    u8::try_from(u32::from(c)).unwrap_or(0)
}

struct Found {
    at: Pos,
    byte: u8,
    after_backslash: bool,
}

fn find_byte(syntax: &Syntax<'_>, from: Pos, limit: Pos, a: u8, b: u8) -> Option<Found> {
    let limit = limit.min(syntax.end());
    if from >= limit {
        return None;
    }
    let rope = syntax.text().rope();
    let mut offset = from;
    for chunk in syntax.text().chunks(from..limit) {
        let bytes = chunk.as_bytes();
        if let Some(i) = memchr::memchr2(a, b, bytes) {
            let at = offset + i;
            let before = match i.checked_sub(1) {
                Some(j) => bytes.get(j).copied(),
                None => (at > syntax.begin()).then(|| rope.byte(at - 1)),
            };
            return Some(Found {
                at,
                byte: bytes[i],
                after_backslash: before == Some(b'\\'),
            });
        }
        offset += bytes.len();
    }
    None
}

fn context_end(syntax: &Syntax<'_>, start: Pos, string: bool) -> Pos {
    if string {
        match syntax.scan_lists(start, 1, 0, true) {
            Ok(Some(end)) => end,
            _ => syntax.end(),
        }
    } else {
        syntax
            .forward_comment(start, 1)
            .0
            .max(start + 1)
            .min(syntax.end())
    }
}

fn escaped(syntax: &Syntax<'_>, pos: Pos) -> bool {
    let rope = syntax.text().rope();
    let mut at = pos;
    while at > syntax.begin() && rope.byte(at - 1) == b'\\' {
        at -= 1;
    }
    (pos - at) % 2 == 1
}

/// Unique enclosing pairs include both delimiters, last found first to break length ties.
pub fn candidates(
    syntax: &Syntax<'_>,
    checkpoints: Option<&PairCheckpoints>,
    pair: (char, char),
    pos: Pos,
) -> Vec<Range<Pos>> {
    wanted_candidates(syntax, checkpoints, pair, pos, Want::ALL).bounds
}

/// Enough pairs in [`candidates`] order to find the `count`th smallest one enclosing `enclosing`.
pub fn nearest(
    syntax: &Syntax<'_>,
    checkpoints: Option<&PairCheckpoints>,
    pair: (char, char),
    pos: Pos,
    count: usize,
    enclosing: Option<&Range<Pos>>,
) -> Vec<Range<Pos>> {
    wanted_candidates(syntax, checkpoints, pair, pos, Want { count, enclosing }).bounds
}

fn wanted_candidates(
    syntax: &Syntax<'_>,
    checkpoints: Option<&PairCheckpoints>,
    pair: (char, char),
    pos: Pos,
    want: Want<'_>,
) -> PairScan {
    let pos = pos.clamp(syntax.begin(), syntax.end());
    let mut scan = if pair.0 == pair.1 {
        PairScan {
            bounds: symmetric(syntax, pair.0, pos),
            limited: false,
        }
    } else {
        asymmetric(syntax, checkpoints, pair, pos, want)
    };
    let bounds = &mut scan.bounds;
    if bounds.len() <= 2 {
        bounds.dedup();
    } else {
        let mut seen = FxHashSet::default();
        bounds.retain(|b| seen.insert(b.clone()));
    }
    scan
}

/// Include both the enclosing syntax string and line-local pairs of `c`.
fn symmetric(syntax: &Syntax<'_>, c: char, pos: Pos) -> Vec<Range<Pos>> {
    let mut string = None;
    let state = syntax.ppss(pos);
    let string_state = if state.string.is_some() {
        state
    } else {
        syntax.ppss(syntax.next(pos).min(syntax.end()))
    };
    if string_state.string.is_some()
        && let Some(start) = string_state.comment_or_string_start
        && syntax.char_at(start) == Some(c)
        && let Ok(Some(end)) = syntax.scan_lists(start, 1, 0, true)
        && start <= pos
        && pos < end
    {
        string = Some(start..end);
    }
    let mut bounds = Vec::new();
    let (line_start, line_end) = (syntax.line_start(pos), syntax.line_end(pos));
    let mut stack: Option<Pos> = None;
    let mut at = line_start;
    let width = c.len_utf8();
    while at < line_end {
        let Some(found) = syntax.char_at(at) else {
            break;
        };
        if found == c && !escaped(syntax, at) {
            match stack.take() {
                None => stack = Some(at),
                Some(start) => {
                    if start <= pos && pos <= at {
                        bounds.push(start..at + width);
                    }
                }
            }
        }
        at = syntax.next(at);
    }
    bounds.reverse();
    bounds.extend(string);
    bounds
}

fn asymmetric(
    syntax: &Syntax<'_>,
    checkpoints: Option<&PairCheckpoints>,
    pair: (char, char),
    pos: Pos,
    want: Want<'_>,
) -> PairScan {
    let Some(kind) = ASYMMETRIC.iter().position(|&p| p == pair) else {
        return PairScan::default();
    };
    let fresh = PairCheckpoints::new();
    let mut scan = checkpoints
        .unwrap_or(&fresh)
        .code_candidates(syntax, kind, pos, want);
    let state = syntax.ppss(pos);
    if let Some(context) = state.comment_or_string_start {
        let end = context_end(syntax, context, state.string.is_some());
        scan.bounds
            .extend(in_context(syntax, pair, context..end, pos, want));
    }
    // Merge both stacks in reverse closing order, as if a single scan had found the pairs.
    scan.bounds.sort_by_key(|b| b.end);
    scan.bounds.reverse();
    scan
}

fn in_context(
    syntax: &Syntax<'_>,
    pair: (char, char),
    context: Range<Pos>,
    pos: Pos,
    want: Want<'_>,
) -> Vec<Range<Pos>> {
    let (open, close) = (ascii(pair.0), ascii(pair.1));
    let mut bounds = Vec::new();
    let mut stack = Vec::new();
    let mut from = syntax.next(context.start);
    while let Some(found) = find_byte(syntax, from, context.end, open, close) {
        let at = found.at;
        from = at + 1;
        if found.after_backslash && escaped(syntax, at) {
            continue;
        }
        if found.byte == open {
            stack.push(at);
        } else if let Some(opener) = stack.pop()
            && opener <= pos
            && pos <= at
            && want.counts(&(opener..at + 1))
        {
            bounds.push(opener..at + 1);
            if bounds.len() >= want.count {
                break;
            }
        }
    }
    bounds
}

pub fn pair_candidates(
    ed: &mut Editor,
    b: BufferId,
    pair: (char, char),
    pos: Pos,
    count: usize,
    enclosing: Option<&Range<Pos>>,
) -> Vec<Range<Pos>> {
    scan_pairs(ed, b, pair, pos, count, enclosing).bounds
}

pub fn scan_pairs(
    ed: &mut Editor,
    b: BufferId,
    pair: (char, char),
    pos: Pos,
    count: usize,
    enclosing: Option<&Range<Pos>>,
) -> PairScan {
    refresh_checkpoints(ed, b);
    super::state::with_syntax_ext(ed, b, |syntax, ext| {
        wanted_candidates(
            syntax,
            ext.get::<PairCheckpoints>(),
            pair,
            pos,
            Want { count, enclosing },
        )
    })
    .unwrap_or_default()
}

fn refresh_checkpoints(ed: &mut Editor, b: BufferId) {
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let version = buffer.version();
    let stamp = buffer.text().stamp();
    let kept = buffer
        .ext
        .get::<PairCheckpoints>()
        .and_then(PairCheckpoints::version);
    let first = match kept {
        Some(old) if old == version => return,
        Some(old) => buffer
            .changes()
            .since(old)
            .map(|changes| changes.edits().first().map_or(Pos::MAX, |e| e.at.start)),
        None => None,
    };
    let checkpoints = buffer.ext.get_or_default::<PairCheckpoints>();
    checkpoints.invalidate_from(first.unwrap_or(0), stamp, version);
}

/// Leave the version unchanged so the next query still accounts for intervening text edits.
pub(crate) fn overrides_changed(ed: &Editor, b: BufferId, pos: Pos) {
    if let Some(checkpoints) = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<PairCheckpoints>())
    {
        let mut inner = checkpoints.inner.borrow_mut();
        for kind in &mut inner.kinds {
            kind.truncate_after(pos);
        }
    }
}

/// Keep the fallback in [`MatchObjects::builtin`] in sync with `runtime/lua/ned/lang/match_objects.lua`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchObjects {
    pub types: Vec<(char, Vec<Arc<str>>)>,
    /// The containers of `a` and `e`, whose named children are the arguments or entries.
    pub lists: Vec<(char, Vec<Arc<str>>)>,
    /// The field whose node is the inside of `f`, `t` and `T`.
    pub body_field: Arc<str>,
    /// The parent that `around` widens a node to (Python's decorators).
    pub decorated: Vec<Arc<str>>,
    /// Include preceding attributes in `around` for `f` and `T`.
    pub attributes: Vec<Arc<str>>,
    /// For `T`, include preceding comments and look past them for test attributes.
    pub test_comments: Vec<Arc<str>>,
    pub test_name: Arc<str>,
    pub go_test_name: Arc<str>,
    /// A test attribute (a regex over the attribute's text).
    pub test_attribute: Arc<str>,
    pub start_tags: Vec<Arc<str>>,
    pub end_tag: Arc<str>,
    /// In Go, select the fields or interface members inside a `type_declaration`.
    pub type_declaration: Arc<str>,
    /// The node of an entry whose inside is its key or value (`e` on one pair).
    pub entry_pair: Arc<str>,
    /// Languages where function and comment selections use the syntax table even with a parser.
    pub no_parser: Vec<Arc<str>>,
    /// Hosts where tree selections search injected languages first, starting with the innermost.
    pub layer_hosts: Vec<Arc<str>>,
}

impl MatchObjects {
    pub fn builtin() -> Self {
        let list = |names: &[&str]| names.iter().map(|n| Arc::<str>::from(*n)).collect::<Vec<_>>();
        Self {
            types: vec![
                ('c', list(&["comment", "line_comment", "block_comment"])),
                (
                    'f',
                    list(&[
                        "function_definition",
                        "function_def",
                        "macro_def",
                        "function_item",
                        "function_declaration",
                        "method_definition",
                        "method_declaration",
                        "lambda_expression",
                        "closure_expression",
                        "arrow_function",
                        "function_expression",
                        "generator_function_declaration",
                        "func_literal",
                    ]),
                ),
                (
                    't',
                    list(&[
                        "class_definition",
                        "class_specifier",
                        "class_declaration",
                        "struct_specifier",
                        "struct_item",
                        "enum_specifier",
                        "enum_item",
                        "union_specifier",
                        "union_item",
                        "trait_item",
                        "impl_item",
                        "interface_declaration",
                        "class",
                        "type_declaration",
                    ]),
                ),
                ('x', list(&["element", "script_element", "style_element"])),
            ],
            lists: vec![
                (
                    'a',
                    list(&[
                        "parameter_list",
                        "parameters",
                        "formal_parameters",
                        "lambda_parameters",
                        "closure_parameters",
                        "argument_list",
                        "arguments",
                        "type_parameters",
                        "type_parameter_list",
                        "type_arguments",
                    ]),
                ),
                (
                    'e',
                    list(&[
                        "initializer_list",
                        "field_initializer_list",
                        "array_expression",
                        "tuple_expression",
                        "tuple_pattern",
                        "list",
                        "tuple",
                        "set",
                        "dictionary",
                        "object",
                        "array",
                    ]),
                ),
            ],
            body_field: Arc::from("body"),
            decorated: list(&["decorated_definition", "template_declaration"]),
            attributes: list(&["attribute_item"]),
            test_comments: list(&["line_comment"]),
            test_name: Arc::from("^test_"),
            go_test_name: Arc::from("^(?:Test|Benchmark|Example|Fuzz)"),
            test_attribute: Arc::from(r"#\[(?:[[:alnum:]_]+::)?test\]"),
            start_tags: list(&["start_tag", "script_start_tag"]),
            end_tag: Arc::from("end_tag"),
            type_declaration: Arc::from("type_declaration"),
            entry_pair: Arc::from("pair"),
            no_parser: list(&["json"]),
            layer_hosts: list(&["markdown"]),
        }
    }

    pub fn types_of(&self, object: char) -> &[Arc<str>] {
        lookup(&self.types, object)
    }

    pub fn lists_of(&self, object: char) -> &[Arc<str>] {
        lookup(&self.lists, object)
    }
}

fn lookup(table: &[(char, Vec<Arc<str>>)], object: char) -> &[Arc<str>] {
    table
        .iter()
        .find(|(c, _)| *c == object)
        .map_or(&[], |(_, types)| types.as_slice())
}

static BUILTIN_OBJECTS: LazyLock<Arc<MatchObjects>> = LazyLock::new(|| Arc::new(MatchObjects::builtin()));

pub fn match_objects(ed: &Editor) -> Arc<MatchObjects> {
    ed.ext
        .get::<Arc<MatchObjects>>()
        .map_or_else(|| Arc::clone(&BUILTIN_OBJECTS), Arc::clone)
}

/// Maximum bytes show-paren scans when the tree cannot supply a match.
pub const SCAN_LIMIT: usize = 100 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParenMatch {
    pub here: Range<Pos>,
    pub there: Option<Range<Pos>>,
}

#[derive(Clone, Debug, Default)]
pub struct ShowParen {
    pub view: ViewId,
    pub version: Version,
    pub pos: Pos,
    pub found: Option<ParenMatch>,
    /// The size of the syntax scan window in bytes (0 when the tree answered or no delimiter was found).
    pub scanned: usize,
    pub epoch: u64,
    /// Match face first, mismatch second.
    pub faces: (Option<FaceId>, Option<FaceId>),
}

/// The delimiter show-paren looks at from `head` and whether its match lies forward.
/// An unescaped closer just before `head` takes precedence over an unescaped opener at it.
pub fn paren_at(syntax: &Syntax<'_>, head: Pos) -> Option<(Range<Pos>, bool)> {
    let before = (head > syntax.begin()).then(|| syntax.prev(head));
    match before {
        Some(at) if syntax.class(at) == Class::Close && !syntax.char_quoted(at) => Some((at..head, false)),
        _ if head < syntax.end() && syntax.class(head) == Class::Open && !syntax.char_quoted(head) => {
            Some((head..syntax.next(head), true))
        }
        _ => None,
    }
}

/// The second result counts bytes in the scan window, zero when the tree supplied the match.
pub fn paren_match(
    syntax: &Syntax<'_>,
    state: Option<&SyntaxState>,
    version: Version,
    head: Pos,
) -> (Option<ParenMatch>, usize) {
    let Some((here, forward)) = paren_at(syntax, head) else {
        return (None, 0);
    };
    if let Some(there) = state.and_then(|s| tree_pair(syntax, s, version, &here, forward)) {
        let found = ParenMatch {
            here,
            there: Some(there),
        };
        return (Some(found), 0);
    }
    let window = if forward {
        here.start..(here.start + SCAN_LIMIT).min(syntax.end())
    } else {
        here.end.saturating_sub(SCAN_LIMIT).max(syntax.begin())..here.end
    };
    // A backward scan over comments resumes from the window's checkpoints, not from its start.
    let scratch = PpssCache::new();
    let narrowed = syntax.narrowed_with(window.clone(), &scratch);
    let there = if forward {
        narrowed
            .scan_lists(here.start, 1, 0, false)
            .ok()
            .flatten()
            .map(|to| syntax.prev(to)..to)
    } else {
        opener_before(&narrowed, &here)
    }
    .filter(|there| syntax.entry(here.start).matching() == syntax.char_at(there.start));
    (Some(ParenMatch { here, there }), window.len())
}

/// Without checkpoints, scanning backward can reparse the window at every comment with
/// unbalanced quotes. One forward parse avoids quadratic work for closers in code.
fn opener_before(syntax: &Syntax<'_>, here: &Range<Pos>) -> Option<Range<Pos>> {
    let state = syntax.parse_partial_sexp(syntax.begin(), here.start);
    if state.in_string_or_comment() {
        let to = syntax.scan_lists(here.end, -1, 0, false).ok().flatten()?;
        return Some(to..syntax.next(to));
    }
    let to = state.innermost_start?;
    Some(to..syntax.next(to))
}

fn tree_pair(
    syntax: &Syntax<'_>,
    state: &SyntaxState,
    version: Version,
    here: &Range<Pos>,
    forward: bool,
) -> Option<Range<Pos>> {
    if !state.is_fresh(version) {
        return None;
    }
    let root = state.tree()?.root();
    let node = root.descendant_for_byte_range(here.start, here.end)?;
    if node.is_named() || node.byte_range() != *here {
        return None;
    }
    let parent = node.parent()?;
    let other = if forward {
        parent.child(parent.child_count().checked_sub(1)?)?
    } else {
        parent.child(0)?
    };
    let matching = syntax.entry(here.start).matching()?;
    let there = other.byte_range();
    let pairs = other.id() != node.id() && !other.is_named() && syntax.char_at(there.start) == Some(matching);
    pairs.then_some(there)
}

#[cfg(test)]
mod tests {
    use ned_lang::syntax::lang::LangSyntax;
    use ned_text::Text;

    use super::*;

    fn find(source: &str, pair: char, pos: Pos) -> Vec<String> {
        let text = Text::from(source);
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let syntax = Syntax::new(&text, &LangSyntax::plain().syntax, &overrides, &cache);
        let mut found: Vec<Range<Pos>> = candidates(&syntax, None, pair_of(pair), pos);
        found.sort_by_key(|r| r.len());
        found.into_iter().map(|r| source[r].to_owned()).collect()
    }

    fn at(marked: &str) -> (String, Pos) {
        let pos = marked.find('|').expect("a marked position");
        (marked.replacen('|', "", 1), pos)
    }

    #[test]
    fn a_multibyte_string_opener_leaves_brackets_on_character_boundaries() {
        let source = "«(x)«";
        let text = Text::from(source);
        let mut def = LangSyntax::plain().syntax.clone();
        def.table.set('«', def.table.get('"'));
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let syntax = Syntax::new(&text, &def, &overrides, &cache);
        assert_eq!(candidates(&syntax, None, pair_of('('), 3), vec![2..5]);
    }

    #[test]
    fn delimiter_candidates_at_point_match_the_surrounding_pairs() {
        let nested = &["(b c)", "(a (b c) d)"];
        let cases: &[(&str, char, &[&str])] = &[
            ("(a (b |c) d)", '(', nested),
            ("(a (b |c) d)", ')', nested),
            ("|(a (b) c)", '(', &["(a (b) c)"]),
            ("f<T>(a -> |b)", '<', &[]),
            (r"(a \( |b)", '(', &[r"(a \( b)"]),
            ("a \"b |c\" d", '"', &["\"b c\""]),
            ("a *b|c* d", '*', &["*bc*"]),
            ("x 'a|' 'b'\n'c'", '\'', &["'a'"]),
            ("(a) |b (c (d)", '(', &[]),
            ("(a) |(b) (c", '(', &["(b)"]),
        ];
        for &(marked, pair, expected) in cases {
            let (source, pos) = at(marked);
            assert_eq!(find(&source, pair, pos), expected, "{pair} in {marked:?}");
        }
    }

    #[test]
    fn checkpoints_give_the_answers_of_a_scan_from_the_start() {
        let mut source = String::new();
        for i in 0..2000 {
            source.push_str(&format!("(f{i} [x] {{y}} ) "));
        }
        source.push_str("((( a (b c) ");
        let text = Text::from(source.as_str());
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let syntax = Syntax::new(&text, &LangSyntax::plain().syntax, &overrides, &cache);
        let checkpoints = PairCheckpoints::new();
        let mut positions: Vec<Pos> = (0..text.len()).step_by(2_003).collect();
        positions.extend([text.len() - 3, text.len() - 6, 8_191, 8_192, 8_193, 16_384]);
        // The second round uses warm checkpoints throughout.
        for round in 0..2 {
            for &pos in &positions {
                for pair in ['(', '[', '{'] {
                    let warm = candidates(&syntax, Some(&checkpoints), pair_of(pair), pos);
                    let cold = candidates(&syntax, None, pair_of(pair), pos);
                    assert_eq!(warm, cold, "{pair} at {pos}, round {round}");
                }
            }
        }
        assert!(
            checkpoints.len() > 4,
            "the scan checkpointed: {}",
            checkpoints.len()
        );
    }

    #[test]
    fn show_paren_prefers_a_closer_before_point_and_caps_its_scan() {
        let shown = |source: &str, head: Pos| {
            let text = Text::from(source);
            let (overrides, cache) = (Overrides::new(), PpssCache::new());
            let syntax = Syntax::new(&text, &LangSyntax::plain().syntax, &overrides, &cache);
            let (found, scanned) = paren_match(&syntax, None, Version(1), head);
            (found.map(|f| (f.here, f.there)), scanned)
        };
        assert_eq!(shown("(a)(b)", 3).0, Some((2..3, Some(0..1))));
        assert_eq!(shown("(a)", 0).0, Some((0..1, Some(2..3))));
        assert_eq!(shown("a b", 1).0, None);
        assert_eq!(
            shown("(a]", 0).0,
            Some((0..1, None)),
            "a wrong closer is a mismatch"
        );
        let (found, scanned) = shown(&format!("({}", "x ".repeat(200_000)), 0);
        assert_eq!(found, Some((0..1, None)), "unbalanced");
        assert!(scanned <= SCAN_LIMIT, "{scanned}");
        let (found, scanned) = shown(&format!("{})", "x ".repeat(200_000)), 400_001);
        assert_eq!(found, Some((400_000..400_001, None)), "unbalanced backward");
        assert!(scanned <= SCAN_LIMIT, "{scanned}");
        assert_eq!(shown(r"a \( b", 3).0, None, "an escaped opener shows nothing");
        assert_eq!(shown(r"a \) b", 4).0, None, "nor an escaped closer");
    }

    #[test]
    fn a_comment_search_stops_at_the_requested_enclosing_pair() {
        let source = format!("/*{}x{}*/", "(".repeat(2_000), ")".repeat(2_000));
        let pos = source.find('x').unwrap();
        let text = Text::from(source.as_str());
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let def = ned_lang::syntax::lang::builtin("c").unwrap();
        let syntax = Syntax::new(&text, &def.syntax, &overrides, &cache);
        let pair = pair_of('(');
        let inner = pos - 1..pos + 2;
        assert_eq!(nearest(&syntax, None, pair, pos, 1, None), vec![inner]);
        let region = pos - 3..pos + 4;
        assert_eq!(nearest(&syntax, None, pair, pos, 1, Some(&region)), vec![region]);
        assert_eq!(candidates(&syntax, None, pair, pos).len(), 2_000);
    }

    #[test]
    fn the_nearest_candidates_hold_the_smallest_ones_of_every_count() {
        let (s, pos) = at("((( a [ (b (c |d) e) ] f ) g");
        let text = Text::from(s.as_str());
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let syntax = Syntax::new(&text, &LangSyntax::plain().syntax, &overrides, &cache);
        let mut all = candidates(&syntax, None, ('(', ')'), pos);
        all.sort_by_key(|r| r.len());
        for count in 1..=4 {
            let mut some = nearest(&syntax, None, ('(', ')'), pos, count, None);
            assert!(some.len() <= count, "no more than asked for: {some:?}");
            some.sort_by_key(|r| r.len());
            assert_eq!(some.get(count - 1), all.get(count - 1), "count {count}");
        }
        let region = pos - 4..pos + 3;
        let enclosing = nearest(&syntax, None, ('(', ')'), pos, 1, Some(&region));
        assert!(
            enclosing
                .iter()
                .any(|r| r.start <= region.start && r.end >= region.end)
        );
    }

    #[test]
    fn openers_that_never_close_are_kept_once() {
        let line = "if a < b: x = 1\n";
        let source = line.repeat(20_000);
        let text = Text::from(source.as_str());
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        let syntax = Syntax::new(&text, &LangSyntax::plain().syntax, &overrides, &cache);
        let checkpoints = PairCheckpoints::new();
        let pos = text.len() - 3;
        let warm = candidates(&syntax, Some(&checkpoints), ('<', '>'), pos);
        assert_eq!(warm, candidates(&syntax, None, ('<', '>'), pos));
        assert!(checkpoints.len() > 30, "{}", checkpoints.len());
        assert!(
            checkpoints.kept_openers() <= 20_000,
            "each open `<` is kept once, not once per checkpoint: {}",
            checkpoints.kept_openers()
        );
    }

    #[test]
    fn checkpoints_follow_the_syntax_they_were_computed_with() {
        // In the standard table `"` delimits a string, which hides its `(`; in the text table it is
        // punctuation.
        let source = format!("\"({}\" (a |b) )", "x".repeat(3 * CHECKPOINT_BYTES));
        let (source, pos) = at(&source);
        let text = Text::from(source.as_str());
        let (overrides, cache, text_cache) = (Overrides::new(), PpssCache::new(), PpssCache::new());
        let standard = Syntax::new(&text, &LangSyntax::plain().syntax, &overrides, &cache);
        let prose_def = SyntaxDef {
            table: ned_lang::syntax::SyntaxTable::with_entries([("\"", ".")]).expect("a descriptor"),
            ignore_comments: false,
            overrides: None,
            fontify: ned_lang::syntax::lang::FontifyTable::default(),
        };
        let prose = Syntax::new(&text, &prose_def, &overrides, &text_cache);
        let checkpoints = PairCheckpoints::new();
        let code = candidates(&standard, Some(&checkpoints), ('(', ')'), pos);
        let again = candidates(&prose, Some(&checkpoints), ('(', ')'), pos);
        assert_eq!(code, candidates(&standard, None, ('(', ')'), pos));
        assert_eq!(
            again,
            candidates(&prose, None, ('(', ')'), pos),
            "not the other table's stacks"
        );
        assert_ne!(code, again);
    }
}
