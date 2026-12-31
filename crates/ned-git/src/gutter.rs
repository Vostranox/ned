// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Gutter diffs compare the buffer with `HEAD` for marks and the index for staging.
//! Reuse interned base lines and diff only the changed middle with imara-diff's Myers
//! algorithm to stay within the 3 ms budget in `tests/bench_gutter.rs`.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use gix::diff::blob::{Algorithm, Diff, IndentHeuristic, IndentLevel, Token};
use ned_base::{CancelToken, Cancelled};
use ned_text::{ChangeSet, Eol, Text};
use tokio_util::bytes::Bytes;

use crate::eol::{Clean, strip_crlf, stripped};

pub const CONTEXT: u32 = 3;

/// The tab width git's indent heuristic measures indentation with.
const TAB_WIDTH: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HunkKind {
    Added,
    Removed,
    Changed,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GutterHunk {
    pub kind: HunkKind,
    /// Its lines in the buffer (0-based, end exclusive; empty for a removal).
    pub lines: Range<u32>,
    pub base_lines: Range<u32>,
}

impl GutterHunk {
    /// Mark removals on the following line, or the last line at EOF.
    pub fn marked(&self, line_count: u32) -> Range<u32> {
        if self.lines.is_empty() {
            let at = self.lines.start.min(line_count.saturating_sub(1));
            at..at + 1
        } else {
            self.lines.clone()
        }
    }

    pub fn covers(&self, line: u32, line_count: u32) -> bool {
        self.marked(line_count).contains(&line)
    }
}

/// For repeated edits use [`Base::diff`] to avoid interning the entire base each time.
pub fn diff(base: &[u8], now: &Text) -> Vec<GutterHunk> {
    Base::new(Bytes::copy_from_slice(base)).diff(now)
}

pub fn hunk_patch(path: &str, base: &[u8], now: &Text, hunk: &GutterHunk, reverse: bool) -> Bytes {
    Lines::of(Bytes::copy_from_slice(base)).patch(path, now, hunk, reverse)
}

pub fn hunk_at(hunks: &[GutterHunk], line: u32, line_count: u32) -> Option<usize> {
    let after = hunks.partition_point(|h| h.marked(line_count).end <= line);
    hunks
        .get(after)
        .filter(|h| h.covers(line, line_count))
        .map(|_| after)
}

/// An empty range meets either boundary. Hunks from one diff always have a common line between them.
pub fn meet(a: &Range<u32>, b: &Range<u32>) -> bool {
    if a.is_empty() || b.is_empty() {
        a.start <= b.end && b.start <= a.end
    } else {
        a.start < b.end && b.start < a.end
    }
}

/// Locate a hunk against `HEAD` in the index using both neighbouring lines. If either
/// neighbour is missing or the two diffs disagree on its position, editing the index
/// could change lines outside the hunk.
pub fn copy_lines(
    hunk: &GutterHunk,
    unstaged: &[GutterHunk],
    staged: &[GutterHunk],
    head_count: u32,
    copy_count: u32,
) -> Option<Range<u32>> {
    let neighbour = |line: u32, base_line: u32| {
        let from_text = counterpart(unstaged, |h| (&h.lines, &h.base_lines), line)?;
        let from_head = counterpart(staged, |h| (&h.base_lines, &h.lines), base_line)?;
        (from_text == from_head).then_some(from_text)
    };
    let (lines, base) = (&hunk.lines, &hunk.base_lines);
    // The texts share the lines before their first hunk and those after their last.
    let start = match (lines.start.checked_sub(1), base.start.checked_sub(1)) {
        (Some(line), Some(base_line)) => neighbour(line, base_line)? + 1,
        _ => 0,
    };
    let end = if base.end == head_count {
        copy_count
    } else {
        neighbour(lines.end, base.end)?
    };
    Some(start..end)
}

fn counterpart(
    hunks: &[GutterHunk],
    sides: impl Fn(&GutterHunk) -> (&Range<u32>, &Range<u32>),
    line: u32,
) -> Option<u32> {
    let after = hunks.partition_point(|h| sides(h).0.end <= line);
    if hunks.get(after).is_some_and(|h| sides(h).0.start <= line) {
        return None;
    }
    Some(match after.checked_sub(1) {
        Some(before) => {
            let (here, there) = sides(&hunks[before]);
            there.end + (line - here.end)
        }
        None => line,
    })
}

#[derive(Debug)]
pub struct Copies {
    head: Arc<Base>,
    index: Arc<Base>,
    staged: OnceLock<Vec<GutterHunk>>,
    plain: OnceLock<(Base, Vec<GutterHunk>)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub lines: Range<u32>,
    /// An empty list means the whole hunk is staged.
    pub unstaged: Vec<GutterHunk>,
}

impl Copies {
    /// Supply HEAD and the index in the same form (stored or checked out).
    pub fn new(head: Arc<Base>, index: Arc<Base>) -> Copies {
        Copies {
            head,
            index,
            staged: OnceLock::new(),
            plain: OnceLock::new(),
        }
    }

    pub fn head(&self) -> &Arc<Base> {
        &self.head
    }

    pub fn index(&self) -> &Arc<Base> {
        &self.index
    }

    /// Retry without CRs before LFs because line endings alone can obscure the hunk's neighbours.
    pub fn places(
        &self,
        hunks: &[GutterHunk],
        now: &Text,
        clean: Clean,
        unstaged: &[GutterHunk],
    ) -> Vec<Option<Place>> {
        let counts = [&self.head, &self.index].map(|copy| copy.lines.line_count());
        let plain_unstaged = OnceCell::new();
        let visible = OnceCell::new();
        let place = |hunk: &GutterHunk| {
            let staged = self.staged.get_or_init(|| self.head.diff(&self.index.text()));
            if let Some(lines) = copy_lines(hunk, unstaged, staged, counts[0], counts[1]) {
                // No change crosses a neighbour, so intersecting changes fit inside the hunk.
                let unstaged = meeting(unstaged, hunk).cloned().collect();
                return Some(Place { lines, unstaged });
            }
            let (copy, staged) = self.plain.get_or_init(|| {
                let [head, index] =
                    [&self.head, &self.index].map(|copy| Text::from(strip_crlf(&copy.text()).as_str()));
                let [head, copy] = [head, index].map(|text| Base::new(Bytes::from(text.rope().to_string())));
                let staged = head.diff(&copy.text());
                (copy, staged)
            });
            let unstaged = plain_unstaged.get_or_init(|| copy.diff_as(now, Clean::StripCr));
            let lines = copy_lines(hunk, unstaged, staged, counts[0], counts[1]).or_else(|| {
                // An index change can join two separate gutter hunks. Split it only when the
                // other diff gives both edges of the selected hunk unambiguously.
                let visible = visible.get_or_init(|| self.head.diff_as(now, clean));
                if joined(&hunk.lines, unstaged, visible, |h| &h.lines) {
                    across(&hunk.base_lines, staged, |h| (&h.base_lines, &h.lines))
                } else if joined(&hunk.base_lines, staged, visible, |h| &h.base_lines) {
                    across(&hunk.lines, unstaged, |h| (&h.lines, &h.base_lines))
                } else {
                    None
                }
            })?;
            let unstaged = self
                .index
                .diff_lines(lines.clone(), now, hunk.lines.clone(), clean);
            Some(Place { lines, unstaged })
        };
        hunks.iter().map(place).collect()
    }

    pub fn unstaged_lines(
        &self,
        hunks: &[GutterHunk],
        now: &Text,
        clean: Clean,
        unstaged: &[GutterHunk],
    ) -> Vec<Range<u32>> {
        let mut out = Vec::with_capacity(unstaged.len());
        for (hunk, place) in hunks.iter().zip(self.places(hunks, now, clean, unstaged)) {
            match place {
                Some(place) => out.extend(place.unstaged.into_iter().map(|u| u.lines)),
                None => out.extend(
                    meeting(unstaged, hunk)
                        .map(|u| u.lines.start.max(hunk.lines.start)..u.lines.end.min(hunk.lines.end)),
                ),
            }
        }
        out
    }

    pub fn staged_part(&self, hunk: &GutterHunk, lines: Range<u32>) -> Vec<GutterHunk> {
        self.head
            .diff_lines(hunk.base_lines.clone(), &self.index.text(), lines, Clean::AsIs)
    }
}

fn joined(
    lines: &Range<u32>,
    changes: &[GutterHunk],
    visible: &[GutterHunk],
    side: impl Fn(&GutterHunk) -> &Range<u32>,
) -> bool {
    let start = changes.partition_point(|h| side(h).end < lines.start);
    changes[start..]
        .iter()
        .take_while(|h| side(h).start <= lines.end)
        .any(|h| {
            let span = side(h);
            let first = visible.partition_point(|v| side(v).end < span.start);
            meet(span, lines)
                && visible[first..]
                    .iter()
                    .take_while(|v| side(v).start <= span.end)
                    .any(|v| side(v) != lines && meet(span, side(v)))
        })
}

/// Map both edges through a diff. A change straddling either edge cannot be split.
fn across(
    lines: &Range<u32>,
    hunks: &[GutterHunk],
    sides: impl Fn(&GutterHunk) -> (&Range<u32>, &Range<u32>),
) -> Option<Range<u32>> {
    let edge = |at| {
        let next = hunks.partition_point(|h| sides(h).0.end < at);
        if let Some(h) = hunks.get(next) {
            let (from, to) = sides(h);
            if from.start <= at {
                return match (at == from.start, at == from.end) {
                    (true, false) => Some(to.start),
                    (false, true) => Some(to.end),
                    _ => None,
                };
            }
        }
        counterpart(hunks, &sides, at)
    };
    Some(edge(lines.start)?..edge(lines.end)?)
}

fn meeting<'a>(unstaged: &'a [GutterHunk], hunk: &'a GutterHunk) -> impl Iterator<Item = &'a GutterHunk> {
    let first = unstaged.partition_point(|u| u.lines.end < hunk.lines.start);
    unstaged[first..]
        .iter()
        .take_while(|u| u.lines.start <= hunk.lines.end)
        .filter(|u| meet(&u.lines, &hunk.lines))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LineMark {
    pub line: u32,
    pub kind: HunkKind,
    /// Hunk navigation stops at the first marked line.
    pub start: bool,
    pub staged: bool,
}

/// Pass unstaged ranges in order. `None` means no line is staged.
pub fn line_marks<'a>(
    hunks: &'a [GutterHunk],
    unstaged: Option<&'a [Range<u32>]>,
    line_count: u32,
) -> impl Iterator<Item = LineMark> + 'a {
    let mut next = 0;
    hunks.iter().flat_map(move |h| {
        let marked = h.marked(line_count);
        let unstaged_lines: Option<Vec<Range<u32>>> = unstaged.map(|unstaged| {
            // Keep ranges that touch the boundary. A deletion can have zero width.
            while unstaged.get(next).is_some_and(|u| u.end < h.lines.start) {
                next += 1;
            }
            unstaged[next..]
                .iter()
                .take_while(|u| u.start <= h.lines.end)
                .filter(|u| meet(u, &h.lines))
                .map(|u| lines_within(u, &marked))
                .collect()
        });
        let first = marked.start;
        marked.map(move |line| LineMark {
            line,
            kind: h.kind,
            start: line == first,
            staged: unstaged_lines
                .as_ref()
                .is_some_and(|parts| !parts.iter().any(|part| part.contains(&line))),
        })
    })
}

