// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Positions are bytes. Only LF breaks a line, with a preceding CR included in the break.
//! A final LF does not add a numbered line.

use std::borrow::Cow;
use std::fmt;
use std::ops::{ControlFlow, Range};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::{ColumnUnit, Pos};
use ropey::{Rope, RopeSlice};
use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete, UnicodeSegmentation};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{ChangeSet, to_u32};

static STAMPS: AtomicU64 = AtomicU64::new(1);

fn fresh_stamp() -> u64 {
    // Only uniqueness matters, which `fetch_add` gives under any ordering.
    STAMPS.fetch_add(1, Ordering::Relaxed)
}

/// Number of earlier texts tracked by [`Text::shared_ends`].
const KEPT: usize = 8;

#[derive(Clone, Copy, Debug)]
struct Kept {
    stamp: u64,
    head: usize,
    tail: usize,
}

#[derive(Clone)]
pub struct Text {
    rope: Rope,
    stamp: u64,
    kept: Option<Arc<[Kept]>>,
    cr_lines: Option<Arc<Text>>,
}

impl Text {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_rope(rope: Rope) -> Self {
        let mut text = Self::plain(rope);
        text.update_cr_lines(None, std::iter::once(0..text.len()));
        text
    }

    fn plain(rope: Rope) -> Self {
        Self {
            rope,
            stamp: fresh_stamp(),
            kept: None,
            cr_lines: None,
        }
    }

    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    /// For protocols that count lone CRs as line breaks. Byte and character offsets stay identical.
    pub fn with_cr_lines(&self) -> &Text {
        self.cr_lines.as_deref().unwrap_or(self)
    }

    /// The mapped rope has taken the same edits. Only inserted CRs and a CR immediately
    /// before each edit can have gained or lost a following LF.
    fn update_cr_lines(&mut self, mut mapped: Option<Rope>, inserted: impl Iterator<Item = Range<Pos>>) {
        let mut fixes = ChangeSet::builder(self.len());
        for range in inserted {
            let mut start = range.start;
            if start > 0 && self.rope.byte(start - 1) == b'\r' {
                let paired = self.rope.get_byte(start) == Some(b'\n');
                let was_cr = mapped.as_ref().unwrap_or(&self.rope).byte(start - 1) == b'\r';
                if paired != was_cr {
                    fixes.replace(start - 1..start, if paired { "\r" } else { "\n" });
                }
            }
            for chunk in self.chunks(range) {
                for (i, _) in chunk.match_indices('\r') {
                    let next = chunk
                        .as_bytes()
                        .get(i + 1)
                        .copied()
                        .or_else(|| self.rope.get_byte(start + i + 1));
                    if next != Some(b'\n') {
                        fixes.replace(start + i..start + i + 1, "\n");
                    }
                }
                start += chunk.len();
            }
        }
        let fixes = fixes.build();
        if !fixes.is_empty() {
            fixes.apply_to_rope(mapped.get_or_insert_with(|| self.rope.clone()));
        }
        self.cr_lines = mapped
            .filter(|rope| rope.len_lines() != self.rope.len_lines())
            .map(|rope| Arc::new(Self::plain(rope)));
    }

    /// Clones share a stamp. Each edit needs a fresh one because caches can be queried
    /// during a transaction, before the buffer version changes.
    pub fn stamp(&self) -> u64 {
        self.stamp
    }

    #[must_use]
    pub fn appended(&self, tail: &Text) -> Text {
        let mut rope = self.rope.clone();
        rope.append(tail.rope.clone());
        let mut text = Text {
            kept: Some(self.kept_by_edit(self.len(), 0)),
            ..Self::plain(rope)
        };
        if self.cr_lines.is_some() || tail.cr_lines.is_some() {
            let mut mapped = self.with_cr_lines().rope.clone();
            mapped.append(tail.with_cr_lines().rope.clone());
            text.update_cr_lines(Some(mapped), std::iter::once(self.len()..self.len()));
        }
        text
    }

