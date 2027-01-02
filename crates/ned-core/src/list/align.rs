// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Align result rows at display time so edits, copies and match offsets still use `file:line:text`.
//! Count rows when placed and reset the counts when the buffer is emptied.

use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::ops::{Range, RangeInclusive};

use ned_base::{BufferId, Pos, ViewId};
use ned_layout::{DecorSource, DecorVisit};
use ned_text::{Decoration, Text};
use rustc_hash::FxHasher;

use super::index::ItemRanges;
use super::look::{self, Counts, Tally};
use crate::buffer::Buffer;
use crate::decor::lines::{LineDecor, WithLines};
use crate::editor::Editor;

pub use super::look::RowsLook;

/// The longest prefix read, in bytes: a longer one makes no row.
const MAX_PREFIX: usize = 1024;

/// Limit the search for a matching grep row to `rg -C 32`.
const MAX_CONTEXT: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowShape {
    /// `file:line:` (the grep rules' `grep-0`) or `file\0line:` (rg's `--null`).
    Grep,
    /// Occur lines use `%7d:` with blank continuation numbers. Exported locations use grep prefixes.
    Lines,
}

#[derive(Debug)]
pub struct RowAlign {
    shape: RowShape,
    /// Width of the widest exported `line:column` location, or zero for line numbers alone.
    pub(super) location_width: usize,
    /// Changes when rows are counted or their location column is updated. A view must lay out the
    /// lines again when compilation adds items to earlier output without changing the text.
    placed: u64,
    pub(super) counts: Counts,
}

impl RowAlign {
    pub(super) fn shape(&self) -> RowShape {
        self.shape
    }
}

pub fn enable(buffer: &mut Buffer, shape: RowShape) {
    buffer.ext.insert(RowAlign {
        shape,
        location_width: 0,
        placed: 0,
        counts: Counts::default(),
    });
}

pub fn disable(buffer: &mut Buffer) {
    buffer.ext.remove::<RowAlign>();
}

pub fn reset(buffer: &mut Buffer) {
    if let Some(align) = buffer.ext.get_mut::<RowAlign>() {
        align.location_width = 0;
        align.counts.reset();
    }
}

pub fn widen_locations(buffer: &mut Buffer, width: usize) {
    if let Some(align) = buffer.ext.get_mut::<RowAlign>() {
        align.location_width = align.location_width.max(width);
        align.placed = align.placed.wrapping_add(1);
    }
}

pub fn draws(buffer: &Buffer) -> bool {
    buffer.ext.get::<RowAlign>().is_some()
}

pub fn placings(buffer: &Buffer) -> Option<u64> {
    buffer.ext.get::<RowAlign>().map(|align| align.placed)
}

/// Count context lines too. The new items must already be in the index.
pub fn widen_rows(buffer: &mut Buffer, range: Range<Pos>) {
    let Some(align) = buffer.ext.get::<RowAlign>() else {
        return;
    };
    let reader = Reader::new(buffer, align.shape);
    let touched = lines(reader.text, range);
    let (first, last) = (*touched.start(), *touched.end());
    let before = (0..first).rev().take(MAX_CONTEXT);
    let after = (last + 1..reader.text.line_count()).take(MAX_CONTEXT);
    let context = |line| reader.context_row(line).map(|row| (line, row));
    let rows = touched
        .filter_map(|line| reader.row(line).map(|row| (line, row)))
        .chain(before.map_while(context))
        .chain(after.map_while(context));
    let mut tally = Tally::default();
    for (line, row) in rows {
        tally.count(&reader, line, &row);
    }
    if tally.is_empty() {
        return;
    }
    if let Some(align) = buffer.ext.get_mut::<RowAlign>() {
        align.placed = align.placed.wrapping_add(1);
        align.counts.add(tally);
    }
}

pub fn view_look(ed: &Editor, b: BufferId, view: ViewId) -> Option<RowsLook> {
    look::of(ed, b, view)
}

pub fn prefix(shape: RowShape, line: &str) -> Option<usize> {
    parts(shape, line).map(|parts| parts.len)
}