/// A removal outside the bar marks the nearest line within it.
fn lines_within(lines: &Range<u32>, marked: &Range<u32>) -> Range<u32> {
    let shared = lines.start.max(marked.start)..lines.end.min(marked.end);
    if shared.is_empty() {
        let at = lines.start.clamp(marked.start, marked.end - 1);
        at..at + 1
    } else {
        shared
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Shown<'a> {
    pub text: &'a Text,
    pub hunks: &'a [GutterHunk],
    pub unstaged: Option<&'a [Range<u32>]>,
    pub edits: &'a ChangeSet,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkChange {
    /// `None` replaces all marks.
    pub lines: Option<Range<u32>>,
    pub marks: Vec<LineMark>,
}

/// Always replace marks on edited lines because they may have moved off line starts.
/// Elsewhere marks move with the edits.
pub fn mark_change(
    shown: Option<Shown<'_>>,
    now: &Text,
    hunks: &[GutterHunk],
    unstaged: Option<&[Range<u32>]>,
) -> Option<MarkChange> {
    let new: Vec<LineMark> = line_marks(hunks, unstaged, now.line_count()).collect();
    let leads_here = |s: &Shown<'_>| s.edits.len_before() == s.text.len() && s.edits.len_after() == now.len();
    let Some(shown) = shown.filter(leads_here) else {
        return Some(MarkChange {
            lines: None,
            marks: new,
        });
    };
    let mut moves = LineMoves::new(shown, now);
    let dirty = moves.dirty;
    let old: Vec<LineMark> = line_marks(shown.hunks, shown.unstaged, shown.text.line_count())
        .filter_map(|m| moves.map(m.line).map(|line| LineMark { line, ..m }))
        .collect();
    let before_dirty = |m: &LineMark| dirty.is_none_or(|(first, _)| m.line < first);
    let after_dirty = |m: &LineMark| dirty.is_none_or(|(_, last)| m.line > last);
    let (n, o) = (new.len(), old.len());
    let mut i = 0;
    while i < n.min(o) && new[i] == old[i] && before_dirty(&new[i]) {
        i += 1;
    }
    let mut j = 0;
    while j < (n - i).min(o - i) && new[n - 1 - j] == old[o - 1 - j] && after_dirty(&new[n - 1 - j]) {
        j += 1;
    }
    let (new_rest, old_rest) = (&new[i..n - j], &old[i..o - j]);
    let ends = |pick: fn(&[LineMark]) -> Option<&LineMark>| {
        [pick(new_rest), pick(old_rest)]
            .into_iter()
            .flatten()
            .map(|m| m.line)
    };
    let first = ends(<[LineMark]>::first).chain(dirty.map(|d| d.0)).min()?;
    let last = ends(<[LineMark]>::last).chain(dirty.map(|d| d.1)).max()?;
    Some(MarkChange {
        lines: Some(first..last + 1),
        marks: new_rest.to_vec(),
    })
}

struct LineMoves {
    /// For each edit, in order: the first and last old line it touched, and the new line its end is on.
    edits: Vec<(u32, u32, u32)>,
    next: usize,
    shift: i64,
    dirty: Option<(u32, u32)>,
}

impl LineMoves {
    fn new(shown: Shown<'_>, now: &Text) -> LineMoves {
        let changes = shown.edits;
        let mut dirty: Option<(u32, u32)> = None;
        let edits = changes
            .edits()
            .iter()
            .enumerate()
            .map(|(k, edit)| {
                let post = changes.post_range(k);
                let (new_first, new_last) = (now.line_of(post.start), now.line_of(post.end));
                dirty = Some(dirty.map_or((new_first, new_last), |(first, _)| (first, new_last)));
                (
                    shown.text.line_of(edit.at.start),
                    shown.text.line_of(edit.at.end),
                    new_last,
                )
            })
            .collect();
        LineMoves {
            edits,
            next: 0,
            shift: 0,
            dirty,
        }
    }

    /// The new line of old line `line` (asked in ascending order); `None` when an edit touched it.
    fn map(&mut self, line: u32) -> Option<u32> {
        while let Some(&(_, old_last, new_last)) = self.edits.get(self.next)
            && old_last < line
        {
            self.shift = i64::from(new_last) - i64::from(old_last);
            self.next += 1;
        }
        if self
            .edits
            .get(self.next)
            .is_some_and(|&(old_first, ..)| old_first <= line)
        {
            return None;
        }
        u32::try_from(i64::from(line) + self.shift).ok()
    }
}

#[derive(Clone, Debug)]
pub struct Lines {
    bytes: Bytes,
    /// The start of every line, and the end of the bytes.
    starts: Vec<u32>,
    /// The decoder replaced this blob's CRs with logical LFs.
    pub cr_only: bool,
}

impl Lines {
    pub fn of(bytes: Bytes) -> Lines {
        let mut starts = Vec::with_capacity(bytes.len() / 32 + 2);
        starts.push(0);
        starts.extend(memchr::memchr_iter(b'\n', &bytes).map(|at| offset(at + 1)));
        if starts.last() != Some(&offset(bytes.len())) {
            starts.push(offset(bytes.len()));
        }
        Lines {
            bytes,
            starts,
            cr_only: false,
        }
    }

    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }

    pub fn line_count(&self) -> u32 {
        offset(self.starts.len() - 1)
    }

    /// Lines `r` with their breaks (empty past the end).
    pub fn lines(&self, r: Range<u32>) -> &[u8] {
        let at = |line: u32| {
            self.starts
                .get(line as usize)
                .map_or(self.bytes.len(), |&s| s as usize)
        };
        &self.bytes[at(r.start)..at(r.end).max(at(r.start))]
    }

    pub fn original(&self, r: Range<u32>) -> Cow<'_, str> {
        let text = String::from_utf8_lossy(self.lines(r));
        if self.cr_only {
            Cow::Owned(text.replace('\n', "\r"))
        } else {
            text
        }
    }

    fn split(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
        let mut rest = bytes;
        std::iter::from_fn(move || {
            if rest.is_empty() {
                return None;
            }
            let end = memchr::memchr(b'\n', rest).map_or(rest.len(), |at| at + 1);
            let (line, after) = rest.split_at(end);
            rest = after;
            Some(line)
        })
    }

    fn line_at(&self, at: usize) -> u32 {
        offset(self.starts.partition_point(|&s| (s as usize) < at))
    }

    /// Use `git apply -p0`. Context comes from the target of the patch (`now` for a reversal).
    /// Applying directly to the index requires a patch against the stored blob.
    pub fn patch(&self, path: &str, now: &Text, hunk: &GutterHunk, reverse: bool) -> Bytes {
        let (old, new, from_count) = if reverse {
            (hunk.lines.clone(), hunk.base_lines.clone(), now.line_count())
        } else {
            (hunk.base_lines.clone(), hunk.lines.clone(), self.line_count())
        };
        let before = old.start.saturating_sub(CONTEXT)..old.start;
        let after = old.end..old.end.saturating_add(CONTEXT).min(from_count);
        let old_count = before.len() + old.len() + after.len();
        let new_count = before.len() + new.len() + after.len();
        let mut patch = Vec::with_capacity(128 + 64 * (old_count + new_count));
        patch.extend_from_slice(crate::patch::file_header(path, false).as_bytes());
        let ranges = format!(
            "@@ -{} +{} @@\n",
            range(before.start, old_count),
            range(before.start, new_count)
        );
        patch.extend_from_slice(ranges.as_bytes());
        let (base, buffer) = (Side::Base(self), Side::Buffer(now));
        let (from, to) = if reverse { (buffer, base) } else { (base, buffer) };
        from.write(&mut patch, b' ', before);
        from.write(&mut patch, b'-', old);
        to.write(&mut patch, b'+', new);
        from.write(&mut patch, b' ', after);
        Bytes::from(patch)
    }
}