    /// Guaranteed unchanged prefix and suffix lengths in bytes, if `earlier` is still tracked.
    /// For equal stamps both lengths cover the entire text.
    pub fn shared_ends(&self, earlier: &Text) -> Option<(usize, usize)> {
        if earlier.stamp == self.stamp {
            return Some((self.len(), self.len()));
        }
        let kept = self.kept.as_deref()?.iter().find(|k| k.stamp == earlier.stamp)?;
        Some((kept.head, kept.tail))
    }

    /// The edit must preserve the first `head` and last `tail` bytes.
    pub(crate) fn apply_edits(&mut self, head: usize, tail: usize, changes: &ChangeSet) {
        self.kept = Some(self.kept_by_edit(head, tail));
        self.stamp = fresh_stamp();
        changes.apply_to_rope(&mut self.rope);
        let mut mapped = self.cr_lines.take().map(|lines| lines.rope.clone());
        if let Some(rope) = &mut mapped {
            changes.apply_to_rope(rope);
        }
        self.update_cr_lines(mapped, (0..changes.edits().len()).map(|i| changes.post_range(i)));
    }

    fn kept_by_edit(&self, head: usize, tail: usize) -> Arc<[Kept]> {
        let parent = Kept {
            stamp: self.stamp,
            head,
            tail,
        };
        let older = self
            .kept
            .iter()
            .flat_map(|k| k.iter())
            .take(KEPT - 1)
            .map(|k| Kept {
                stamp: k.stamp,
                head: k.head.min(head),
                tail: k.tail.min(tail),
            });
        std::iter::once(parent).chain(older).collect()
    }

    pub fn len(&self) -> usize {
        self.rope.len_bytes()
    }

    pub fn is_empty(&self) -> bool {
        self.rope.len_bytes() == 0
    }

    pub fn line_count(&self) -> u32 {
        let breaks = self.rope.len_lines() - 1;
        let open_last = self.rope.line_to_byte(breaks) < self.len();
        to_u32(breaks + usize::from(open_last))
    }

    /// At or past EOF after a final LF, the zero-based line is `line_count()`.
    pub fn line_of(&self, p: Pos) -> u32 {
        to_u32(self.rope.byte_to_line(p.min(self.len())))
    }

    /// Excludes the line break. Lines past the last return an empty range at EOF.
    pub fn line_range(&self, line: u32) -> Range<Pos> {
        let lines = self.rope.len_lines();
        let line = line as usize;
        if line >= lines {
            return self.len()..self.len();
        }
        let start = self.rope.line_to_byte(line);
        if line + 1 == lines {
            return start..self.len();
        }
        let mut end = self.rope.line_to_byte(line + 1) - 1;
        if end > start && self.rope.byte(end - 1) == b'\r' {
            end -= 1;
        }
        start..end
    }