/// The parts of a row's prefix, in bytes from the start of its line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Parts {
    pub(crate) len: usize,
    pub(crate) file: Option<Range<usize>>,
    /// The line number's digits; empty for an occur continuation line (`       :`).
    pub(crate) number: Range<usize>,
    /// Whether the row is a context line of a grep row (`rg -C`), which no item holds.
    pub(crate) context: bool,
}

pub(crate) fn parts(shape: RowShape, line: &str) -> Option<Parts> {
    match shape {
        RowShape::Grep => grep_parts(line),
        RowShape::Lines => number_parts(line).or_else(|| grep_parts(line)),
    }
}

/// Only the NUL separator allows colons in file names.
/// Keep the colon form in sync with the `grep-0` rule.
fn grep_parts(line: &str) -> Option<Parts> {
    let bytes = line.as_bytes();
    if let Some(nul) = bytes.iter().position(|&b| b == 0)
        && nul > 0
    {
        let digits = digits(&bytes[nul + 1..]);
        if digits > 0 && bytes.get(nul + 1 + digits) == Some(&b':') {
            return Some(Parts {
                len: nul + digits + 2,
                file: Some(0..nul),
                number: nul + 1..nul + 1 + digits,
                context: false,
            });
        }
    }
    let colon = bytes.iter().position(|&b| b == b':')?;
    if colon == 0 || bytes[colon - 1] == b'/' {
        return None;
    }
    let mut at = colon + 1;
    at += blanks(&bytes[at..]);
    let number = digits(&bytes[at..]);
    if number == 0 || bytes[at] == b'0' {
        return None;
    }
    let digits_at = at;
    at += number;
    at += blanks(&bytes[at..]);
    (bytes.get(at) == Some(&b':')).then(|| Parts {
        len: at + 1,
        file: Some(0..colon),
        number: digits_at..digits_at + number,
        context: false,
    })
}

/// `rg` marks context as `file-12-` or, with `--null`, `file\0` followed by `12-`.
fn context_parts(line: &str, file: &str) -> Option<Parts> {
    let rest = line.strip_prefix(file)?.as_bytes();
    let number = digits(rest.get(1..)?);
    let shaped = matches!(rest[0], b'-' | 0) && number > 0 && rest.get(1 + number) == Some(&b'-');
    shaped.then(|| Parts {
        len: file.len() + number + 2,
        file: Some(0..file.len()),
        number: file.len() + 1..file.len() + 1 + number,
        context: true,
    })
}

fn number_parts(line: &str) -> Option<Parts> {
    let bytes = line.as_bytes();
    let colon = bytes.iter().position(|&b| b == b':')?;
    let numbered = colon > 0 && bytes[..colon].iter().all(|&b| b == b' ' || b.is_ascii_digit());
    let first = blanks(bytes);
    numbered.then_some(Parts {
        len: colon + 1,
        file: None,
        number: first.min(colon)..colon,
        context: false,
    })
}

fn digits(bytes: &[u8]) -> usize {
    bytes.iter().take_while(|b| b.is_ascii_digit()).count()
}

fn blanks(bytes: &[u8]) -> usize {
    bytes.iter().take_while(|&&b| b == b' ' || b == b'\t').count()
}

fn lines(text: &Text, range: Range<Pos>) -> RangeInclusive<u32> {
    let last = text.line_of(if range.end > range.start {
        range.end - 1
    } else {
        range.start
    });
    text.line_of(range.start)..=last
}

#[derive(Clone, Debug)]
pub(crate) struct Row<'a> {
    pub(crate) start: Pos,
    pub(crate) end: Pos,
    /// The line's first [`MAX_PREFIX`] bytes.
    pub(crate) head: Cow<'a, str>,
    pub(crate) parts: Parts,
}