#[derive(Clone, Copy)]
enum Side<'a> {
    Base(&'a Lines),
    Buffer(&'a Text),
}

impl Side<'_> {
    fn write(self, patch: &mut Vec<u8>, sign: u8, r: Range<u32>) {
        for line in r {
            patch.push(sign);
            match self {
                Side::Base(lines) => patch.extend_from_slice(lines.lines(line..line + 1)),
                Side::Buffer(text) => {
                    let rope = text.rope();
                    let span = rope.line_to_byte(line as usize)..rope.line_to_byte(line as usize + 1);
                    for chunk in text.chunks(span) {
                        patch.extend_from_slice(chunk.as_bytes());
                    }
                }
            }
            if patch.last() != Some(&b'\n') {
                patch.extend_from_slice(b"\n\\ No newline at end of file\n");
            }
        }
    }
}

#[derive(Debug)]
pub struct Base {
    lines: Lines,
    tokens: Vec<Token>,
    /// For every token, a line that has it.
    first: Vec<u32>,
    /// Line hash → the first token with that hash.
    table: HashMap<u64, u32, BuildHasherDefault<PassThrough>>,
    collided: Vec<(u64, u32)>,
}

impl Base {
    /// Keep the original line ending so staging can restore CR-only lines.
    pub fn decoded(text: &Text, eol: Eol) -> Base {
        let mut base = Self::new(Bytes::from(text.slice(0..text.len()).to_cow().into_owned()));
        base.lines.cr_only = eol == Eol::Cr;
        base
    }

