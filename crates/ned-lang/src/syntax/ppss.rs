// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The resumable scanner ports GNU Emacs's `scan_sexps_forward` from `src/syntax.c`
//! and `font-lock-fontify-syntactically-region`. Fontification needs its own cache.
//! After edits, reuse later checkpoints only if the scan context still matches.

use super::lexical::Lexical;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{CancelToken, Pos};
use ned_text::ChangeSet;

use super::table::{Class, CommentStyle, Entry, Flags};
use super::{Overrides, Syntax};
use crate::def::Fontify;

/// Dense checkpoint spacing in bytes, rounded up to a character boundary.
/// This keeps repeat scans short even on very long lines.
pub const CHECKPOINT_SPAN: Pos = 512;

/// Byte spacing for fontification away from visible ranges in files over 40 MiB.
pub const SPARSE_SPAN: Pos = 16 * 1024;

/// Limit edits per catch-up. Drop checkpoints after the start of the first unchecked group.
pub const FOLLOWED_EDITS: usize = 16;

/// Even small caches can defer this many shifts before rewriting positions.
const MAX_SHIFTS: usize = 32;

/// Lookups apply every pending shift, but rewriting touches every later checkpoint.
/// Allow more pending shifts in larger caches to amortize the rewrite.
const CHECKPOINTS_PER_SHIFT: usize = 512;

/// Rewrite in slices to avoid stalling the core on large files.
const SETTLE_SLICE: usize = 1024;

/// Aim to finish a large rewrite in this many catch-ups.
const SETTLE_CATCH_UPS: usize = 32;

/// Bound the scan per edit group. Leave longer rescans to the background builder.
pub const FOLLOW_SCAN: Pos = 8 * 1024;