    /// Requires in-bounds character boundaries. Use [`Text::get_slice`] for ranges from another version.
    pub fn slice(&self, r: Range<Pos>) -> TextSlice<'_> {
        TextSlice {
            slice: self.rope.byte_slice(r),
        }
    }

    pub fn get_slice(&self, r: Range<Pos>) -> Option<TextSlice<'_>> {
        self.rope.get_byte_slice(r).map(|slice| TextSlice { slice })
    }

    pub fn chunks(&self, r: Range<Pos>) -> Chunks<'_> {
        self.slice(r).chunks()
    }

    pub fn grapheme_next(&self, p: Pos) -> Pos {
        let p = self.floor_char_boundary(p);
        if p >= self.len() {
            return self.len();
        }
        let (chunk, chunk_start, _, _) = self.rope.chunk_at_byte(p);
        self.cluster_end(p, chunk, chunk_start)
    }

    fn cluster_end<'t>(&'t self, p: Pos, mut chunk: &'t str, mut chunk_start: Pos) -> Pos {
        let mut cursor = GraphemeCursor::new(p, self.len(), true);
        loop {
            match cursor.next_boundary(chunk, chunk_start) {
                Ok(next) => return next.unwrap_or(self.len()),
                Err(GraphemeIncomplete::NextChunk) => {
                    chunk_start += chunk.len();
                    chunk = self.rope.chunk_at_byte(chunk_start).0;
                }
                Err(GraphemeIncomplete::PreContext(at)) => {
                    let (context, start, _, _) = self.rope.chunk_at_byte(at - 1);
                    cursor.provide_context(context, start);
                }
                // In-chunk offsets should never reach this case. Step one character to keep motion going.
                Err(GraphemeIncomplete::PrevChunk | GraphemeIncomplete::InvalidOffset) => {
                    return self.next_char_boundary(p);
                }
            }
        }
    }

    pub fn grapheme_prev(&self, p: Pos) -> Pos {
        let p = self.floor_char_boundary(p);
        if p == 0 {
            return 0;
        }
        let (mut chunk, mut chunk_start, _, _) = self.rope.chunk_at_byte(p);
        let mut cursor = GraphemeCursor::new(p, self.len(), true);
        loop {
            match cursor.prev_boundary(chunk, chunk_start) {
                Ok(prev) => return prev.unwrap_or(0),
                Err(GraphemeIncomplete::PrevChunk) => {
                    let (before, start, _, _) = self.rope.chunk_at_byte(chunk_start - 1);
                    chunk = before;
                    chunk_start = start;
                }
                Err(GraphemeIncomplete::PreContext(at)) => {
                    let (context, start, _, _) = self.rope.chunk_at_byte(at - 1);
                    cursor.provide_context(context, start);
                }
                // See `grapheme_next`: never asked for with in-chunk offsets.
                Err(GraphemeIncomplete::NextChunk | GraphemeIncomplete::InvalidOffset) => {
                    return self.prev_char_boundary(p);
                }
            }
        }
    }

    /// Display columns count the part of a split cluster before `p` and omit the CR in CRLF.
    pub fn to_line_col(&self, p: Pos, u: ColumnUnit) -> (u32, u32) {
        let p = p.min(self.len());
        let line = self.line_of(p);
        let start = self.rope.line_to_byte(line as usize);
        let col = match u {
            ColumnUnit::Byte => p - start,
            ColumnUnit::Char => self.rope.byte_to_char(p) - self.rope.byte_to_char(start),
            ColumnUnit::Utf16 => self.utf16_at(p) - self.utf16_at(start),
            ColumnUnit::Display { tab } => {
                let end = self.line_range(line).end;
                let col = self.display_column_from(start, 0, p.min(end), tab, usize::MAX, |_, _| {});
                return (line, col);
            }
        };
        (line, to_u32(col))
    }

    /// Resume at cluster boundary `from` on the same line as `cut`. The cut rounds down
    /// to a character boundary. Mark the first cluster boundary at least `spacing` bytes
    /// after each mark or `from`, strictly before `cut`, so long lines can resume there.
    pub fn display_column_from(
        &self,
        from: Pos,
        from_col: u32,
        cut: Pos,
        tab: u32,
        spacing: usize,
        mut mark: impl FnMut(Pos, u32),
    ) -> u32 {
        let cut = self.floor_char_boundary(cut);
        let spacing = spacing.max(1);
        let mut col = from_col as usize;
        let mut due = from.saturating_add(spacing);
        let _ = self.walk_clusters::<()>(from..cut, |at, piece| {
            let end = match piece {
                Piece::Ascii(run) => {
                    let end = at + run.len();
                    while due < end {
                        mark(due, to_u32(col + (due - at)));
                        due = due.saturating_add(spacing);
                    }
                    col += run.len();
                    end
                }
                Piece::Cluster(cluster) => {
                    col += cells_at(cluster, col, tab);
                    at + cluster.len()
                }
            };
            if due <= end && end < cut {
                mark(end, to_u32(col));
                due = end.saturating_add(spacing);
            }
            ControlFlow::Continue(())
        });
        to_u32(col)
    }

    /// Columns clamp to the line. Display columns snap past tabs and wide clusters,
    /// but byte and UTF-16 columns inside a character snap to its start.
    pub fn from_line_col(&self, l: u32, c: u32, u: ColumnUnit) -> Pos {
        let line = self.line_range(l);
        let c = c as usize;
        match u {
            ColumnUnit::Byte => self.floor_char_boundary((line.start + c).min(line.end)),
            ColumnUnit::Char => {
                let first = self.rope.byte_to_char(line.start);
                let last = self.rope.byte_to_char(line.end);
                self.rope.char_to_byte((first + c).min(last))
            }
            ColumnUnit::Utf16 => {
                let target = (self.utf16_at(line.start) + c).min(self.utf16_at(line.end));
                self.rope.char_to_byte(self.rope.utf16_cu_to_char(target))
            }
            ColumnUnit::Display { tab } => match self.display_offset(line.clone(), c, tab) {
                ControlFlow::Break(at) => at,
                ControlFlow::Continue(()) => line.end,
            },
        }
    }

    fn display_offset(&self, line: Range<Pos>, c: usize, tab: u32) -> ControlFlow<Pos> {
        let mut col = 0;
        self.walk_clusters(line, |at, piece| {
            match piece {
                Piece::Ascii(run) if c < col + run.len() => {
                    return ControlFlow::Break(at + c.saturating_sub(col));
                }
                Piece::Ascii(run) => col += run.len(),
                Piece::Cluster(_) if col >= c => return ControlFlow::Break(at),
                Piece::Cluster(cluster) => col += cells_at(cluster, col, tab),
            }
            ControlFlow::Continue(())
        })
    }

    /// Start at a cluster boundary. The range can end inside a cluster at a character boundary.
    fn walk_clusters<B>(
        &self,
        range: Range<Pos>,
        mut visit: impl FnMut(Pos, Piece<'_>) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        let mut spill = String::new();
        let mut at = range.start;
        let (mut chunk, mut chunk_start, _, _) = self.rope.chunk_at_byte(at.min(self.len()));
        while at < range.end {
            if at >= chunk_start + chunk.len() {
                (chunk, chunk_start, _, _) = self.rope.chunk_at_byte(at);
            }
            let ascii = self.lone_ascii(chunk, chunk_start, at, range.end);
            if !ascii.is_empty() {
                visit(at, Piece::Ascii(ascii))?;
                at += ascii.len();
                continue;
            }
            // The last cluster may continue into another chunk, so let the cursor find its end.
            let (base, stop) = (at, (chunk_start + chunk.len()).min(range.end));
            let stretch = &chunk[at - chunk_start..stop - chunk_start];
            let mut clusters = stretch.grapheme_indices(true).peekable();
            while let Some((i, cluster)) = clusters.next() {
                let crosses = clusters.peek().is_none() && stop < range.end;
                // A lone ASCII byte is too short to justify leaving the segmenter.
                let ascii_again = i > 0
                    && (stretch.as_bytes().get(i..i + 2))
                        .is_some_and(|pair| pair.iter().all(|&b| is_printable_ascii(b)));
                if crosses || ascii_again {
                    break;
                }
                visit(base + i, Piece::Cluster(cluster))?;
                at = base + i + cluster.len();
            }
            if at > base {
                continue;
            }
            let end = self.cluster_end(at, chunk, chunk_start).min(range.end);
            let cluster = match chunk.get(at - chunk_start..end - chunk_start) {
                Some(within) => within,
                None => {
                    spill.clear();
                    spill.extend(self.rope.byte_slice(at..end).chunks());
                    &spill
                }
            };
            visit(at, Piece::Cluster(cluster))?;
            at = end;
        }
        ControlFlow::Continue(())
    }

    /// A following combining mark or variation selector can join the last ASCII byte,
    /// even across a chunk boundary.
    fn lone_ascii<'c>(&self, chunk: &'c str, chunk_start: Pos, at: Pos, end: Pos) -> &'c str {
        let from = at - chunk_start;
        let to = end.min(chunk_start + chunk.len()) - chunk_start;
        let bytes = &chunk.as_bytes()[from..to];
        let run = printable_prefix(bytes);
        let after = at + run;
        let ascii_follows = match bytes.get(run) {
            Some(b) => b.is_ascii(),
            None => after >= self.len() || self.rope.byte(after).is_ascii(),
        };
        let lone = if ascii_follows { run } else { run.saturating_sub(1) };
        &chunk[from..from + lone]
    }

    fn utf16_at(&self, p: Pos) -> usize {
        self.rope.char_to_utf16_cu(self.rope.byte_to_char(p))
    }

    pub fn floor_char_boundary(&self, p: Pos) -> Pos {
        let p = p.min(self.len());
        self.rope.char_to_byte(self.rope.byte_to_char(p))
    }

    fn next_char_boundary(&self, p: Pos) -> Pos {
        self.rope.char_to_byte(self.rope.byte_to_char(p) + 1)
    }

    fn prev_char_boundary(&self, p: Pos) -> Pos {
        self.rope.char_to_byte(self.rope.byte_to_char(p) - 1)
    }
}