    pub fn new(bytes: Bytes) -> Base {
        let lines = Lines::of(bytes);
        let count = lines.line_count() as usize;
        let mut base = Base {
            tokens: Vec::with_capacity(count),
            first: Vec::new(),
            table: HashMap::with_capacity_and_hasher(count, BuildHasherDefault::default()),
            collided: Vec::new(),
            lines,
        };
        for line in 0..offset(count) {
            let bytes = base.lines.lines(line..line + 1);
            let hash = line_hash(bytes);
            let token = match base.find(hash, bytes) {
                Some(token) => token,
                None => base.add(hash, line),
            };
            base.tokens.push(Token(token));
        }
        base
    }

    pub fn lines(&self) -> &Lines {
        &self.lines
    }

    pub fn text(&self) -> Text {
        Text::from(String::from_utf8_lossy(self.lines.bytes()).as_ref())
    }

    fn find(&self, hash: u64, bytes: &[u8]) -> Option<u32> {
        let first = *self.table.get(&hash)?;
        if self.text_of(first) == bytes {
            return Some(first);
        }
        self.collided
            .iter()
            .find(|&&(h, token)| h == hash && self.text_of(token) == bytes)
            .map(|&(_, token)| token)
    }

    fn add(&mut self, hash: u64, line: u32) -> u32 {
        let token = offset(self.first.len());
        self.first.push(line);
        match self.table.entry(hash) {
            Entry::Vacant(free) => {
                free.insert(token);
            }
            Entry::Occupied(_) => self.collided.push((hash, token)),
        }
        token
    }

    fn text_of(&self, token: u32) -> &[u8] {
        let line = self.first[token as usize];
        self.lines.lines(line..line + 1)
    }

    pub fn diff(&self, now: &Text) -> Vec<GutterHunk> {
        self.diff_as(now, Clean::AsIs)
    }

    /// Cleaning removes no LFs, so hunk ranges still refer to `now`.
    pub fn diff_as(&self, now: &Text, clean: Clean) -> Vec<GutterHunk> {
        let base = self.lines.bytes();
        let (head, tail) = match clean {
            Clean::AsIs => {
                let head = common_head(base, now);
                let tail = common_tail(base, now, head);
                (
                    Mark::both(head),
                    Mark {
                        base: base.len() - tail,
                        now: now.len() - tail,
                    },
                )
            }
            Clean::StripCr => {
                let head = cleaned_head(&self.lines, now);
                (head, cleaned_tail(&self.lines, now, head))
            }
        };
        let (first, last) = (self.lines.line_at(head.base), self.lines.line_at(tail.base));
        let span = head.now..tail.now;
        // The texts share their lines before `head`, so `first` numbers the buffer's line there too.
        if first == last {
            let added = line_count(now, span);
            return (added > 0)
                .then(|| hunk(first..first, first..first + added))
                .into_iter()
                .collect();
        }
        if span.is_empty() {
            return vec![hunk(first..last, first..first)];
        }
        let middle = match clean {
            Clean::AsIs => now.slice(span).to_cow(),
            Clean::StripCr => Cow::Owned(stripped(now.chunks(span.clone()), span.len())),
        };
        let mut extra = Extra::default();
        // Most lines match the next base line. Comparing bytes costs less than hashing them.
        let mut expected = first;
        let after: Vec<Token> = Lines::split(middle.as_bytes())
            .map(|line| {
                if expected < last && self.lines.lines(expected..expected + 1) == line {
                    expected += 1;
                    return self.tokens[expected as usize - 1];
                }
                let hash = line_hash(line);
                let Some(token) = self.find(hash, line) else {
                    return Token(extra.intern(self.first.len(), line));
                };
                let at = self.first[token as usize];
                if (expected..last).contains(&at) {
                    expected = at + 1;
                }
                Token(token)
            })
            .collect();
        let before = &self.tokens[first as usize..last as usize];
        let mut changes = Diff::default();
        // Histogram diff is much slower on files with many distinct lines.
        changes.compute_with(
            Algorithm::Myers,
            before,
            &after,
            offset(self.first.len() + extra.lines.len()),
        );
        let indent = |token: Token| {
            let bytes = match (token.0 as usize).checked_sub(self.first.len()) {
                Some(i) => extra.lines[i],
                None => self.text_of(token.0),
            };
            IndentLevel::for_ascii_line(bytes.iter().copied(), TAB_WIDTH)
        };
        changes.postprocess_with(before, &after, IndentHeuristic::new(indent));
        changes
            .hunks()
            .map(|h| {
                hunk(
                    first + h.before.start..first + h.before.end,
                    first + h.after.start..first + h.after.end,
                )
            })
            .collect()
    }