/// Bytes to scan between cancellation checks when building checkpoints.
const POLL_BYTES: Pos = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InString {
    Delimited(char),
    /// A string between string fences, which any fence ends.
    Fence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InComment {
    /// The nesting depth of a nestable comment, `None` for a comment that does not nest.
    pub nesting: Option<u32>,
    pub style: CommentStyle,
}

impl InComment {
    pub(super) fn emacs_nesting(self) -> i64 {
        self.nesting.map_or(-1, i64::from)
    }

    pub(super) fn from_emacs(nesting: i64, style: CommentStyle) -> Self {
        Self {
            nesting: u32::try_from(nesting).ok().filter(|&n| n > 0),
            style,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Level {
    /// The start of the last sexp seen at this level (for an enclosing level: its open paren).
    last: Option<Pos>,
    /// The start of the last complete sexp at this level.
    prev: Option<Pos>,
}

impl Level {
    fn map_positions(&mut self, f: impl Fn(Pos) -> Pos) {
        self.last = self.last.map(&f);
        self.prev = self.prev.map(&f);
    }

    fn reaches(&self, from: Pos) -> bool {
        self.last.max(self.prev).is_some_and(|p| p >= from)
    }
}

/// Share enclosing levels across checkpoints. Copying the stack at each checkpoint
/// can take quadratic space when each diff hunk leaves a brace open.
#[derive(Clone, Default)]
struct Levels {
    innermost: Level,
    /// The levels around it, the nearest first; their positions decrease outwards.
    enclosing: Option<Arc<Enclosing>>,
}

struct Enclosing {
    level: Level,
    outer: Option<Arc<Enclosing>>,
}

impl Drop for Enclosing {
    fn drop(&mut self) {
        // One at a time: a chain of many thousand levels would overflow the stack dropping itself.
        let mut outer = self.outer.take();
        while let Some(node) = outer {
            outer = Arc::into_inner(node).and_then(|mut node| node.outer.take());
        }
    }
}

impl fmt::Debug for Enclosing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Enclosing")
            .field("level", &self.level)
            .finish_non_exhaustive()
    }
}

/// Old and new enclosing levels keyed by the old level's address. Keeping the old level alive
/// prevents address reuse while states that shared it pick up the same new level.
type Moved = HashMap<usize, (Arc<Enclosing>, Arc<Enclosing>)>;

fn moved_key(level: &Arc<Enclosing>) -> usize {
    Arc::as_ptr(level) as usize
}

impl Levels {
    fn push(&mut self) {
        let level = std::mem::take(&mut self.innermost);
        self.enclosing = Some(Arc::new(Enclosing {
            level,
            outer: self.enclosing.take(),
        }));
    }

    fn pop(&mut self) {
        if let Some(around) = self.enclosing.take() {
            self.innermost = around.level;
            self.enclosing.clone_from(&around.outer);
        }
    }

    fn enclosing(&self) -> impl Iterator<Item = &Level> {
        std::iter::successors(self.enclosing.as_deref(), |e| e.outer.as_deref()).map(|e| &e.level)
    }

    fn same_open_parens(&self, other: &Self) -> bool {
        let (mut a, mut b) = (self.enclosing.as_ref(), other.enclosing.as_ref());
        loop {
            match (a, b) {
                (None, None) => return true,
                (Some(x), Some(y)) if Arc::ptr_eq(x, y) => return true,
                (Some(x), Some(y)) if x.level.last == y.level.last => {
                    (a, b) = (x.outer.as_ref(), y.outer.as_ref());
                }
                _ => return false,
            }
        }
    }

    /// `f` must preserve positions before `from` so untouched outer levels stay shared.
    /// Reuse mapped levels through `moved`.
    fn map_positions(&mut self, from: Pos, f: impl Fn(Pos) -> Pos, moved: &mut Moved) {
        self.innermost.map_positions(&f);
        let mut path = Vec::new();
        let mut rest = self.enclosing.take();
        while let Some(node) = rest.take() {
            if let Some((_, new)) = moved.get(&moved_key(&node)) {
                rest = Some(Arc::clone(new));
                break;
            }
            if !node.level.reaches(from) {
                rest = Some(node);
                break;
            }
            rest.clone_from(&node.outer);
            path.push(node);
        }
        for old in path.into_iter().rev() {
            let mut level = old.level;
            level.map_positions(&f);
            let new = Arc::new(Enclosing { level, outer: rest });
            moved.insert(moved_key(&old), (old, Arc::clone(&new)));
            rest = Some(new);
        }
        self.enclosing = rest;
    }
}

impl PartialEq for Levels {
    fn eq(&self, other: &Self) -> bool {
        let (mut a, mut b) = (self.enclosing.as_ref(), other.enclosing.as_ref());
        self.innermost == other.innermost
            && loop {
                match (a, b) {
                    (None, None) => break true,
                    (Some(x), Some(y)) if Arc::ptr_eq(x, y) => break true,
                    (Some(x), Some(y)) if x.level == y.level => {
                        (a, b) = (x.outer.as_ref(), y.outer.as_ref());
                    }
                    _ => break false,
                }
            }
    }
}

impl Eq for Levels {}

impl fmt::Debug for Levels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Levels")
            .field("innermost", &self.innermost)
            .field("enclosing", &self.enclosing().collect::<Vec<_>>())
            .finish()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ParseState {
    depth: i64,
    min_depth: i64,
    levels: Levels,
    string: Option<InString>,
    comment: Option<InComment>,
    quoted: bool,
    /// A checkpoint split a symbol whose initial position is still in the current level.
    in_symbol: bool,
    comment_or_string_start: Option<Pos>,
    /// Keep a possible delimiter half or escape across checkpoint boundaries.
    prev_entry: Option<Entry>,
    unmatched_close: bool,
}

impl ParseState {
    pub(super) fn in_string(string: InString) -> Self {
        Self {
            string: Some(string),
            ..Self::default()
        }
    }

    pub(super) fn comment(&self) -> Option<InComment> {
        self.comment
    }

    pub(super) fn string(&self) -> Option<InString> {
        self.string
    }

    pub(super) fn comment_or_string_start(&self) -> Option<Pos> {
        if self.in_construct() {
            self.comment_or_string_start
        } else {
            None
        }
    }

    fn in_construct(&self) -> bool {
        self.string.is_some() || self.comment.is_some()
    }

    /// An edit can move the innermost level's last sexp without changing how the scan continues.
    fn same_context(&self, other: &Self) -> bool {
        self.depth == other.depth
            && self.string == other.string
            && self.comment == other.comment
            && self.quoted == other.quoted
            && self.comment_or_string_start() == other.comment_or_string_start()
            && self.prev_entry == other.prev_entry
            && self.levels.same_open_parens(&other.levels)
    }

    fn map_positions(&mut self, from: Pos, f: impl Fn(Pos) -> Pos, moved: &mut Moved) {
        self.levels.map_positions(from, &f, moved);
        self.comment_or_string_start = self.comment_or_string_start.map(&f);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ppss {
    /// The paren depth; negative after unbalanced closers.
    pub depth: i64,
    pub innermost_start: Option<Pos>,
    /// The start of the last complete sexp before the position.
    pub last_sexp_start: Option<Pos>,
    pub string: Option<InString>,
    pub comment: Option<InComment>,
    /// The position follows a quoting character.
    pub quoted: bool,
    pub min_depth: i64,
    pub comment_or_string_start: Option<Pos>,
    /// The open parens around the position, outermost first.
    pub open_parens: Vec<Pos>,
    /// An unmatched closer can make `innermost_start` disagree with a backward scan.
    pub unmatched_close: bool,
}

impl Ppss {
    pub fn in_string_or_comment(&self) -> bool {
        self.string.is_some() || self.comment.is_some()
    }

    pub(super) fn of(state: &ParseState) -> Self {
        let mut open_parens: Vec<Pos> = state.levels.enclosing().filter_map(|l| l.last).collect();
        open_parens.reverse();
        Self {
            depth: state.depth,
            innermost_start: state.levels.enclosing().next().and_then(|l| l.last),
            last_sexp_start: state.levels.innermost.prev,
            string: state.string,
            comment: state.comment,
            quoted: state.quoted,
            min_depth: state.min_depth,
            comment_or_string_start: state.comment_or_string_start(),
            open_parens,
            unmatched_close: state.unmatched_close,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanState(ParseState);

impl ScanState {
    pub fn depth(&self) -> i64 {
        self.0.depth
    }

    /// The enclosing open brackets, nearest first.
    pub fn open_parens(&self) -> impl Iterator<Item = Pos> + '_ {
        self.0.levels.enclosing().filter_map(|level| level.last)
    }

    pub fn in_construct(&self) -> bool {
        self.0.in_construct()
    }

    pub fn in_comment(&self) -> bool {
        self.0.comment.is_some()
    }

    pub fn construct_start(&self) -> Option<Pos> {
        self.0.comment_or_string_start()
    }

    /// The opener and quote of an ordinary delimited string, and whether the next character is escaped.
    pub fn delimited_string(&self) -> Option<(Pos, char, bool)> {
        let Some(InString::Delimited(quote)) = self.0.string else {
            return None;
        };
        Some((self.construct_start()?, quote, self.0.quoted))
    }

    pub fn ppss(&self) -> Ppss {
        Ppss::of(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegionKind {
    Comment,
    DocComment,
    String,
    Char,
    Escape,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    /// Include literal prefixes and delimiters but exclude a line comment's newline.
    /// A closed raw string splits into three regions around its parentheses.
    pub range: Range<Pos>,
    /// Spans all three regions of a raw string, otherwise equal to `range`.
    pub whole: Range<Pos>,
    pub kind: RegionKind,
    /// Later checkpoints can show that an open construct closes beyond the scan range.
    /// Line comments count as closed even at the end of the scan range.
    pub closed: bool,
}

#[derive(Debug)]
pub struct FontCheckpoints {
    stamp: u64,
    /// The first is the state the build started from.
    states: Vec<(Pos, ParseState)>,
    from_start: bool,
    to_end: bool,
}

impl FontCheckpoints {
    pub fn len(&self) -> usize {
        self.states.len()
    }

    pub fn scanned(&self) -> Pos {
        match (self.states.first(), self.states.last()) {
            (Some((first, _)), Some((last, _))) => last - first,
            _ => 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    pub fn stamp(&self) -> u64 {
        self.stamp
    }
}

/// A pending edit in the coordinates preceding it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shift {
    start: Pos,
    end: Pos,
    delta: isize,
}

impl Shift {
    /// A checkpoint at the edit's start stays before inserted text.
    fn boundary(self, p: Pos) -> Pos {
        if p <= self.start {
            p
        } else {
            p.saturating_add_signed(self.delta)
        }
    }

    /// Where the character at `p`, outside the replaced text, is after the edit.
    fn character(self, p: Pos) -> Pos {
        if p < self.end {
            p
        } else {
            p.saturating_add_signed(self.delta)
        }
    }
}

fn first_moved(shifts: &[Shift]) -> Pos {
    shifts.iter().map(|s| s.end).min().unwrap_or(Pos::MAX)
}

/// Shifts composed into one step function. Step positions refer to the text before any shifts.
/// A position moves by the total delta of the steps at or before it.
#[derive(Debug)]
struct Steps {
    steps: Vec<(Pos, isize)>,
}

impl Steps {
    /// Earlier shifts preserve the order of surviving positions, so each shift moves
    /// a suffix. Find its first original position after accounting for earlier shifts.
    fn of(shifts: &[Shift], keeps: impl Fn(&Shift, Pos) -> bool) -> Self {
        // Each step's own delta, in order.
        let mut own: Vec<(Pos, isize)> = Vec::with_capacity(shifts.len());
        for shift in shifts {
            let mut moved = 0isize;
            let mut from = 0;
            let mut at = None;
            for i in 0..=own.len() {
                let to = own.get(i).map_or(Pos::MAX, |&(p, _)| p);
                let first = first_where(from, to, |p| !keeps(shift, p.saturating_add_signed(moved)));
                if first < to {
                    at = Some(first);
                    break;
                }
                if let Some(&(p, d)) = own.get(i) {
                    from = p;
                    moved += d;
                }
            }
            if let Some(at) = at {
                let i = own.partition_point(|&(p, _)| p < at);
                match own.get_mut(i) {
                    Some(step) if step.0 == at => step.1 += shift.delta,
                    _ => own.insert(i, (at, shift.delta)),
                }
            }
        }
        let mut total = 0isize;
        let steps = own
            .into_iter()
            .map(|(p, d)| {
                total += d;
                (p, total)
            })
            .collect();
        Self { steps }
    }

    fn first(&self) -> Pos {
        self.steps.first().map_or(Pos::MAX, |&(at, _)| at)
    }

    fn apply(&self, p: Pos) -> Pos {
        match self.steps.partition_point(|&(at, _)| at <= p).checked_sub(1) {
            Some(i) => p.saturating_add_signed(self.steps[i].1),
            None => p,
        }
    }
}

/// `pred` must hold on a suffix. Return `to` if it never holds.
fn first_where(from: Pos, to: Pos, pred: impl Fn(Pos) -> bool) -> Pos {
    let (mut lo, mut hi) = (from, to);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pred(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Followed {
    pub kept: usize,
    /// The number of checkpoints discarded, including those inside replaced text.
    pub dropped: usize,
    /// New text position after which the scan context changed or could not be checked.
    pub dropped_from: Option<Pos>,
}

/// Keep this cache on the buffer's thread because even a lookup can add checkpoints.
#[derive(Debug, Default)]
pub struct PpssCache {
    inner: RefCell<Checkpoints>,
}

#[derive(Debug, Default)]
struct Checkpoints {
    stamp: Option<u64>,
    overrides: u64,
    /// A scratch cache starts at the narrowing's left edge.
    anchor: Pos,
    fontify: bool,
    /// Sorted by position, starting at the anchor or the builder's seed. Checkpoint positions and
    /// the positions in their states predate `shifts`. From `settling.next` on, they also predate
    /// the shifts being settled.
    states: Vec<(Pos, ParseState)>,
    settling: Option<Settling>,
    /// Apply these oldest first, after any shifts still being settled.
    shifts: Vec<Shift>,
}

#[derive(Debug)]
struct Settling {
    boundaries: Steps,
    characters: Steps,
    /// The first checkpoint whose positions are not rewritten yet.
    next: usize,
    /// Keep mapped levels for later slices that share them.
    moved: Moved,
}

impl Checkpoints {
    fn position(&self, i: usize) -> Pos {
        let stored = self.states[i].0;
        let settled = match &self.settling {
            Some(settling) if i >= settling.next => settling.boundaries.apply(stored),
            _ => stored,
        };
        self.shifts.iter().fold(settled, |p, s| s.boundary(p))
    }

    fn state(&self, i: usize) -> ParseState {
        let mut state = self.states[i].1.clone();
        if let Some(settling) = self.settling.as_ref().filter(|s| i >= s.next) {
            let characters = &settling.characters;
            state.map_positions(characters.first(), |p| characters.apply(p), &mut Moved::new());
        }
        if !self.shifts.is_empty() {
            state.map_positions(
                first_moved(&self.shifts),
                |p| self.shifts.iter().fold(p, |p, s| s.character(p)),
                &mut Moved::new(),
            );
        }
        state
    }

    fn pending(&self) -> bool {
        self.settling.is_some() || !self.shifts.is_empty()
    }

    fn count_upto(&self, pos: Pos) -> usize {
        if !self.pending() {
            return self.states.partition_point(|&(at, _)| at <= pos);
        }
        let (mut lo, mut hi) = (0, self.states.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.position(mid) <= pos {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn at_or_before(&self, pos: Pos) -> Option<(Pos, ParseState)> {
        let i = self.count_upto(pos).checked_sub(1)?;
        Some((self.position(i), self.state(i)))
    }

    fn validate(&mut self, stamp: u64, generation: u64, anchor: Pos, fontify: bool) {
        if self.stamp != Some(stamp)
            || self.overrides != generation
            || self.anchor != anchor
            || self.fontify != fontify
        {
            self.states.clear();
            self.settling = None;
            self.shifts.clear();
            self.stamp = Some(stamp);
            self.overrides = generation;
            self.anchor = anchor;
            self.fontify = fontify;
        }
        if self.states.is_empty() {
            self.states.push((anchor, ParseState::default()));
        }
    }

    fn extend_to(&mut self, syntax: &Syntax<'_>, pos: Pos) {
        let Some(last) = self.states.len().checked_sub(1) else {
            return;
        };
        if self.position(last) + CHECKPOINT_SPAN >= pos {
            return;
        }
        // New checkpoints use current positions, so the stored ones need the pending shifts first.
        self.flush();
        let (mut at, mut state) = self.states[last].clone();
        while at + CHECKPOINT_SPAN < pos {
            // Any character will do: the state carries a quote or a comment delimiter's first half.
            let next = syntax.chars().ceil_char(at + CHECKPOINT_SPAN);
            if next <= at || next > syntax.len() {
                break;
            }
            state = syntax.scan_state(state, at, next);
            self.states.push((next, state.clone()));
            at = next;
        }
    }

    /// Finish the current rewrite before applying newer shifts. A checkpoint at the
    /// earliest edit stays put because its state refers only to earlier characters.
    fn flush(&mut self) {
        self.settle(usize::MAX);
        if !self.shifts.is_empty() {
            self.start_settling();
            self.settle(usize::MAX);
        }
    }

    /// Finish the previous rewrite first so all stored positions use the same coordinates.
    fn start_settling(&mut self) {
        let shifts = std::mem::take(&mut self.shifts);
        let lowest = shifts.iter().map(|s| s.start).min().unwrap_or(Pos::MAX);
        let next = self.states.partition_point(|&(at, _)| at <= lowest);
        self.settling = Some(Settling {
            boundaries: Steps::of(&shifts, |s, q| q <= s.start),
            characters: Steps::of(&shifts, |s, q| q < s.end),
            next,
            moved: Moved::new(),
        });
    }

    fn settle(&mut self, count: usize) {
        let Some(settling) = &mut self.settling else {
            return;
        };
        let end = settling.next.saturating_add(count).min(self.states.len());
        let characters = &settling.characters;
        for (pos, state) in &mut self.states[settling.next..end] {
            *pos = settling.boundaries.apply(*pos);
            state.map_positions(characters.first(), |p| characters.apply(p), &mut settling.moved);
        }
        settling.next = end;
        if end == self.states.len() {
            self.settling = None;
        }
    }

    /// Coalesce edits inside the last insertion so typing at one place costs one shift.
    fn push_shift(&mut self, shift: Shift) {
        if let Some(last) = self.shifts.last_mut() {
            let written_end = last.end.saturating_add_signed(last.delta);
            // A replacement can leave a checkpoint at written_end. An insertion there must leave
            // it before the inserted text. A pure insertion leaves no checkpoint at its far end.
            let inside = last.start <= shift.start
                && shift.end <= written_end
                && (last.end == last.start || shift.end < written_end);
            if inside {
                last.delta += shift.delta;
                return;
            }
        }
        self.shifts.push(shift);
    }

    fn remove(&mut self, range: Range<usize>) {
        if let Some(settling) = &mut self.settling {
            settling.next = if settling.next >= range.end {
                settling.next - range.len()
            } else {
                settling.next.min(range.start)
            };
        }
        self.states.drain(range);
        if self
            .settling
            .as_ref()
            .is_some_and(|s| s.next >= self.states.len())
        {
            self.settling = None;
        }
    }

    fn truncate(&mut self, keep: usize) {
        let len = self.states.len();
        if keep < len {
            self.remove(keep..len);
        }
    }

    /// Checkpoints inside a construct are consecutive, so its end can be found by
    /// binary search. `start` includes any encoding prefix and raw `R`.
    fn first_out_of(&self, start: Pos, from: Pos) -> usize {
        // The longest prefix before a quote: `u8R`.
        const PREFIX: Pos = 3;
        let inside = |i: usize| {
            self.state(i)
                .comment_or_string_start()
                .is_some_and(|opener| (start..=start + PREFIX).contains(&opener))
        };
        let (mut lo, mut hi) = (self.count_upto(from), self.states.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if inside(mid) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Accumulate new shifts separately while rewriting older ones in slices.
    fn compact(&mut self) {
        if self.settling.is_none()
            && self.shifts.len() > MAX_SHIFTS.max(self.states.len() / CHECKPOINTS_PER_SHIFT)
        {
            self.start_settling();
        }
        self.settle(SETTLE_SLICE.max(self.states.len() / SETTLE_CATCH_UPS));
    }
}

fn growth(edit: &ned_text::Edit) -> isize {
    edit.text.len() as isize - edit.at.len() as isize
}

impl PpssCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Retain the checkpoint at `pos` itself. `stamp` identifies the new text.
    pub fn invalidate_from(&self, pos: Pos, stamp: u64) {
        let mut inner = self.inner.borrow_mut();
        let keep = inner.count_upto(pos);
        inner.truncate(keep);
        inner.stamp = Some(stamp);
    }

    /// Without this update a generation change discards all checkpoints on the next lookup.
    pub fn replace_overrides(&self, old: &Overrides, new: &Overrides) {
        self.adopt_overrides(old.first_difference(new), new.generation());
    }

    /// `from` is the first difference in current text coordinates, or `None` if unchanged.
    pub fn adopt_overrides(&self, from: Option<Pos>, generation: u64) {
        let mut inner = self.inner.borrow_mut();
        if let Some(pos) = from {
            let keep = inner.count_upto(pos);
            inner.truncate(keep);
        }
        inner.overrides = generation;
    }

    pub fn clear(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.states.clear();
        inner.settling = None;
        inner.shifts.clear();
        inner.stamp = None;
    }

    pub fn len(&self) -> usize {
        self.inner.borrow().states.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn reach(&self) -> Option<Pos> {
        let inner = self.inner.borrow();
        let last = inner.states.len().checked_sub(1)?;
        Some(inner.position(last))
    }

    pub fn covers(&self, pos: Pos, within: Pos) -> bool {
        let inner = self.inner.borrow();
        inner
            .count_upto(pos)
            .checked_sub(1)
            .is_some_and(|i| pos - inner.position(i) <= within)
    }

    /// Pass the region start, including any encoding prefix and the `R` of a raw string.
    pub fn construct_ends_after(&self, start: Pos, from: Pos) -> bool {
        let inner = self.inner.borrow();
        inner.first_out_of(start, from) < inner.states.len()
    }

    /// Return the checkpoints bracketing the construct's end, with the state of the earlier one.
    fn around_end(&self, start: Pos, from: Pos) -> Option<((Pos, ParseState), Pos)> {
        let inner = self.inner.borrow();
        let out = inner.first_out_of(start, from);
        let inside = out.checked_sub(1).filter(|_| out < inner.states.len())?;
        Some(((inner.position(inside), inner.state(inside)), inner.position(out)))
    }

    pub fn seed(&self, pos: Pos) -> Option<(Pos, ScanState)> {
        let inner = self.inner.borrow();
        inner.at_or_before(pos).map(|(at, state)| (at, ScanState(state)))
    }

    fn adopt(&self, checkpoints: FontCheckpoints) {
        let mut inner = self.inner.borrow_mut();
        inner.states = checkpoints.states;
        inner.settling = None;
        inner.shifts.clear();
        inner.stamp = Some(checkpoints.stamp);
        inner.overrides = 0;
        inner.anchor = 0;
        inner.fontify = true;
    }

    /// A full unseeded build replaces the cache. Accept a partial build only if its
    /// seed still has the same scan context after the edits. Return `false` if discarded.
    pub fn merge(&self, built: FontCheckpoints, syntax: &Syntax<'_>, changes: &ChangeSet) -> bool {
        if built.from_start && built.to_end {
            self.adopt(built);
            self.follow(syntax, changes);
            return true;
        }
        let carried = PpssCache::new();
        carried.adopt(built);
        carried.follow(syntax, changes);
        let mut theirs = carried.inner.into_inner();
        theirs.flush();
        let Some((seed, seed_state)) = theirs.states.first().cloned() else {
            return false;
        };
        let mut inner = self.inner.borrow_mut();
        if inner.stamp != Some(syntax.text().stamp()) {
            return false;
        }
        let after = inner.count_upto(seed);
        let held = after
            .checked_sub(1)
            .is_some_and(|i| inner.position(i) == seed && inner.state(i).same_context(&seed_state));
        if !held {
            return false;
        }
        inner.flush();
        let last = theirs.states.last().map_or(seed, |(at, _)| *at);
        let upto = inner.states.partition_point(|&(at, _)| at <= last);
        inner
            .states
            .splice(after..upto, theirs.states.into_iter().skip(1));
        true
    }

    /// Check nearby edits together by rescanning to the next surviving checkpoint.
    /// Discard later checkpoints on a context mismatch or an exceeded scan or edit budget.
    /// Edits wholly before a build's seed only shift it here. The buffer cache checks
    /// the context at that seed when merging.
    pub fn follow(&self, syntax: &Syntax<'_>, changes: &ChangeSet) -> Followed {
        let mut inner = self.inner.borrow_mut();
        let before = inner.states.len();
        let current = syntax.text().stamp();
        if inner.states.is_empty() || changes.is_empty() {
            inner.stamp = Some(current);
            return Followed {
                kept: before,
                ..Followed::default()
            };
        }
        let edits = changes.edits();
        let limit = edits.len().min(FOLLOWED_EDITS);
        let (mut delta, mut i) = (0isize, 0);
        let mut dropped_from = None;
        while i < edits.len() {
            // Positions here are those after the edits already carried across, before this one.
            let start = edits[i].at.start.saturating_add_signed(delta);
            if i >= limit {
                dropped_from = Some(start);
                break;
            }
            let first_after = inner.count_upto(start);
            let shift = Shift {
                start,
                end: edits[i].at.end.saturating_add_signed(delta),
                delta: growth(&edits[i]),
            };
            if first_after == inner.states.len() {
                delta += shift.delta;
                i += 1;
                continue;
            }
            if first_after == 0 {
                if shift.end > inner.position(0) {
                    dropped_from = Some(start);
                    break;
                }
                inner.push_shift(shift);
                delta += shift.delta;
                i += 1;
                continue;
            }
            // Each shift uses the positions left by earlier edits in this group.
            let mut group = vec![shift];
            let mut group_delta = shift.delta;
            let mut end = shift.end;
            let mut target = first_after.max(inner.count_upto(end.saturating_sub(1)));
            let mut j = i + 1;
            while let Some(next) = edits.get(j) {
                let next_start = next.at.start.saturating_add_signed(delta);
                if target < inner.states.len() && next_start >= inner.position(target) {
                    break;
                }
                if j >= limit {
                    dropped_from = Some(start);
                    break;
                }
                end = next.at.end.saturating_add_signed(delta);
                group.push(Shift {
                    start: next.at.start.saturating_add_signed(delta + group_delta),
                    end: next.at.end.saturating_add_signed(delta + group_delta),
                    delta: growth(next),
                });
                group_delta += growth(next);
                target = first_after.max(inner.count_upto(end.saturating_sub(1)));
                j += 1;
            }
            if dropped_from.is_some() {
                break;
            }
            let from = first_after - 1;
            if target < inner.states.len() {
                let at = inner.position(from);
                let to = group
                    .iter()
                    .fold(inner.position(target), |p, s| s.boundary(p))
                    .min(syntax.len());
                if to.saturating_sub(at) > FOLLOW_SCAN {
                    dropped_from = Some(start);
                    break;
                }
                let state = inner.state(from);
                let mut expected = inner.state(target);
                expected.map_positions(
                    first_moved(&group),
                    |p| group.iter().fold(p, |p, s| s.character(p)),
                    &mut Moved::new(),
                );
                // A raw string's closing delimiter depends on the spelling of its opener.
                // An unchanged quote position cannot establish that the delimiter survived.
                let edited_raw_opener = expected.string == Some(InString::Fence)
                    && syntax.lexical() == Some(Lexical::Cpp)
                    && expected.comment_or_string_start().is_some_and(|open| {
                        Lexical::Cpp
                            .raw_opener(syntax, open)
                            .is_none_or(|n| start <= (0..=n).fold(open, |pos, _| syntax.next(pos)))
                    });
                if edited_raw_opener || !syntax.scan_state(state, at, to).same_context(&expected) {
                    dropped_from = Some(start);
                    break;
                }
            }
            // Checkpoints inside replaced text have no position in the new text.
            inner.remove(first_after..target);
            for shift in group {
                inner.push_shift(shift);
            }
            delta += group_delta;
            i = j;
        }
        if let Some(from) = dropped_from {
            let keep = inner.count_upto(from);
            inner.truncate(keep);
        }
        inner.compact();
        inner.stamp = Some(current);
        let kept = inner.states.len();
        Followed {
            kept,
            dropped: before.saturating_sub(kept),
            dropped_from,
        }
    }

    fn checkpoint_before(&self, syntax: &Syntax<'_>, pos: Pos) -> (Pos, ParseState) {
        let mut inner = self.inner.borrow_mut();
        let generation = syntax.overrides.generation();
        inner.validate(syntax.text().stamp(), generation, syntax.begin(), syntax.fontify);
        inner.extend_to(syntax, pos);
        inner
            .at_or_before(pos)
            .unwrap_or((syntax.begin(), ParseState::default()))
    }

    fn checkpoint_near(
        &self,
        syntax: &Syntax<'_>,
        pos: Pos,
        within: Pos,
        cancel: Option<&CancelToken>,
    ) -> Option<(Pos, ParseState)> {
        let mut inner = self.inner.borrow_mut();
        let generation = syntax.overrides.generation();
        inner.validate(syntax.text().stamp(), generation, syntax.begin(), syntax.fontify);
        let last = inner.states.len() - 1;
        let reach = inner.position(last);
        if reach < pos && pos - reach <= within {
            if let Some(cancel) = cancel {
                for end in (reach..pos).step_by(POLL_BYTES).skip(1) {
                    inner.extend_to(syntax, end);
                    if cancel.is_cancelled() {
                        return None;
                    }
                }
            }
            inner.extend_to(syntax, pos);
        }
        inner.at_or_before(pos).filter(|(at, _)| pos - at <= within)
    }
}

impl Syntax<'_> {
    /// Inside CRLF use the state at the CR. After resuming from a checkpoint,
    /// `last_sexp_start` and `min_depth` can differ from a full parse.
    pub fn ppss(&self, pos: Pos) -> Ppss {
        let pos = self.char_start(pos.clamp(self.begin(), self.end()));
        let (at, state) = match self.cache {
            Some(cache) => cache.checkpoint_before(self, pos),
            None => (self.begin(), ParseState::default()),
        };
        Ppss::of(&self.scan_state(state, at, pos))
    }

    /// The state at `end` of a parse that starts at top level at `from`.
    pub fn parse_partial_sexp(&self, from: Pos, end: Pos) -> Ppss {
        Ppss::of(&self.scan_state(ParseState::default(), from, end.min(self.end())))
    }

    fn two_char_comment_start(
        &self,
        first: Entry,
        second_pos: Pos,
        end: Pos,
    ) -> Option<(CommentStyle, bool)> {
        if second_pos >= end || !first.has(Flags::COMMENT_START_FIRST) {
            return None;
        }
        let second = self.entry(second_pos);
        second.has(Flags::COMMENT_START_SECOND).then(|| {
            let nested = first.has(Flags::NESTED) || second.has(Flags::NESTED);
            (CommentStyle::of(second.flags(), first.flags()), nested)
        })
    }

    pub(super) fn scan_state(&self, state: ParseState, from: Pos, end: Pos) -> ParseState {
        self.scan(state, from, end, StopAt::Never).state
    }

    pub(super) fn scan_to_comment(&self, state: ParseState, from: Pos, end: Pos) -> ParseState {
        self.scan(state, from, end, StopAt::CommentStart).state
    }

    fn scan(&self, state: ParseState, from: Pos, end: Pos, stop: StopAt) -> Scanned {
        let end = self.char_start(end);
        if self.fontify {
            self.scan_in::<true>(state, from, end, stop)
        } else {
            self.scan_in::<false>(state, from, end, stop)
        }
    }

    /// Two versions of [`Syntax::scan`] keep fontification checks out of the ordinary scan loop.
    fn scan_in<const FONTIFY: bool>(
        &self,
        mut state: ParseState,
        from: Pos,
        end: Pos,
        stop: StopAt,
    ) -> Scanned {
        let mut scan = StateScan::<FONTIFY> {
            syntax: self,
            pos: from,
            end,
            prev_entry: state.prev_entry,
            stop,
            abnormal: false,
            lexical: self.lexical(),
        };
        let start_quoted = std::mem::take(&mut state.quoted);
        state.min_depth = state.depth;
        scan.run(&mut state, start_quoted);
        state.prev_entry = scan
            .prev_entry
            .filter(|e| state.quoted || e.has(Flags::COMMENT_START_FIRST) || e.has(Flags::COMMENT_END_FIRST));
        Scanned {
            state,
            pos: scan.pos,
            abnormal: scan.abnormal,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopAt {
    Never,
    CommentStart,
    /// Just after a comment or string starts, and just after one ends.
    Construct,
}

struct Scanned {
    state: ParseState,
    pos: Pos,
    /// A string ended at a line break instead of its closing quote (fontification mode).
    abnormal: bool,
}

struct StateScan<'s, 'a, const FONTIFY: bool> {
    syntax: &'s Syntax<'a>,
    pos: Pos,
    end: Pos,
    prev_entry: Option<Entry>,
    stop: StopAt,
    abnormal: bool,
    lexical: Option<super::lexical::Lexical>,
}

enum Stop {
    Done,
    /// The end was reached right after a quoting character.
    Quoted,
}

#[derive(Clone, Copy, Debug)]
enum End {
    Closer,
    Line,
}

#[derive(Clone, Copy, Debug)]
enum Closer {
    /// With `line`, an unescaped newline ends the string abnormally.
    Delimited {
        quote: char,
        line: bool,
    },
    Fence,
    Raw(Pos, super::lexical::Lexical),
    /// `>` on its line (an `#include` header name).
    Include,
}

impl<const FONTIFY: bool> StateScan<'_, '_, FONTIFY> {
    fn lexical(&self) -> Option<super::lexical::Lexical> {
        if FONTIFY { self.lexical } else { None }
    }

    fn advance(&mut self) -> Pos {
        let at = self.pos;
        match self.syntax.step(at) {
            Some((_, entry, next)) => self.consume(entry, next),
            None => self.prev_entry = Some(Entry::new(Class::Whitespace)),
        }
        at
    }

    fn consume(&mut self, entry: Entry, next: Pos) {
        self.prev_entry = Some(entry);
        self.pos = next;
    }

    fn at_two_char_comment(&mut self, state: &mut ParseState) -> bool {
        let Some(first) = self.prev_entry else {
            return false;
        };
        let Some((style, nested)) = self.syntax.two_char_comment_start(first, self.pos, self.end) else {
            return false;
        };
        let start = self.syntax.prev(self.pos);
        state.comment = Some(InComment {
            nesting: nested.then_some(1),
            style,
        });
        state.comment_or_string_start = Some(start);
        self.advance();
        // The two characters are used up: neither may combine with what follows.
        self.prev_entry = None;
        true
    }

    fn run(&mut self, state: &mut ParseState, start_quoted: bool) {
        let outcome = self
            .resume(state, start_quoted)
            .and_then(|()| self.main_loop(state));
        if let Err(Stop::Quoted) = outcome {
            state.quoted = true;
        }
    }

    fn resume(&mut self, state: &mut ParseState, start_quoted: bool) -> Result<(), Stop> {
        if state.comment.is_some() {
            return self.in_comment(state);
        }
        if state.string.is_some() {
            if start_quoted {
                if self.pos >= self.end {
                    return Err(Stop::Quoted);
                }
                self.advance();
            }
            return self.in_string(state);
        }
        if start_quoted {
            if self.pos >= self.end {
                return Err(Stop::Quoted);
            }
            self.advance();
            return self.in_symbol(state);
        }
        if std::mem::take(&mut state.in_symbol) {
            return self.in_symbol(state);
        }
        if self.pos < self.end && self.at_two_char_comment(state) {
            return self.enter_comment(state);
        }
        Ok(())
    }

    fn main_loop(&mut self, state: &mut ParseState) -> Result<(), Stop> {
        while self.pos < self.end {
            let at = self.advance();
            if self.pos < self.end && self.at_two_char_comment(state) {
                self.enter_comment(state)?;
                continue;
            }
            let Some(entry) = self.prev_entry else { continue };
            if entry.has(Flags::PREFIX) {
                continue;
            }
            match entry.class() {
                Class::Escape | Class::CharQuote => {
                    level(state).last = Some(at);
                    if self.pos == self.end {
                        return Err(Stop::Quoted);
                    }
                    self.advance();
                    self.in_symbol(state)?;
                }
                Class::Word | Class::Symbol => {
                    level(state).last = Some(at);
                    self.in_symbol(state)?;
                }
                Class::CommentFence => {
                    state.comment = Some(InComment {
                        nesting: None,
                        style: CommentStyle::FENCE,
                    });
                    state.comment_or_string_start = Some(at);
                    self.enter_comment(state)?;
                }
                Class::CommentStart => {
                    state.comment = Some(InComment {
                        nesting: entry.has(Flags::NESTED).then_some(1),
                        style: CommentStyle::of(entry.flags(), Flags::NONE),
                    });
                    state.comment_or_string_start = Some(at);
                    self.enter_comment(state)?;
                }
                Class::Open => {
                    state.depth += 1;
                    level(state).last = Some(at);
                    state.levels.push();
                }
                Class::Close => {
                    state.depth -= 1;
                    state.min_depth = state.min_depth.min(state.depth);
                    state.unmatched_close |= state.depth < 0;
                    state.levels.pop();
                    let level = level(state);
                    level.prev = level.last;
                }
                Class::String | Class::StringFence => {
                    if self.open_string(state, at, entry) {
                        self.enter_string(state)?;
                    }
                }
                Class::Punct if FONTIFY && self.include_opener(at) => {
                    state.comment_or_string_start = Some(at);
                    level(state).last = Some(at);
                    state.string = Some(InString::Fence);
                    self.enter_string(state)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// A digit separator can look like an opening quote. Return `false` in that case.
    fn open_string(&mut self, state: &mut ParseState, at: Pos, entry: Entry) -> bool {
        let c = self.syntax.char_at(at);
        let mut string = match (entry.class(), c) {
            (Class::String, Some(c)) => InString::Delimited(c),
            _ => InString::Fence,
        };
        if let Some(lexical) = self.lexical() {
            match c {
                Some('\'') if lexical.digit_separator(self.syntax, at) => return false,
                Some('"') if lexical.raw_opener(self.syntax, at).is_some() => string = InString::Fence,
                _ => {}
            }
        }
        state.comment_or_string_start = Some(at);
        level(state).last = Some(at);
        state.string = Some(string);
        true
    }

    fn include_opener(&self, at: Pos) -> bool {
        self.lexical().is_some_and(|lexical| {
            self.syntax.char_at(at) == Some('<') && lexical.include_opener(self.syntax, at)
        })
    }

    fn enter_string(&mut self, state: &mut ParseState) -> Result<(), Stop> {
        if self.stop == StopAt::Construct {
            return Err(Stop::Done);
        }
        self.in_string(state)
    }

    fn in_symbol(&mut self, state: &mut ParseState) -> Result<(), Stop> {
        while self.pos < self.end {
            if self.at_two_char_comment(state) {
                return self.enter_comment(state);
            }
            let Some((_, entry, next)) = self.syntax.step(self.pos) else {
                break;
            };
            match entry.class() {
                Class::CharQuote | Class::Escape => {
                    self.consume(entry, next);
                    if self.pos == self.end {
                        return Err(Stop::Quoted);
                    }
                    self.advance();
                }
                Class::Word | Class::Symbol | Class::Prefix => self.consume(entry, next),
                _ => break,
            }
        }
        state.in_symbol = self.pos == self.end;
        let level = level(state);
        level.prev = level.last;
        Ok(())
    }

    fn enter_comment(&mut self, state: &mut ParseState) -> Result<(), Stop> {
        if self.stop != StopAt::Never {
            return Err(Stop::Done);
        }
        self.in_comment(state)
    }

    fn in_comment(&mut self, state: &mut ParseState) -> Result<(), Stop> {
        let Some(comment) = state.comment else {
            return Ok(());
        };
        // Entering at the very start of the text, no previous character may close the comment.
        let prev = if self.pos == 0 { None } else { self.prev_entry };
        match self
            .syntax
            .forw_comment(self.pos, self.end, comment.emacs_nesting(), comment.style, prev)
        {
            Ok(after) => {
                self.pos = after;
                state.comment = None;
                state.comment_or_string_start = None;
                self.prev_entry = None;
                self.after_construct()
            }
            Err(unclosed) => {
                self.pos = unclosed.stop;
                state.comment = Some(InComment::from_emacs(unclosed.nesting, comment.style));
                self.prev_entry = unclosed.last;
                match unclosed.last.map(Entry::class) {
                    Some(Class::Escape | Class::CharQuote) => Err(Stop::Quoted),
                    _ => Err(Stop::Done),
                }
            }
        }
    }

    fn after_construct(&self) -> Result<(), Stop> {
        if self.stop == StopAt::Construct {
            Err(Stop::Done)
        } else {
            Ok(())
        }
    }

    fn closer(&self, state: &ParseState, string: InString) -> Closer {
        let lexical = self.lexical();
        match string {
            InString::Delimited(quote) => Closer::Delimited {
                quote,
                line: FONTIFY && self.syntax.def.fontify.newline_ends_strings,
            },
            InString::Fence => match (lexical, state.comment_or_string_start) {
                (Some(lexical), Some(open)) => match self.syntax.char_at(open) {
                    Some('"') => Closer::Raw(open, lexical),
                    Some('<') => Closer::Include,
                    _ => Closer::Fence,
                },
                _ => Closer::Fence,
            },
        }
    }

    /// In fontification an unescaped newline ends ordinary C-family strings.
    /// Any newline ends a header name. Raw strings require their own delimiter.
    fn in_string(&mut self, state: &mut ParseState) -> Result<(), Stop> {
        let Some(string) = state.string else { return Ok(()) };
        let syntax = self.syntax;
        // A loop per closer lets ordinary scans test only what their strings need.
        let end = match self.closer(state, string) {
            Closer::Delimited { quote, line: false } => self.through_string(true, |_, c, class| {
                (c == quote && class == Class::String).then_some(End::Closer)
            }),
            Closer::Delimited { quote, line: true } => self.through_string(true, |_, c, class| match c {
                '\n' => Some(End::Line),
                _ => (c == quote && class == Class::String).then_some(End::Closer),
            }),
            Closer::Fence => self.through_string(true, |_, _, class| {
                (class == Class::StringFence).then_some(End::Closer)
            }),
            Closer::Raw(open, lexical) => self.through_string(false, |at, c, _| {
                (c == '"' && lexical.raw_closer(syntax, open, at)).then_some(End::Closer)
            }),
            Closer::Include => self.through_string(false, |_, c, _| match c {
                '\n' => Some(End::Line),
                '>' => Some(End::Closer),
                _ => None,
            }),
        }?;
        state.string = None;
        state.comment_or_string_start = None;
        match end {
            End::Closer => {
                let level = level(state);
                level.prev = level.last;
                self.advance();
            }
            // Leave the newline unconsumed so the outer scan can process it.
            End::Line => self.abnormal = true,
        }
        self.after_construct()
    }

    #[inline]
    fn through_string(
        &mut self,
        escapes: bool,
        ends: impl Fn(Pos, char, Class) -> Option<End>,
    ) -> Result<End, Stop> {
        loop {
            if self.pos >= self.end {
                return Err(Stop::Done);
            }
            let Some((c, entry, next)) = self.syntax.step(self.pos) else {
                return Err(Stop::Done);
            };
            let class = entry.class();
            if let Some(end) = ends(self.pos, c, class) {
                return Ok(end);
            }
            self.consume(entry, next);
            if escapes && matches!(class, Class::CharQuote | Class::Escape) {
                if self.pos >= self.end {
                    return Err(Stop::Quoted);
                }
                self.advance();
            }
        }
    }
}

fn level(state: &mut ParseState) -> &mut Level {
    &mut state.levels.innermost
}

impl Syntax<'_> {
    /// Return `None` if resuming from the nearest checkpoint (or the start without
    /// a cache) would require scanning more than `within` bytes.
    pub fn fontify_state(&self, pos: Pos, within: Pos) -> Option<ScanState> {
        self.state_while(pos, within, None)
    }

    pub(crate) fn state_while(
        &self,
        pos: Pos,
        within: Pos,
        cancel: Option<&CancelToken>,
    ) -> Option<ScanState> {
        let pos = self.char_start(pos.clamp(self.begin(), self.end()));
        let (at, state) = match self.cache {
            Some(cache) => cache.checkpoint_near(self, pos, within, cancel)?,
            None if pos - self.begin() <= within => (self.begin(), ParseState::default()),
            None => return None,
        };
        Some(ScanState(self.scan_state(state, at, pos)))
    }

    pub fn fontify_from(&self, start: &ScanState, from: Pos, to: Pos) -> ScanState {
        let from = self.char_start(from.clamp(self.begin(), self.end()));
        ScanState(self.scan_state(start.0.clone(), from, to.clamp(from, self.end())))
    }

    pub(super) fn char_start(&self, pos: Pos) -> Pos {
        let pos = self.chars.snap(pos);
        let text = self.text();
        if pos >= text.len() || text.rope().byte(pos) & 0xC0 != 0x80 {
            pos.min(text.len())
        } else {
            text.floor_char_boundary(pos)
        }
    }

    /// Enter a construct identified by the tree. An edit may have removed its opener.
    pub fn opened(&self, start: Pos) -> Option<ScanState> {
        // An encoding prefix and a raw string's `R` can precede the opening quote.
        const PREFIX: Pos = 4;
        let end = (start + PREFIX + 4).min(self.end());
        let scanned = self.scan(ParseState::default(), start, end, StopAt::Construct);
        let state = scanned.state;
        let opener = state.comment_or_string_start()?;
        let prefixed = opener <= start + PREFIX
            && self
                .chars()
                .string(start, opener)
                .chars()
                .all(|c| c.is_ascii_alphanumeric());
        prefixed.then_some(ScanState(state))
    }

    /// Resume at `range.start` and return the state at its end. Only closed literals
    /// contribute escapes. Omit strings ended abnormally by a newline.
    pub fn syntactic_regions(
        &self,
        range: Range<Pos>,
        start: &ScanState,
        fontify: &Fontify,
        out: &mut Vec<Region>,
    ) -> ScanState {
        let end = self.char_start(range.end.min(self.end()));
        let mut state = start.0.clone();
        let mut pos = self.char_start(range.start.min(end));
        loop {
            if !state.in_construct() {
                if pos >= end {
                    break;
                }
                let scanned = self.scan(state, pos, end, StopAt::Construct);
                state = scanned.state;
                pos = scanned.pos;
                if !state.in_construct() {
                    continue;
                }
            }
            let opener = state.comment_or_string_start.unwrap_or(pos);
            let kind = self.kind_of(&state, opener, fontify);
            let line = state.comment.is_some_and(|c| self.is_line_comment(c));
            let from = if matches!(kind, RegionKind::String | RegionKind::Char) {
                opener - self.lexical().map_or(0, |l| l.prefix_len(self, opener))
            } else {
                opener
            };
            let delimited = matches!(state.string, Some(InString::Delimited(_)));
            let scanned = self.scan(state, pos, end, StopAt::Construct);
            state = scanned.state;
            pos = scanned.pos;
            if scanned.abnormal {
                continue;
            }
            if state.in_construct() {
                out.push(Region {
                    range: from..end,
                    whole: from..end,
                    kind,
                    closed: line,
                });
                break;
            }
            let close = if line && self.chars.before(pos) == Some('\n') {
                self.prev(pos)
            } else {
                pos
            };
            match self.raw_parens(opener, close) {
                // tree-sitter paints a raw string's parentheses as brackets, not as the string.
                Some((open, shut)) => {
                    for range in [from..open, open + 1..shut, shut + 1..close] {
                        out.push(Region {
                            range,
                            whole: from..close,
                            kind,
                            closed: true,
                        });
                    }
                }
                None => out.push(Region {
                    range: from..close,
                    whole: from..close,
                    kind,
                    closed: true,
                }),
            }
            if delimited {
                self.escapes(opener..close, range.start, fontify, out);
            }
        }
        ScanState(state)
    }

    fn kind_of(&self, state: &ParseState, opener: Pos, fontify: &Fontify) -> RegionKind {
        match state.string {
            Some(InString::Delimited(quote)) if Some(quote) == fontify.char_quote => RegionKind::Char,
            Some(_) => RegionKind::String,
            None if self.starts_with_any(opener, &fontify.doc_prefixes) => RegionKind::DocComment,
            None => RegionKind::Comment,
        }
    }

    fn starts_with_any(&self, pos: Pos, prefixes: &[std::sync::Arc<str>]) -> bool {
        prefixes.iter().any(|prefix| {
            let mut at = pos;
            prefix.chars().all(|c| {
                let same = self.char_at(at) == Some(c);
                at = self.next(at);
                same
            })
        })
    }

    fn raw_parens(&self, quote: Pos, close: Pos) -> Option<(Pos, Pos)> {
        let len = self.lexical()?.raw_opener(self, quote)?;
        let open = (0..=len).fold(quote, |at, _| self.next(at));
        let shut = (0..len + 2).fold(close, |at, _| self.prev(at));
        (shut > open).then_some((open, shut))
    }

    fn is_line_comment(&self, comment: InComment) -> bool {
        let newline = self.def.table.get('\n');
        newline.class() == Class::CommentEnd
            && CommentStyle::of(newline.flags(), Flags::NONE) == comment.style
    }

    /// Appends matching escapes that reach the scan, including one crossing its first byte.
    fn escapes(&self, literal: Range<Pos>, scan_start: Pos, fontify: &Fontify, out: &mut Vec<Region>) {
        let Some(pattern) = &fontify.escape else {
            return;
        };
        let has_escape = self
            .text()
            .chunks(literal.clone())
            .any(|chunk| chunk.as_bytes().contains(&b'\\'));
        if !has_escape {
            return;
        }
        // A checkpoint can resume near the closing quote of a huge literal. Keep the input
        // on the rope and retain only the matches that can paint this part of it.
        let slice = self.text().rope().byte_slice(literal.clone());
        let input = regex_cursor::Input::new(slice);
        for m in pattern
            .find_iter(input)
            .filter(|m| literal.start + m.end() > scan_start)
        {
            let range = literal.start + m.start()..literal.start + m.end();
            out.push(Region {
                whole: range.clone(),
                range,
                kind: RegionKind::Escape,
                closed: true,
            });
        }
    }

    /// Run on the CPU pool. `dense` must contain sorted view ranges.
    /// Use `sparse` spacing away from those views.
    pub fn build_checkpoints(
        &self,
        seed: Option<(Pos, ScanState)>,
        end: Pos,
        sparse: Option<Pos>,
        dense: &[Range<Pos>],
        cancel: &CancelToken,
    ) -> Option<FontCheckpoints> {
        let from_start = seed.is_none();
        let (mut at, mut state) = seed.map_or((self.begin(), ParseState::default()), |(at, s)| (at, s.0));
        let end = end.min(self.end());
        let mut states = vec![(at, state.clone())];
        let mut polled = at;
        let mut ranges = dense.iter().peekable();
        loop {
            while ranges.next_if(|r| r.end <= at).is_some() {}
            let near_view = ranges.peek().is_some_and(|r| r.start <= at + SPARSE_SPAN);
            let span = match sparse {
                Some(span) if !near_view => span,
                _ => CHECKPOINT_SPAN,
            };
            let next = self.chars().ceil_char(at + span);
            if next <= at || next > end {
                break;
            }
            state = self.scan_state(state, at, next);
            states.push((next, state.clone()));
            at = next;
            if at - polled >= POLL_BYTES {
                if cancel.is_cancelled() {
                    return None;
                }
                polled = at;
            }
        }
        Some(FontCheckpoints {
            stamp: self.text().stamp(),
            states,
            from_start,
            to_end: end >= self.end(),
        })
    }

    /// Budget `within` bytes per scan. If scanning from `pos` falls short, try the
    /// gap between the last checkpoint inside the construct and the first outside.
    pub fn construct_end(&self, state: &ScanState, pos: Pos, within: Pos) -> Option<Pos> {
        let start = state.0.comment_or_string_start()?;
        let end_from = |state: ParseState, from: Pos, to: Pos| {
            let scanned = self.scan(state, from, to, StopAt::Construct);
            (!scanned.state.in_construct()).then_some(scanned.pos)
        };
        let pos = self.char_start(pos);
        if let Some(end) = end_from(state.0.clone(), pos, pos.saturating_add(within).min(self.end())) {
            return Some(end);
        }
        let cache = self.cache?;
        let ((at, inside), out) = cache.around_end(start, pos).or_else(|| {
            // The closing delimiter may follow the final checkpoint in the file.
            let (at, state) = cache.seed(self.end())?;
            (at >= pos && state.construct_start() == Some(start)).then_some(((at, state.0), self.end()))
        })?;
        (out - at <= within).then(|| end_from(inside, at, out)).flatten()
    }
}

#[cfg(test)]
mod tests {
    use ned_text::{ChangeSet, Text};

    use super::*;
    use crate::syntax::lang::SyntaxDef;
    use crate::syntax::{Overrides, Syntax};

    fn c_def() -> SyntaxDef {
        crate::syntax::lang::builtin("c").unwrap().syntax.clone()
    }

    #[test]
    fn a_narrowed_view_keeps_its_checkpoints_from_its_start() {
        let def = c_def();
        let unit = "f(a, \"s)\", /* ( */ b) {\n  // )\n  g(x[1]);\n}\n";
        let text = Text::from(unit.repeat(400).as_str());
        let (cache, scratch) = (PpssCache::new(), PpssCache::new());
        let overrides = Overrides::new();
        let syntax = Syntax::new(&text, &def, &overrides, &cache);
        let bounds = 1_000..text.len() - 1_000;
        let plain = syntax.narrowed(bounds.clone());
        let cached = syntax.narrowed_with(bounds.clone(), &scratch);
        for pos in (bounds.start..bounds.end).step_by(331) {
            let (mut a, mut b) = (plain.ppss(pos), cached.ppss(pos));
            a.last_sexp_start = None;
            b.last_sexp_start = None;
            a.min_depth = 0;
            b.min_depth = 0;
            assert_eq!(a, b, "at {pos}");
        }
        assert!(scratch.len() > 5, "the checkpoints are the narrowing's own");
        assert!(cache.is_empty(), "the buffer's cache is untouched");
        let other = syntax.narrowed_with(2_000..3_000, &scratch);
        other.ppss(2_900);
        assert!(
            scratch.len() <= 3,
            "another narrowing starts the scratch cache over"
        );
    }

    #[test]
    fn checkpoints_anywhere_on_a_line_resume_exactly() {
        let def = c_def();
        let overrides = Overrides::new();
        let unit = "f(a, \"s\\\"x)\", /* ( */ b, '(', x[1]) /**/ ";
        for source in [unit.repeat(400), format!("{}\r\n", unit).repeat(400)] {
            let text = Text::from(source.as_str());
            let cache = PpssCache::new();
            let syntax = Syntax::new(&text, &def, &overrides, &cache);
            let mut pos = 0;
            while pos < text.len() {
                let mut cached = syntax.ppss(pos);
                let mut full = syntax.parse_partial_sexp(0, pos);
                cached.last_sexp_start = None;
                full.last_sexp_start = None;
                cached.min_depth = 0;
                full.min_depth = 0;
                assert_eq!(cached, full, "at {pos}");
                pos = syntax.next(pos + 6);
            }
            assert!(cache.len() > text.len() / CHECKPOINT_SPAN / 2);
        }
    }

    fn cpp() -> (SyntaxDef, crate::def::Fontify) {
        let languages = crate::Languages::builtin().expect("the built-in languages");
        let def = languages
            .get(languages.by_name("cpp").expect("C++"))
            .expect("defined");
        (def.syntax.syntax.clone(), (*def.fontify).clone())
    }

    fn regions(source: &str) -> Vec<(String, RegionKind, bool)> {
        let (def, fontify) = cpp();
        let text = Text::from(source);
        let overrides = Overrides::new();
        let syntax = Syntax::fontifying(&text, &def, &overrides, None);
        let mut out = Vec::new();
        syntax.syntactic_regions(0..text.len(), &ScanState::default(), &fontify, &mut out);
        out.into_iter()
            .map(|r| {
                (
                    syntax.chars().string(r.range.start, r.range.end),
                    r.kind,
                    r.closed,
                )
            })
            .collect()
    }

    fn levels_held(cache: &PpssCache) -> (usize, usize) {
        let inner = cache.inner.borrow();
        let mut seen = std::collections::HashSet::new();
        for (_, state) in &inner.states {
            let mut level = state.levels.enclosing.as_ref();
            while let Some(l) = level.filter(|l| seen.insert(moved_key(l))) {
                level = l.outer.as_ref();
            }
        }
        (seen.len(), inner.states.len())
    }

    #[test]
    fn checkpoints_of_parens_that_never_close_hold_each_level_once() {
        // Each hunk leaves a brace open. The checkpoints share one level per open brace and
        // each holds at most one extra level of its own (inside `new(1)`).
        let (def, _) = cpp();
        let unit = "@@ -1,6 +1,7 @@ fn a() {\n+    new(1);\n";
        let opened = 20_000;
        let mut text = Text::from(unit.repeat(opened).as_str());
        let overrides = Overrides::new();
        let cache = PpssCache::new();
        let syntax = Syntax::new(&text, &def, &overrides, &cache);
        assert_eq!(syntax.ppss(text.len()).depth, opened as i64);
        let (held, checkpoints) = levels_held(&cache);
        assert!(checkpoints > 1000, "dense checkpoints");
        assert!(held <= opened + checkpoints, "{held} levels");
        // Moving every level must preserve sharing when the cache rewrites positions.
        let cache = PpssCache::new();
        let built = Syntax::fontifying(&text, &def, &overrides, None)
            .build_checkpoints(None, usize::MAX, None, &[], &CancelToken::never())
            .expect("built");
        cache.adopt(built);
        let mut b = ChangeSet::builder(text.len());
        b.insert(0, "x ");
        let changes = b.build();
        changes.apply(&mut text);
        let syntax = Syntax::fontifying(&text, &def, &overrides, Some(&cache));
        assert_eq!(cache.follow(&syntax, &changes).dropped_from, None);
        {
            let mut inner = cache.inner.borrow_mut();
            inner.start_settling();
            inner.settle(usize::MAX);
        }
        let (held, checkpoints) = levels_held(&cache);
        assert!(checkpoints > 1000, "dense checkpoints");
        assert!(held <= opened + checkpoints, "{held} levels");
        let fresh = Syntax::fontifying(&text, &def, &overrides, None);
        let inner = cache.inner.borrow();
        for i in (0..inner.states.len()).step_by(97) {
            let (at, state) = (inner.position(i), inner.state(i));
            let full = fresh.fontify_state(at, usize::MAX).expect("from the start");
            assert!(state.same_context(&full.0), "checkpoint {i} at {at}");
        }
    }

    #[test]
    fn a_state_hundreds_of_thousands_of_levels_deep_is_dropped_without_overflowing() {
        let def = c_def();
        let text = Text::from("(".repeat(300_000).as_str());
        let overrides = Overrides::new();
        let cache = PpssCache::new();
        let syntax = Syntax::new(&text, &def, &overrides, &cache);
        let state = syntax.ppss(text.len());
        assert_eq!((state.depth, state.open_parens.len()), (300_000, 300_000));
        assert_eq!(state.innermost_start, Some(299_999));
        drop(cache);
    }

    #[test]
    fn checkpoints_follow_many_edits_and_catch_ups() {
        let (def, _) = cpp();
        let unit = "int f(int a) {\n  g(a, \"(\"); /* ) */\n}\n";
        let mut text = Text::from(unit.repeat(800).as_str());
        let overrides = Overrides::new();
        let cache = PpssCache::new();
        let built = Syntax::fontifying(&text, &def, &overrides, None)
            .build_checkpoints(None, usize::MAX, None, &[], &CancelToken::never())
            .expect("built");
        cache.adopt(built);
        for round in 0..(MAX_SHIFTS + 8) {
            let mut b = ChangeSet::builder(text.len());
            let line = u32::try_from(round).expect("few rounds");
            // Mix nearby edits that can share a rescan with distant ones.
            for at in [1 + line, 2 + line, 300 + 3 * line, 700 + line].map(|l| text.line_range(l).start) {
                b.insert(at, "x ");
            }
            let changes = b.build();
            changes.apply(&mut text);
            let syntax = Syntax::fontifying(&text, &def, &overrides, Some(&cache));
            let followed = cache.follow(&syntax, &changes);
            assert_eq!(followed.dropped_from, None, "round {round}");
            let fresh = Syntax::fontifying(&text, &def, &overrides, None);
            let inner = cache.inner.borrow();
            for i in 0..inner.states.len() {
                let (at, state) = (inner.position(i), inner.state(i));
                let full = fresh.fontify_state(at, usize::MAX).expect("from the start");
                assert!(
                    state.same_context(&full.0),
                    "round {round}, checkpoint {i} at {at}"
                );
            }
        }
        let syntax = Syntax::fontifying(&text, &def, &overrides, Some(&cache));
        let fresh = Syntax::fontifying(&text, &def, &overrides, None);
        for pos in (0..text.len()).step_by(733) {
            let pos = text.floor_char_boundary(pos);
            let cached = syntax
                .fontify_state(pos, CHECKPOINT_SPAN * 2)
                .expect("a near checkpoint");
            let full = fresh.fontify_state(pos, usize::MAX).expect("from the start");
            assert!(cached.0.same_context(&full.0), "at {pos}");
        }
    }

    #[test]
    fn composed_shifts_move_positions_as_the_shifts_do() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..200 {
            let shifts: Vec<Shift> = (0..1 + next(40))
                .map(|_| {
                    let start = next(1_000);
                    Shift {
                        start,
                        end: start,
                        delta: 1 + next(5) as isize,
                    }
                })
                .collect();
            let boundaries = Steps::of(&shifts, |s, q| q <= s.start);
            let characters = Steps::of(&shifts, |s, q| q < s.end);
            for p in 0..1_100 {
                assert_eq!(
                    boundaries.apply(p),
                    shifts.iter().fold(p, |p, s| s.boundary(p)),
                    "boundary {p}"
                );
                assert_eq!(
                    characters.apply(p),
                    shifts.iter().fold(p, |p, s| s.character(p)),
                    "character {p}"
                );
            }
        }
        let shifts = [
            Shift {
                start: 100,
                end: 200,
                delta: -100,
            },
            Shift {
                start: 50,
                end: 50,
                delta: 3,
            },
            Shift {
                start: 103,
                end: 103,
                delta: 7,
            },
        ];
        let boundaries = Steps::of(&shifts, |s, q| q <= s.start);
        for p in (0..=100).chain(200..400) {
            assert_eq!(
                boundaries.apply(p),
                shifts.iter().fold(p, |p, s| s.boundary(p)),
                "at {p}"
            );
        }
    }

    #[test]
    fn comment_scans_stop_before_partial_characters() {
        let (def, _) = cpp();
        for tail in ["", "*/"] {
            for ch in ["é", "\r\n"] {
                let text = Text::from(format!("/*{}{ch}{tail}", "x".repeat(4095)).as_str());
                let overrides = Overrides::new();
                let s = Syntax::fontifying(&text, &def, &overrides, None);
                let state = s.opened(0).unwrap();
                assert_eq!(s.construct_end(&state, 2, 4096), None);
                assert!(s.parse_partial_sexp(0, 4098).comment.is_some());
                assert_eq!(s.narrowed(0..4098).forward_comment(0, 1).0, 4097);
                assert_eq!(
                    s.construct_end(&state, 2, 4100),
                    (!tail.is_empty()).then_some(text.len())
                );
            }
        }
    }

    #[test]
    fn raw_parentheses_only_split_raw_strings_on_character_boundaries() {
        let parts = |s| regions(s).into_iter().map(|r| r.0).collect::<Vec<_>>();
        assert_eq!(parts("R/*(hi)*/"), ["/*(hi)*/"]);
        assert_eq!(parts("R\"é(hi)é\""), ["R\"é", "hi", "é\""]);
        assert!(regions(".1'234").is_empty());
    }

    #[test]
    fn changed_raw_delimiter_invalidates_the_old_closer() {
        let (def, _) = cpp();
        let mut text = Text::from(format!("R\"a({})a\"{}", "x".repeat(1600), " ".repeat(2000)).as_str());
        let overrides = Overrides::new();
        let cache = PpssCache::new();
        let old = Syntax::fontifying(&text, &def, &overrides, None);
        cache.adopt(
            old.build_checkpoints(None, usize::MAX, None, &[], &CancelToken::never())
                .unwrap(),
        );
        let mut edit = ChangeSet::builder(text.len());
        edit.replace(2..3, "b");
        let edit = edit.build();
        edit.apply(&mut text);
        let s = Syntax::fontifying(&text, &def, &overrides, Some(&cache));
        cache.follow(&s, &edit);
        assert!(s.fontify_state(text.len(), text.len()).unwrap().in_construct());
    }
}