impl Default for Text {
    fn default() -> Self {
        Self::plain(Rope::new())
    }
}

impl PartialEq for Text {
    fn eq(&self, other: &Self) -> bool {
        self.stamp == other.stamp || self.rope == other.rope
    }
}

impl Eq for Text {}

impl From<&str> for Text {
    fn from(s: &str) -> Self {
        let rope = Rope::from_str(s);
        if s.contains('\r') {
            Self::from_rope(rope)
        } else {
            Self::plain(rope)
        }
    }
}

impl From<Rope> for Text {
    fn from(rope: Rope) -> Self {
        Self::from_rope(rope)
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Text")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
pub struct TextSlice<'a> {
    slice: RopeSlice<'a>,
}

impl<'a> TextSlice<'a> {
    pub fn len(&self) -> usize {
        self.slice.len_bytes()
    }

    pub fn is_empty(&self) -> bool {
        self.slice.len_bytes() == 0
    }

    pub fn chunks(&self) -> Chunks<'a> {
        Chunks {
            inner: self.slice.chunks(),
        }
    }

    pub fn to_cow(&self) -> Cow<'a, str> {
        contiguous(self.slice)
    }
}

impl fmt::Display for TextSlice<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.chunks().try_for_each(|chunk| f.write_str(chunk))
    }
}