    /// Returned ranges refer to the whole texts.
    pub fn diff_lines(&self, lines: Range<u32>, now: &Text, of: Range<u32>, clean: Clean) -> Vec<GutterHunk> {
        let rope = now.rope();
        let span = rope.line_to_byte(of.start as usize)..rope.line_to_byte(of.end as usize);
        let part = Text::from(now.slice(span).to_cow().as_ref());
        let moved = |r: Range<u32>, by: u32| r.start + by..r.end + by;
        Base::new(Bytes::copy_from_slice(self.lines.lines(lines.clone())))
            .diff_as(&part, clean)
            .into_iter()
            .map(|h| GutterHunk {
                kind: h.kind,
                lines: moved(h.lines, of.start),
                base_lines: moved(h.base_lines, lines.start),
            })
            .collect()
    }

    /// Check cancellation only before and after the diff.
    pub fn diff_within(&self, now: &Text, cancel: &CancelToken) -> Result<Vec<GutterHunk>, Cancelled> {
        self.diff_within_as(now, Clean::AsIs, cancel)
    }

    pub fn diff_within_as(
        &self,
        now: &Text,
        clean: Clean,
        cancel: &CancelToken,
    ) -> Result<Vec<GutterHunk>, Cancelled> {
        cancel.check()?;
        let hunks = self.diff_as(now, clean);
        cancel.check()?;
        Ok(hunks)
    }

    pub fn patch(&self, path: &str, now: &Text, hunk: &GutterHunk, reverse: bool) -> Bytes {
        self.lines.patch(path, now, hunk, reverse)
    }
}

/// Buffer-only tokens follow the base tokens so the indent heuristic can tell them apart.
#[derive(Default)]
struct Extra<'m> {
    table: HashMap<&'m [u8], u32, BuildHasherDefault<LineHasher>>,
    lines: Vec<&'m [u8]>,
}

impl<'m> Extra<'m> {
    fn intern(&mut self, base_tokens: usize, line: &'m [u8]) -> u32 {
        let next = offset(base_tokens + self.lines.len());
        *self.table.entry(line).or_insert_with(|| {
            self.lines.push(line);
            next
        })
    }
}

fn hunk(base_lines: Range<u32>, lines: Range<u32>) -> GutterHunk {
    let kind = if base_lines.is_empty() {
        HunkKind::Added
    } else if lines.is_empty() {
        HunkKind::Removed
    } else {
        HunkKind::Changed
    };
    GutterHunk {
        kind,
        lines,
        base_lines,
    }
}

fn common_head(base: &[u8], now: &Text) -> usize {
    let mut same = 0;
    for chunk in now.chunks(0..now.len()) {
        let chunk = chunk.as_bytes();
        let equal = shared_start(chunk, &base[same..]);
        same += equal;
        if equal < chunk.len() {
            break;
        }
    }
    memchr::memrchr(b'\n', &base[..same]).map_or(0, |at| at + 1)
}