impl Row<'_> {
    pub(crate) fn text_start(&self) -> Pos {
        self.start + self.parts.len
    }

    pub(crate) fn file(&self) -> Option<&str> {
        self.parts.file.clone().map(|file| &self.head[file])
    }

    pub(crate) fn number(&self) -> &str {
        &self.head[self.parts.number.clone()]
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Reader<'a> {
    pub(crate) text: &'a Text,
    items: ItemRanges<'a>,
    pub(crate) shape: RowShape,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buffer: &'a Buffer, shape: RowShape) -> Self {
        Reader {
            text: buffer.text(),
            items: buffer.items.ranges(),
            shape,
        }
    }

    fn holds(&self, line: u32) -> bool {
        self.items.hold(self.text.line_range(line).start)
    }

    /// An edit at the start of a field can move its item past the line start.
    pub(crate) fn is_summary(&self, line: u32) -> bool {
        !self.items.lie_on(self.text.line_range(line))
    }

    /// Require an indexed item as well as a prefix so headers stay untouched. Grep context has no item.
    pub(crate) fn row(&self, line: u32) -> Option<Row<'a>> {
        let range = self.text.line_range(line);
        if range.is_empty() {
            return None;
        }
        let head = self.head(range.clone());
        let parts = if self.items.hold(range.start) {
            parts(self.shape, &head)?
        } else {
            self.context_parts(line, &head)?
        };
        Some(Row {
            start: range.start,
            end: range.end,
            head,
            parts,
        })
    }

    fn context_row(&self, line: u32) -> Option<Row<'a>> {
        if self.holds(line) { None } else { self.row(line) }
    }

    fn context_parts(&self, line: u32, head: &str) -> Option<Parts> {
        if self.shape != RowShape::Grep {
            return None;
        }
        let of_row = |row: Option<Cow<'_, str>>| {
            let row = row?;
            let file = grep_parts(&row)?.file?;
            context_parts(head, &row[file])
        };
        of_row(self.nearest_row((0..line).rev()))
            .or_else(|| of_row(self.nearest_row(line + 1..self.text.line_count())))
    }

    /// Empty lines and `--` group separators end grep context.
    fn nearest_row(&self, lines: impl Iterator<Item = u32>) -> Option<Cow<'a, str>> {
        for line in lines.take(MAX_CONTEXT + 1) {
            let range = self.text.line_range(line);
            if range.is_empty() {
                return None;
            }
            let head = self.head(range.clone());
            if self.items.hold(range.start) {
                return Some(head);
            }
            if head.starts_with("--") {
                return None;
            }
        }
        None
    }

    pub(crate) fn head(&self, range: Range<Pos>) -> Cow<'a, str> {
        let end = self
            .text
            .floor_char_boundary(range.end.min(range.start + MAX_PREFIX));
        self.text.slice(range.start..end).to_cow()
    }
}

#[derive(Debug)]
pub struct Aligned<'a, S> {
    store: WithLines<'a, S>,
    rows: Option<(look::LookRows<'a>, u64)>,
}

impl<'a, S> Aligned<'a, S> {
    pub fn new(store: S, buffer: &'a Buffer, look: Option<&RowsLook>) -> Self {
        let rows = look
            .zip(buffer.ext.get::<RowAlign>())
            .map(|(look, align)| (look::LookRows::new(buffer, align, *look), align.placed));
        Aligned {
            store: WithLines::new(store, LineDecor::doc(buffer)),
            rows,
        }
    }
}

impl<S: DecorSource> DecorSource for Aligned<'_, S> {
    fn epoch(&self) -> u64 {
        let Some((rows, placed)) = &self.rows else {
            return self.store.epoch();
        };
        let mut h = FxHasher::default();
        (self.store.epoch(), rows.epoch(*placed)).hash(&mut h);
        h.finish()
    }

    fn each(&self, range: Range<Pos>, f: &mut dyn FnMut(Range<Pos>, &Decoration)) {
        self.each_with_id(range, &mut |range, _, decoration| f(range, decoration));
    }

    fn each_with_id(&self, range: Range<Pos>, f: &mut DecorVisit<'_>) {
        self.store.each_with_id(range.clone(), f);
        let Some((rows, _)) = &self.rows else {
            return;
        };
        let mut found = |decoration: Decoration| {
            let start = decoration.range.start;
            if range.contains(&start) {
                f(decoration.range.clone(), None, &decoration);
            }
        };
        for line in lines(rows.text(), range.clone()) {
            rows.line(line, &mut found);
        }
    }

    fn is_empty(&self) -> bool {
        self.rows.is_none() && self.store.is_empty()
    }
}