impl fmt::Debug for TextSlice<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextSlice")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

#[cfg(debug_assertions)]
thread_local! {
    static READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Call this when reading the rope directly. [`Chunks`] already counts its reads.
#[inline]
pub fn note_read(bytes: usize) {
    #[cfg(debug_assertions)]
    READ.set(READ.get() + bytes as u64);
    #[cfg(not(debug_assertions))]
    let _ = bytes;
}

/// Per-thread count for debug builds. Release builds return zero.
pub fn bytes_read() -> u64 {
    #[cfg(debug_assertions)]
    return READ.get();
    #[cfg(not(debug_assertions))]
    0
}

#[derive(Clone)]
pub struct Chunks<'a> {
    inner: ropey::iter::Chunks<'a>,
}

impl<'a> Iterator for Chunks<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        self.inner.next().inspect(|chunk| note_read(chunk.len()))
    }
}

impl fmt::Debug for Chunks<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Chunks").finish_non_exhaustive()
    }
}

/// Widths must match `ned-display`. Tabs need a column, so they return zero here.
/// C0 and DEL use caret notation. C1 uses four cells for an octal escape.
/// VS16 selects two-cell emoji presentation. Even a lone combining mark takes one cell.
pub fn cluster_cells(cluster: &str) -> u8 {
    let mut chars = cluster.chars();
    let Some(first) = chars.next() else {
        return 0;
    };
    match first {
        '\t' if cluster.len() == 1 => return 0,
        '\0'..='\x1f' | '\x7f' => return 2,
        '\u{80}'..='\u{9f}' => return 4,
        _ => {}
    }
    if cluster.contains('\u{fe0f}') || (chars.next().is_some() && first.width() == Some(2)) {
        return 2;
    }
    let width = UnicodeWidthStr::width(cluster).max(first.width().unwrap_or(1));
    width.clamp(1, 2) as u8
}

fn cells_at(cluster: &str, col: usize, tab: u32) -> usize {
    if cluster == "\t" {
        let tab = tab.max(1) as usize;
        tab - col % tab
    } else {
        usize::from(cluster_cells(cluster))
    }
}