fn common_tail(base: &[u8], now: &Text, head: usize) -> usize {
    let limit = base.len().min(now.len()) - head;
    let after = now.rope().byte_slice(head..);
    let (mut chunks, ..) = after.chunks_at_byte(after.len_bytes());
    let mut same = 0;
    while same < limit {
        let Some(chunk) = chunks.prev() else {
            break;
        };
        let chunk = chunk.as_bytes();
        let equal = shared_end(chunk, &base[base.len() - limit..base.len() - same]);
        same += equal;
        if equal < chunk.len() {
            break;
        }
    }
    if same == 0 {
        return 0;
    }
    let (base_start, now_start) = (base.len() - same, now.len() - same);
    let base_line = base_start == head || base[base_start - 1] == b'\n';
    let now_line = now_start == head || now.rope().byte(now_start - 1) == b'\n';
    if base_line && now_line {
        return same;
    }
    // The shared bytes start inside a changed line: the tail starts after it.
    memchr::memchr(b'\n', &base[base_start..]).map_or(0, |at| same - at - 1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mark {
    base: usize,
    now: usize,
}

impl Mark {
    fn both(at: usize) -> Mark {
        Mark { base: at, now: at }
    }
}

fn shared_start(a: &[u8], b: &[u8]) -> usize {
    let k = a.len().min(b.len());
    // Equal bytes, the common case, compare as one `memcmp`.
    if a[..k] == b[..k] {
        return k;
    }
    a.iter().zip(b).position(|(a, b)| a != b).unwrap_or(k)
}

fn shared_end(a: &[u8], b: &[u8]) -> usize {
    let k = a.len().min(b.len());
    if a[a.len() - k..] == b[b.len() - k..] {
        return k;
    }
    a.iter()
        .rev()
        .zip(b.iter().rev())
        .position(|(a, b)| a != b)
        .unwrap_or(k)
}

fn cleaned_head(base: &Lines, now: &Text) -> Mark {
    let bytes = base.bytes();
    let mut same = 0;
    // The chunk before ended with a CR, which is a character unless an LF follows.
    let mut held = false;
    'text: for chunk in now.chunks(0..now.len()) {
        let mut rest = chunk.as_bytes();
        if !rest.is_empty() && std::mem::take(&mut held) && rest[0] != b'\n' {
            if bytes.get(same) != Some(&b'\r') {
                break;
            }
            same += 1;
        }
        while !rest.is_empty() {
            let cr = memchr::memchr(b'\r', rest).unwrap_or(rest.len());
            let run = match rest.get(cr + 1) {
                Some(&next) if next != b'\n' => cr + 1,
                _ => cr,
            };
            let equal = shared_start(&bytes[same..], &rest[..run]);
            same += equal;
            if equal < run {
                break 'text;
            }
            held = cr + 1 == rest.len();
            rest = rest.get(cr + 1..).unwrap_or_default();
        }
    }
    let start = memchr::memrchr(b'\n', &bytes[..same]).map_or(0, |lf| lf + 1);
    Mark {
        base: start,
        now: now.rope().line_to_byte(base.line_at(start) as usize),
    }
}

fn cleaned_tail(base: &Lines, now: &Text, head: Mark) -> Mark {
    let (bytes, rope) = (base.bytes(), now.rope());
    let after = rope.byte_slice(head.now..);
    let (mut chunks, ..) = after.chunks_at_byte(after.len_bytes());
    let end = Mark {
        base: bytes.len(),
        now: now.len(),
    };
    let mut at = end;
    // Remember the following LF across chunk boundaries so we can skip its CR.
    let mut before_lf = false;
    'text: while let Some(chunk) = chunks.prev() {
        let mut rest = chunk.as_bytes();
        while let Some(&last) = rest.last() {
            if std::mem::take(&mut before_lf) && last == b'\r' {
                rest = &rest[..rest.len() - 1];
                at.now -= 1;
                continue;
            }
            let run = match memchr::memrchr(b'\r', rest) {
                Some(cr) if rest.get(cr + 1) == Some(&b'\n') => cr + 1,
                Some(cr) => cr,
                None => 0,
            };
            let equal = shared_end(&bytes[head.base..at.base], &rest[run..]);
            at.base -= equal;
            at.now -= equal;
            if equal < rest.len() - run {
                break 'text;
            }
            before_lf = rest[run] == b'\n';
            rest = &rest[..run];
        }
    }
    let base_line = at.base == head.base || bytes[at.base - 1] == b'\n';
    let now_line = at.now == head.now || rope.byte(at.now - 1) == b'\n';
    if base_line && now_line {
        return at;
    }
    // The shared bytes start inside a changed line: the tail starts after it.
    let Some(lf) = memchr::memchr(b'\n', &bytes[at.base..]) else {
        return end;
    };
    let start = at.base + lf + 1;
    // Both end with the same lines, so they have as many line breaks after `start`.
    let open_last = u32::from(!bytes.ends_with(b"\n"));
    let breaks = base.line_count() - base.line_at(start) - open_last;
    Mark {
        base: start,
        now: rope.line_to_byte(rope.len_lines() - 1 - breaks as usize),
    }
}

fn line_count(now: &Text, span: Range<usize>) -> u32 {
    if span.is_empty() {
        return 0;
    }
    let ends_line = now.rope().byte(span.end - 1) == b'\n';
    let breaks: usize = now
        .chunks(span)
        .map(|chunk| memchr::memchr_iter(b'\n', chunk.as_bytes()).count())
        .sum();
    offset(breaks + usize::from(!ends_line))
}

/// An empty unified diff range names the preceding line.
fn range(start: u32, count: usize) -> String {
    let first = if count == 0 { start } else { start + 1 };
    format!("{first},{count}")
}

/// `n` as a line or byte offset: blobs past 4 GiB saturate, as the decoration store's positions do.
pub(crate) fn offset(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// FxHash's step with MurmurHash3's finalizer to mix the low bits used as table indices.
/// Check bytes on hash matches.
fn line_hash(line: &[u8]) -> u64 {
    const SEED: u64 = 0x517c_c1b7_2722_0a95;
    let step = |h: u64, word: u64| (h.rotate_left(5) ^ word).wrapping_mul(SEED);
    let (words, rest) = line.as_chunks::<8>();
    let mut h = line.len() as u64;
    for &word in words {
        h = step(h, u64::from_le_bytes(word));
    }
    if !rest.is_empty() {
        let mut w = [0; 8];
        w[..rest.len()].copy_from_slice(rest);
        h = step(h, u64::from_le_bytes(w));
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    h ^ (h >> 33)
}

#[derive(Clone, Copy, Debug, Default)]
struct PassThrough(u64);

impl Hasher for PassThrough {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0 = line_hash(bytes) ^ self.0.rotate_left(17);
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

#[derive(Default)]
struct LineHasher(u64);

impl Hasher for LineHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0 = line_hash(bytes) ^ self.0.rotate_left(17);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Text {
        Text::from(s)
    }

    fn hunk_of(kind: HunkKind, lines: Range<u32>, base_lines: Range<u32>) -> GutterHunk {
        GutterHunk {
            kind,
            lines,
            base_lines,
        }
    }

    #[test]
    fn edits_become_added_removed_and_changed_hunks() {
        use HunkKind::{Added, Changed, Removed};

        let all_new: String = (0..1000).map(|n| format!("line {n}\n")).collect();
        let all_new = all_new.as_str();
        let abc = "a\nb\nc\n";
        for (case, base, now, expected) in [
            (
                "mixed edits",
                "a\nb\nc\nd\ne\n",
                "a\nB\nc\nnew\nd\n",
                vec![
                    hunk_of(Changed, 1..2, 1..2),
                    hunk_of(Added, 3..4, 3..3),
                    hunk_of(Removed, 5..5, 4..5),
                ],
            ),
            ("equal", "a\nb\n", "a\nb\n", vec![]),
            ("both empty", "", "", vec![]),
            ("no LF", "a\nb", "a\nb\nc", vec![hunk_of(Changed, 1..3, 1..2)]),
            ("first line", "", "x", vec![hunk_of(Added, 0..1, 0..0)]),
            ("only line", "x\n", "", vec![hunk_of(Removed, 0..0, 0..1)]),
            ("all new", "", all_new, vec![hunk_of(Added, 0..1000, 0..0)]),
            ("append", "a\nb\n", "a\nb\nc\nd", vec![hunk_of(Added, 2..4, 2..2)]),
            ("middle", abc, "a\nc\n", vec![hunk_of(Removed, 1..1, 1..2)]),
            ("all removed", abc, "", vec![hunk_of(Removed, 0..0, 0..3)]),
        ] {
            assert_eq!(diff(base.as_bytes(), &text(now)), expected, "{case}");
        }
    }

    fn dice(seed: u64) -> impl FnMut(usize) -> usize {
        let mut state = seed;
        move |n| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % n as u64).expect("small")
        }
    }

    #[test]
    fn a_cleaned_diff_is_the_diff_of_the_cleaned_text() {
        const LINES: [&str; 12] = [
            "a",
            "b",
            "",
            "a\r",
            "\r",
            "\r\r",
            "x\ry",
            "same",
            "\tif x {",
            "}",
            "é",
            "a long line of code, really",
        ];
        const BREAKS: [&str; 4] = ["\n", "\r\n", "\r\n", "\r\r\n"];
        let mut roll = dice(42);
        for round in 0..6000 {
            let count = roll(14);
            let stored: Vec<String> = (0..count)
                .map(|_| {
                    let ending = if roll(8) == 0 { "\r\n" } else { "\n" };
                    format!("{}{ending}", LINES[roll(LINES.len())])
                })
                .collect();
            let mut now = String::new();
            for line in &stored {
                match roll(6) {
                    0 => {}
                    1 => {
                        now.push_str(LINES[roll(LINES.len())]);
                        now.push_str(BREAKS[roll(BREAKS.len())]);
                    }
                    _ => {
                        now.push_str(line.trim_end_matches('\n'));
                        now.push_str(if roll(2) == 0 { "\n" } else { "\r\n" });
                    }
                }
            }
            let mut stored = stored.concat();
            for side in [&mut stored, &mut now] {
                if roll(3) == 0 {
                    side.push_str(["last", "\r", "a\r"][roll(3)]);
                }
            }
            // Joined ropes, whose chunks end anywhere, also between a CR and its LF.
            let mut at = roll(now.len() + 1);
            while !now.is_char_boundary(at) {
                at -= 1;
            }
            let (one, two) = now.split_at(at);
            let joined = Text::from(one).appended(&Text::from(two));
            let base = Base::new(Bytes::from(stored.clone()));
            let cleaned = text(&crate::eol::strip_crlf(&joined));
            assert_eq!(
                base.diff_as(&joined, Clean::StripCr),
                base.diff(&cleaned),
                "round {round}: {stored:?} and {now:?} cut at {at}"
            );
        }
    }

    #[test]
    fn a_hash_collision_never_merges_two_lines() {
        let mut base = Base::new(Bytes::from_static(b"one\ntwo\n"));
        // Pretend that both lines hash alike: the second is a collision found by its bytes.
        let one = line_hash(b"one\n");
        base.table.clear();
        base.collided.clear();
        base.table.insert(one, 0);
        base.collided.push((one, 1));
        assert_eq!(base.find(one, b"one\n"), Some(0));
        assert_eq!(base.find(one, b"two\n"), Some(1));
        assert_eq!(base.find(one, b"three\n"), None);
    }

    fn place(head: &str, copy: &str, now: &str, at: u32) -> Option<Range<u32>> {
        let (copy, now) = (text(copy), text(now));
        let (head, base) = (Base::new(Bytes::from(head.to_owned())), Base::new(utf8(&copy)));
        let hunks = head.diff(&now);
        let hunk = &hunks[hunk_at(&hunks, at, now.line_count()).expect("a hunk")];
        let counts = (head.lines().line_count(), base.lines().line_count());
        copy_lines(hunk, &base.diff(&now), &head.diff(&copy), counts.0, counts.1)
    }

    #[test]
    fn the_copy_s_lines_of_a_hunk_are_those_between_its_neighbours() {
        let head = "1\n2\n3\n4\n5\n6\n";
        let now = "1\nTWO\n3\n4\nFIVE\n6\n";
        assert_eq!(place(head, head, now, 1), Some(1..2), "nothing staged");
        assert_eq!(place(head, now, now, 1), Some(1..2), "all staged");
        assert_eq!(
            place(head, "1\ntwo\n2\n3\n4\n5\n6\n", now, 1),
            Some(1..3),
            "another version staged"
        );
        let moved = "X\n1\n2\n3\n4\n5\n";
        assert_eq!(place(head, moved, "1\n2\nTHREE\n4\nFIVE\n6\n", 2), Some(3..4));
        assert_eq!(place(head, moved, "1\n2\nTHREE\n4\nFIVE\n6\n", 4), None);
        assert_eq!(place(head, "1\n2\nX\n4\n5\n6\n", now, 1), None);
        assert_eq!(place(head, "1\n2\n3\n4\n5\nX\n", now, 4), None);
        assert_eq!(
            place(head, "0\n1\n2\n3\n4\n5\n6\n", "ONE\n2\n3\n4\n5\n6\n", 0),
            Some(0..2)
        );
        assert_eq!(
            place(head, "1\n2\n3\n4\n5\n", "1\n2\n3\n4\n5\n6\n7\n", 6),
            None,
            "line 6 is gone"
        );
        assert_eq!(
            place(head, "1\n2\n3\n4\n5\n6\n7\n8\n", "1\n2\n3\n4\n5\n6\n7\n", 6),
            Some(6..8)
        );
        assert_eq!(
            place("", "1\n2\n", "1\nTWO\n", 1),
            Some(0..2),
            "a file HEAD lacks"
        );
    }

    #[test]
    fn staging_the_place_of_a_hunk_leaves_the_rest_of_the_diff() {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut roll = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % n as u64).expect("small")
        };
        let changed = |hunks: &[GutterHunk]| -> usize {
            hunks.iter().map(|h| h.lines.len() + h.base_lines.len()).sum()
        };
        let mut found = 0;
        for round in 0..4000 {
            let head: Vec<&str> = (0..roll(12))
                .map(|_| ["a\n", "b\n", "c\n", "\n"][roll(4)])
                .collect();
            let mut edited = |from: &[&'static str]| {
                let mut to = from.to_vec();
                for _ in 0..roll(4) {
                    let at = roll(to.len() + 1);
                    match roll(3) {
                        0 => to.insert(at, ["x\n", "a\n", "\n"][roll(3)]),
                        1 if at < to.len() => drop(to.remove(at)),
                        _ if at < to.len() => to[at] = ["y\n", "b\n"][roll(2)],
                        _ => {}
                    }
                }
                to
            };
            let copy = edited(&head);
            let now = edited(if round % 2 == 0 { &copy } else { &head });
            let (base, now_text) = (Base::new(Bytes::from(copy.concat())), text(&now.concat()));
            let head_base = Base::new(Bytes::from(head.concat()));
            let unstaged = base.diff(&now_text);
            let staged = head_base.diff(&text(&copy.concat()));
            let counts = [&head, &copy].map(|lines| u32::try_from(lines.len()).expect("small"));
            for hunk in head_base.diff(&now_text) {
                let Some(place) = copy_lines(&hunk, &unstaged, &staged, counts[0], counts[1]) else {
                    continue;
                };
                found += 1;
                let of = |r: &Range<u32>| r.start as usize..r.end as usize;
                let mut after = copy.clone();
                after.splice(of(&place), now[of(&hunk.lines)].iter().copied());
                let within = base.diff_lines(place, &now_text, hunk.lines.clone(), Clean::AsIs);
                assert_eq!(
                    changed(&diff(after.concat().as_bytes(), &now_text)) + changed(&within),
                    changed(&unstaged),
                    "round {round}: {head:?}, {copy:?}, {now:?}, {hunk:?}"
                );
            }
        }
        assert!(found > 1000, "{found} places");
    }

    fn staged_lines(marks: impl Iterator<Item = LineMark>) -> Vec<(u32, bool)> {
        marks.map(|m| (m.line, m.staged)).collect()
    }

    fn utf8(text: &Text) -> Bytes {
        Bytes::from(text.slice(0..text.len()).to_cow().into_owned())
    }

    fn unstaged_lines(head: &[u8], index: &Text, now: &Text) -> Vec<Range<u32>> {
        let [head, index] =
            [Bytes::copy_from_slice(head), utf8(index)].map(|bytes| Arc::new(Base::new(bytes)));
        let (hunks, unstaged) = (
            head.diff_as(now, Clean::StripCr),
            index.diff_as(now, Clean::StripCr),
        );
        Copies::new(head, index).unstaged_lines(&hunks, now, Clean::StripCr, &unstaged)
    }

    #[test]
    fn a_hunk_is_staged_by_its_own_place_in_an_index_with_other_line_ends() {
        let head = "1\n2\n3\n4\n5\n6\n";
        let crlf = |text: &str| text.replace('\n', "\r\n");
        let lines = |index: &str, now: &str| {
            let lines = unstaged_lines(head.as_bytes(), &text(&crlf(index)), &text(&crlf(now)));
            lines.iter().map(|l| (l.start, l.end)).collect::<Vec<_>>()
        };
        // Every line differs from the index, whose lack of line 3 is staged all the same.
        assert_eq!(lines("1\n2\n4\n5\n6\n", "1\n2\n4\nFIVE\n6\n"), [(3, 4)]);
        assert_eq!(
            lines(head, "1\n2\n4\nFIVE\n6\n"),
            [(2, 2), (3, 4)],
            "nothing is staged"
        );
        assert_eq!(lines("1\n2\n4\n5\nX\n", "1\n2\n4\nFIVE\n6\n"), [(3, 4)]);
        assert_eq!(lines("1\nX\n4\n5\n6\n", "1\n2\n4\n5\n6\n"), [(2, 2)]);
    }

    #[test]
    fn the_lines_of_a_hunk_its_diff_against_the_index_misses_are_staged() {
        let head = b"1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        let index = text("1\nTWO\n3\n4\nFIVE\n6\n7\n8\n9\n");
        let now = text("1\nTWO\n3\n4\nFIVE\nSIX\n7\nEIGHT\n9\n");
        let hunks = diff(head, &now);
        let unstaged = unstaged_lines(head, &index, &now);
        assert_eq!(
            staged_lines(line_marks(&hunks, Some(&unstaged), now.line_count())),
            vec![(1, true), (4, true), (5, false), (7, false)],
            "a staged hunk, one staged in part, an unstaged one"
        );
        assert_eq!(
            staged_lines(line_marks(&hunks, None, now.line_count())),
            vec![(1, false), (4, false), (5, false), (7, false)],
            "the index as HEAD: nothing staged"
        );
        let head = b"a\nb\nc\nd\n";
        let index = text("a\nX\nc\nd\n");
        let now = text("a\nX\nd\n");
        let hunks = diff(head, &now);
        let unstaged = unstaged_lines(head, &index, &now);
        assert_eq!(hunks, vec![hunk_of(HunkKind::Changed, 1..2, 1..3)]);
        assert_eq!(
            staged_lines(line_marks(&hunks, Some(&unstaged), now.line_count())),
            vec![(1, false)]
        );
        let now = text("a\nd\n");
        let hunks = diff(head, &now);
        let unstaged = unstaged_lines(head, &now, &now);
        assert_eq!(
            staged_lines(line_marks(&hunks, Some(&unstaged), 2)),
            vec![(1, true)]
        );
    }
}