#[derive(Clone, Copy, Debug)]
enum Piece<'a> {
    /// Printable ASCII: one cluster and one cell per byte.
    Ascii(&'a str),
    Cluster(&'a str),
}

fn is_printable_ascii(b: u8) -> bool {
    b.wrapping_sub(0x20) < 0x5f
}

/// A branchless fold over 64-byte blocks lets long runs vectorize.
fn printable_prefix(bytes: &[u8]) -> usize {
    let mut run = 0;
    for block in bytes.chunks(64) {
        if block.iter().fold(true, |ok, &b| ok & is_printable_ascii(b)) {
            run += block.len();
        } else {
            return run + block.iter().take_while(|&&b| is_printable_ascii(b)).count();
        }
    }
    run
}

fn contiguous(slice: RopeSlice<'_>) -> Cow<'_, str> {
    match slice.as_str() {
        Some(s) => Cow::Borrowed(s),
        None => Cow::Owned(slice.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use unicode_segmentation::UnicodeSegmentation;

    use super::*;

    const DISPLAY: ColumnUnit = ColumnUnit::Display { tab: 4 };

    #[test]
    fn a_cr_can_join_the_next_part_or_the_unchanged_tail() {
        let head = Text::from("a\r");
        let mut text = head.appended(&Text::from("\nb\rc\n"));
        assert_eq!(text.with_cr_lines(), &Text::from("a\r\nb\nc\n"));
        let mut change = ChangeSet::builder(text.len());
        change.replace(4..6, "d\r");
        change.build().apply(&mut text);
        assert_eq!(text.with_cr_lines(), &Text::from("a\r\nbd\r\n"));
        assert!(std::ptr::eq(text.with_cr_lines(), &text));
        assert_eq!(head.with_cr_lines(), &Text::from("a\n"));
    }

    #[test]
    fn an_edited_text_knows_the_ends_it_shares_with_the_texts_it_was() {
        let first = Text::from("0123456789");
        let mut text = first.clone();
        let mut b = ChangeSet::builder(10);
        b.insert(2, "ab").delete(6..7);
        b.build().apply(&mut text);
        assert_eq!(text.slice(0..text.len()).to_string(), "01ab2345789");
        assert_eq!(
            text.shared_ends(&first),
            Some((2, 3)),
            "before the first edit, after the last"
        );
        let second = text.clone();
        let mut b = ChangeSet::builder(11);
        b.replace(9..10, "x");
        b.build().apply(&mut text);
        assert_eq!(text.shared_ends(&second), Some((9, 1)));
        assert_eq!(text.shared_ends(&first), Some((2, 1)), "the narrower of each end");
        assert_eq!(text.shared_ends(&text.clone()), Some((11, 11)));
        assert_eq!(
            text.shared_ends(&Text::from("01ab23457x9")),
            None,
            "an unrelated text"
        );
        for _ in 0..KEPT {
            let mut b = ChangeSet::builder(text.len());
            b.insert(0, "y");
            b.build().apply(&mut text);
        }
        assert_eq!(text.shared_ends(&first), None, "forgotten after a few edits");
    }

    #[test]
    fn graphemes_cross_rope_chunks() {
        let text = format!("{}e\u{301}{}", "a".repeat(5_000), "b".repeat(5_000));
        let t = Text::from(text.as_str());
        assert!(t.rope().chunks().count() > 1);
        for p in [0, 4_999, 5_000, 5_003, 9_000] {
            let want = text[p..]
                .graphemes(true)
                .next()
                .map_or(text.len(), |g| p + g.len());
            assert_eq!(t.grapheme_next(p), want, "next from {p}");
        }
        assert_eq!(t.grapheme_prev(5_003), 5_000);
    }

    #[test]
    fn columns_in_every_unit() {
        let t = Text::from("x\na\tb日👍🏽c\r\n");
        let c = t.line_range(1).start + "a\tb日👍🏽".len();
        assert_eq!(t.to_line_col(c, ColumnUnit::Byte), (1, 14));
        assert_eq!(t.to_line_col(c, ColumnUnit::Char), (1, 6));
        assert_eq!(t.to_line_col(c, ColumnUnit::Utf16), (1, 8));
        assert_eq!(t.to_line_col(c, DISPLAY), (1, 9));
        for unit in [ColumnUnit::Byte, ColumnUnit::Char, ColumnUnit::Utf16, DISPLAY] {
            let (l, col) = t.to_line_col(c, unit);
            assert_eq!(t.from_line_col(l, col, unit), c, "{unit:?}");
        }
        let eol = t.line_range(1).end;
        assert_eq!(
            t.to_line_col(eol + 1, DISPLAY),
            (1, 10),
            "the CR of the break takes no cells"
        );
    }

    #[test]
    fn display_columns_snap_past_tabs_and_wide_clusters() {
        let t = Text::from("a\tb日c");
        assert_eq!(t.from_line_col(0, 1, DISPLAY), 1);
        assert_eq!(t.from_line_col(0, 2, DISPLAY), 2, "inside the TAB");
        assert_eq!(t.from_line_col(0, 4, DISPLAY), 2);
        assert_eq!(t.from_line_col(0, 6, DISPLAY), 6, "inside 日");
        assert_eq!(t.from_line_col(0, 99, DISPLAY), t.len(), "clamped to the line");
        assert_eq!(t.from_line_col(7, 0, DISPLAY), t.len(), "clamped to the text");
        assert_eq!(t.from_line_col(0, 1, ColumnUnit::Byte), 1);
        assert_eq!(t.from_line_col(0, 4, ColumnUnit::Byte), 3, "inside 日");
    }

    #[test]
    fn display_columns_resume_from_marks() {
        let line = "ab\te\u{301}日👩\u{200d}💻x\u{1}".repeat(200) + &"y".repeat(5000);
        let t = Text::from(format!("{line}\nend").as_str());
        let boundaries: Vec<usize> = line.grapheme_indices(true).map(|(at, _)| at).collect();
        let mut marks = Vec::new();
        let end = t.display_column_from(0, 0, line.len(), 4, 256, |at, col| marks.push((at, col)));
        assert_eq!(t.to_line_col(line.len(), DISPLAY), (0, end));
        assert!(marks.len() >= line.len() / 300, "{} marks", marks.len());
        let mut last = 0;
        for &(at, col) in &marks {
            assert!(at >= last + 256 && at < line.len(), "spacing at {at}");
            assert!(boundaries.binary_search(&at).is_ok(), "{at} is a boundary");
            assert_eq!(t.to_line_col(at, DISPLAY), (0, col), "column at {at}");
            let resumed = t.display_column_from(at, col, line.len(), 4, usize::MAX, |_, _| {});
            assert_eq!(resumed, end, "resumed at {at}");
            last = at;
        }
        let cut = line.len() - 3;
        assert_eq!(
            t.display_column_from(marks[1].0, marks[1].1, cut, 4, usize::MAX, |_, _| {}),
            t.to_line_col(cut, DISPLAY).1
        );
    }

    #[test]
    fn display_columns_walk_across_chunks() {
        let line = "ab\te\u{301}日👩\u{200d}💻1\u{fe0f}\u{20e3}x\u{1}🇯🇵".repeat(300);
        let t = Text::from(format!("{line}\nend").as_str());
        let clusters: Vec<usize> = line.grapheme_indices(true).map(|(at, _)| at).collect();
        let split = t
            .rope()
            .chunks()
            .scan(0, |end, chunk| {
                *end += chunk.len();
                Some(*end)
            })
            .filter(|end| *end < line.len() && clusters.binary_search(end).is_err())
            .count();
        assert!(split > 0, "some chunk boundary splits a cluster");
        let width = |cut: usize| {
            line[..cut]
                .graphemes(true)
                .fold(0, |col, g| col + cells_at(g, col, 4))
        };
        let offset = |c: usize| {
            let mut col = 0;
            for (at, g) in line.grapheme_indices(true) {
                if col >= c {
                    return at;
                }
                col += cells_at(g, col, 4);
            }
            line.len()
        };
        for (p, _) in line.char_indices().step_by(3).chain([(line.len(), ' ')]) {
            let col = width(p);
            assert_eq!(t.to_line_col(p, DISPLAY), (0, to_u32(col)), "column of {p}");
            assert_eq!(
                t.from_line_col(0, to_u32(col), DISPLAY),
                offset(col),
                "position of {col}"
            );
        }
        assert_eq!(t.from_line_col(0, u32::MAX, DISPLAY), line.len());
    }
}
