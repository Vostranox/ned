// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! L1 caches by line number within a view. L2 shares layouts by content across views,
//! edits and undo. Truncated lines may cache only a prefix. Long lines stay in the rope
//! and use checkpoints. They ignore decorations that move breaks.
//! Both caches admit a layout even when it takes them over their byte budgets.

use std::hash::{Hash, Hasher};
use std::mem;
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use ned_base::{BufferId, Pos};
use ned_text::Text;
use rustc_hash::{FxHashMap, FxHasher};
use smallvec::SmallVec;
use xxhash_rust::xxh3::xxh3_128;

use crate::block::Shape;
use crate::breaks::{
    LineLayout, Measure, Placed, ProseWidths, RowSpan, RowState, Unit, break_from, break_measured,
    place_elems, prose_widths,
};
use crate::conv::u32_of;
use crate::elements::{Elem, ElemKind, LineDecor, Piece, SizedText, elements, elements_with};
use crate::fast::{is_plain_ascii, rows_from};
use crate::fold::FoldSpan;
use crate::params::{LayoutParams, WrapMode};
use crate::view::{Doc, LineDecos};

pub const L1_BYTES: usize = 1 << 20;

const L1_LINES: usize = 4096;

const ROW_COUNTS: usize = 1 << 15;

/// Per generation, assuming about 3 KiB per line.
pub const L2_LINES: usize = 1024;

/// L2 byte budget, both generations together.
pub const L2_BYTES: usize = 3 << 20;

/// Lines longer than this many bytes use checkpoints and keep their text in the rope.
pub const LONG_LINE: usize = 64 * 1024;

/// Lines longer than this many bytes get no whitespace marks.
pub const DEGRADE_BYTES: usize = 20_000;

pub const CHECKPOINT_ROWS: u32 = 64;

/// The width of the pseudo-rows a truncated long line is checkpointed by (cells).
const PSEUDO_COLS: u32 = 64;

const LONG_LINES: usize = 4;

const WINDOWS: usize = 2;

/// Keep layouts for both widths when the line number gutter gains and loses a digit.
const PARAM_SETS: usize = 8;

pub(crate) const DECO_WINDOW: u32 = 64;

/// Try twice the requested reach so scrolling right rarely needs another layout.
const MIN_PREFIX_BYTES: u32 = 512;

/// Elements between two logical-x marks of a truncated line.
const MARK_ELEMS: usize = 64;

/// Probe for non-plain bytes near the edit before paying to compare suffixes.
const NEAR_BYTES: usize = 64 * 1024;

/// Recompute breaks near the edit in case a cluster crosses the changed boundary.
const REBASE_MARGIN: u32 = 256;

/// May hold just a window of rows. Byte offsets still count from the line start.
#[derive(Debug)]
pub struct CachedLine {
    pub layout: LineLayout,
    /// Empty for plain lines, where element `i` is byte `i`.
    elems: Vec<Elem>,
    pub text: Box<str>,
    /// One cell per byte, with no decorations moving breaks.
    pub ascii: bool,
    text_base: u32,
    row_base: u32,
    /// Long lines may have more rows than we have counted.
    rows_total: u32,
    next: Option<RowSpan>,
    pieces: Box<[Piece]>,
    sized: Box<[SizedText]>,
    prose: Option<ProseWidths>,
    /// False for a truncated prefix that can grow. A long-line window is always complete.
    complete: bool,
    /// Logical x at each mark lets horizontal scrolling skip offscreen elements.
    marks: Box<[u64]>,
}

impl CachedLine {
    fn whole(layout: LineLayout, elems: Vec<Elem>, text: &str, ascii: bool) -> Self {
        let rows_total = u32_of(layout.rows.len());
        Self {
            layout,
            elems,
            text: Box::from(text),
            ascii,
            text_base: 0,
            row_base: 0,
            rows_total,
            next: None,
            pieces: Box::new([]),
            sized: Box::new([]),
            prose: None,
            complete: true,
            marks: Box::new([]),
        }
    }

    /// Direction of the first strong character. A full scan with none gives `Some(false)`.
    /// `None` means the cached text is insufficient, so the builder must check the document.
    pub fn rtl_hint(&self) -> Option<bool> {
        use crate::build::runs::guides::{SCAN, first_strong_rtl};
        if self.text_base != 0 {
            return None;
        }
        let end = floor_boundary(&self.text, SCAN);
        match first_strong_rtl(self.text.get(..end).unwrap_or_default()) {
            Some(rtl) => Some(rtl),
            None if self.text.len() >= SCAN || self.text.len() == self.layout.len as usize => Some(false),
            None => None,
        }
    }

    pub fn bytes(&self) -> usize {
        let rows = if self.layout.rows.spilled() {
            self.layout.rows.capacity() * mem::size_of::<RowSpan>()
        } else {
            0
        };
        let pieces: usize = self
            .pieces
            .iter()
            .map(|p| mem::size_of::<Piece>() + p.text.text.len())
            .sum();
        mem::size_of::<Self>()
            + self.text.len()
            + self.elems.capacity() * mem::size_of::<Elem>()
            + rows
            + pieces
            + self.sized.len() * mem::size_of::<SizedText>()
            + self.prose.as_ref().map_or(0, |w| mem::size_of_val(&**w))
            + mem::size_of_val(&*self.marks)
    }

    pub fn rows(&self) -> u32 {
        self.rows_total
    }

    pub fn len(&self) -> u32 {
        self.layout.len
    }

    pub fn is_empty(&self) -> bool {
        self.layout.len == 0
    }

    pub fn measure(&self, p: &LayoutParams) -> Measure {
        let m = Measure::new(p, self.layout.unit);
        match &self.prose {
            None => m,
            Some(widths) => m.with_prose(Some(Arc::clone(widths))),
        }
    }

    pub fn held(&self) -> Range<u32> {
        let n = u32_of(self.layout.rows.len());
        self.row_base..self.row_base + n
    }

    /// A truncated prefix must reach past the right edge to tell whether more text follows.
    pub fn covers(&self, want: Want, p: &LayoutParams) -> bool {
        // A long-line window may be only one group of a fully counted line.
        if self.complete && (self.text_base != 0 || self.text.len() < self.len() as usize) {
            let held = self.text_range();
            return match want {
                Want::Row(row) => self.held().contains(&row) && p.wrap != WrapMode::None,
                Want::Pos(rel) => held.contains(&rel) || (rel == self.len() && held.end == rel),
                Want::Span(from, to) => self.layout.rows.first().is_some_and(|span| {
                    span.first_lx() <= u64::from(from)
                        && self
                            .layout
                            .rows
                            .last()
                            .is_some_and(|last| last.start_lx + u64::from(last.cells) >= u64::from(to))
                }),
            };
        }
        if self.complete {
            return true;
        }
        match want {
            Want::Row(_) => true,
            Want::Pos(rel) => rel < self.text_range().end,
            Want::Span(_, to) => self.layout.total_cells > self.measure(p).line_units(to),
        }
    }

    /// Row `sub`, held or the one right after the rows held.
    pub fn span(&self, sub: u32) -> Option<&RowSpan> {
        let i = sub.checked_sub(self.row_base)? as usize;
        match self.layout.rows.get(i) {
            Some(row) => Some(row),
            None if i == self.layout.rows.len() => self.next.as_ref(),
            None => None,
        }
    }

    /// A row holding only the rest of a TAB starts at the byte after the TAB.
    pub fn row_start(&self, sub: u32) -> u32 {
        self.span(sub).map_or(0, |span| span.start)
    }

    pub fn is_last(&self, sub: u32) -> bool {
        self.span(sub + 1).is_none()
    }

    pub fn next_start(&self, sub: u32) -> u32 {
        self.span(sub + 1).map_or(self.layout.len, |r| r.start)
    }

    /// Plain windows use line-relative byte indices. Other windows index their local elements.
    pub fn elem_range(&self, sub: u32) -> Range<usize> {
        let Some(span) = self.span(sub) else {
            return 0..0;
        };
        let end = match self.span(sub + 1) {
            Some(next) => next.first_elem as usize,
            None if self.ascii => self.text_base as usize + self.text.len(),
            None => self.elems.len(),
        };
        span.first_elem as usize..end
    }

    pub fn elem(&self, i: usize) -> Elem {
        if self.ascii {
            let byte = self
                .text
                .as_bytes()
                .get(i.wrapping_sub(self.text_base as usize))
                .copied()
                .unwrap_or(b' ');
            return Elem::ascii(u32_of(i), byte);
        }
        self.elems.get(i).copied().unwrap_or(Elem::ascii(0, b' '))
    }

    pub fn elem_text(&self, i: usize) -> &str {
        let e = self.elem(i);
        if e.kind != ElemKind::Virtual {
            return self.text_of(e.start..e.end);
        }
        self.virtual_text(i, i)
    }

    /// The text of virtual elements `first..=last` (of one piece).
    pub fn virtual_text(&self, first: usize, last: usize) -> &str {
        let (head, tail) = (self.elem(first), self.elem(last));
        let Some(piece) = self.pieces.get(usize::from(head.piece)) else {
            return "";
        };
        let end = match self.elems.get(last + 1) {
            Some(next) if next.kind == ElemKind::Virtual && next.piece == tail.piece => {
                usize::from(next.offset)
            }
            _ => piece.text.text.len(),
        };
        piece
            .text
            .text
            .get(usize::from(head.offset)..end)
            .unwrap_or_default()
    }

    /// The text of line-relative bytes `r` (inside the text held).
    pub fn text_of(&self, r: Range<u32>) -> &str {
        let base = self.text_base;
        let (start, end) = (
            r.start.saturating_sub(base) as usize,
            r.end.saturating_sub(base) as usize,
        );
        self.text.get(start..end).unwrap_or_default()
    }

    pub fn text_range(&self) -> Range<u32> {
        let end = self.text_base as usize + self.text.len();
        self.text_base..u32_of(end)
    }

    pub fn pieces(&self) -> &[Piece] {
        &self.pieces
    }

    pub fn sized(&self) -> &[SizedText] {
        &self.sized
    }

    pub fn place(&self, sub: u32, m: &Measure, out: &mut Vec<Placed>) {
        out.clear();
        let Some(span) = self.span(sub) else {
            return;
        };
        let range = self.elem_range(sub);
        if self.ascii {
            place_elems(span, range.map(|i| (i, self.elem(i))), m, out);
        } else {
            let first = range.start;
            let elems = self.elems.get(range).unwrap_or_default();
            place_elems(
                span,
                elems.iter().copied().enumerate().map(|(k, e)| (first + k, e)),
                m,
                out,
            );
        }
    }

    /// Placement may start before `from`, at the preceding mark. Both bounds use line units.
    pub fn place_span(&self, m: &Measure, from: u64, to: u64, out: &mut Vec<Placed>) {
        out.clear();
        let Some((first, lx)) = self.start_near(|marks| marks.partition_point(|&x| x <= from), from) else {
            return;
        };
        let mut lx = lx;
        for i in first..self.elem_range(0).end {
            if lx >= to {
                break;
            }
            let e = self.elem(i);
            let w = m.width(&e, lx);
            out.push(Placed {
                index: u32_of(i),
                x: lx,
                w,
            });
            lx += u64::from(w);
        }
    }

    pub fn place_near(&self, m: &Measure, rel: u32, out: &mut Vec<Placed>) {
        out.clear();
        let range = self.elem_range(0);
        // Include inline text anchored at `rel` as well as the cluster containing it.
        let before = if self.ascii {
            (rel as usize).clamp(range.start, range.end) - range.start
        } else {
            self.elems
                .get(range.clone())
                .unwrap_or_default()
                .partition_point(|e| e.start < rel && e.end <= rel)
        };
        let Some((first, lx)) = self.start_near(|_| before / MARK_ELEMS + 1, before as u64) else {
            return;
        };
        let mut lx = lx;
        for i in first..range.end {
            let e = self.elem(i);
            if e.start > rel {
                break;
            }
            let w = m.width(&e, lx);
            out.push(Placed {
                index: u32_of(i),
                x: lx,
                w,
            });
            lx += u64::from(w);
        }
    }

    /// `mark` counts marks at or before the target. Plain rows use `from` directly.
    fn start_near(&self, mark: impl FnOnce(&[u64]) -> usize, from: u64) -> Option<(usize, u64)> {
        let span = *self.span(0)?;
        let range = self.elem_range(0);
        if self.ascii {
            let skip = from.saturating_sub(span.start_lx).min(range.len() as u64);
            return Some((range.start + skip as usize, span.start_lx + skip));
        }
        let k = mark(&self.marks).saturating_sub(1);
        Some(match self.marks.get(k) {
            Some(&lx) => (range.start + k * MARK_ELEMS, lx),
            None => (range.start, span.first_lx()),
        })
    }

    pub fn stored(&self) -> &[Elem] {
        &self.elems
    }

    /// The last row holds the end of line.
    pub fn row_of(&self, rel: u32) -> u32 {
        let i = self.layout.rows.partition_point(|r| r.start <= rel).max(1) - 1;
        self.row_base + u32_of(i)
    }

    pub fn last_elem_start(&self, sub: u32) -> Option<u32> {
        let range = self.elem_range(sub);
        range
            .end
            .checked_sub(1)
            .filter(|&i| i >= range.start)
            .map(|i| self.elem(i).start)
    }
}

fn lx_marks(elems: &[Elem], m: &Measure, lx: u64) -> (Box<[u64]>, u64) {
    let mut marks = Vec::with_capacity(elems.len() / MARK_ELEMS + 1);
    let mut lx = lx;
    for (i, e) in elems.iter().enumerate() {
        if i % MARK_ELEMS == 0 {
            marks.push(lx);
        }
        lx += u64::from(m.width(e, lx));
    }
    (marks.into_boxed_slice(), lx)
}

#[derive(Clone, Debug)]
pub struct LineAt {
    pub start: Pos,
    pub cached: Arc<CachedLine>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Want {
    Row(u32),
    /// The row holding line-relative byte `rel`.
    Pos(u32),
    /// The elements between logical x `from` and `to` (cells) of a truncated line.
    Span(u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct LineKey {
    hash: u128,
    len: u32,
    decor: u64,
}

type ParamKey = (u32, LineKey);

/// Two generations approximate LRU by promoting hits in the older one.
#[derive(Clone, Debug, Default)]
struct ContentCache {
    recent: FxHashMap<ParamKey, Arc<CachedLine>>,
    older: FxHashMap<ParamKey, Arc<CachedLine>>,
    recent_bytes: usize,
    older_bytes: usize,
}

impl ContentCache {
    fn get(&mut self, key: ParamKey) -> Option<Arc<CachedLine>> {
        if let Some(line) = self.recent.get(&key) {
            return Some(line.clone());
        }
        let line = self.older.remove(&key)?;
        self.older_bytes -= line.bytes();
        self.insert(key, line.clone());
        Some(line)
    }

    fn insert(&mut self, key: ParamKey, line: Arc<CachedLine>) {
        if let Some(old) = self.recent.remove(&key) {
            self.recent_bytes -= old.bytes();
        }
        if let Some(old) = self.older.remove(&key) {
            self.older_bytes -= old.bytes();
        }
        if self.recent.len() >= L2_LINES || self.recent_bytes >= L2_BYTES / 2 {
            self.older = mem::take(&mut self.recent);
            self.older_bytes = mem::take(&mut self.recent_bytes);
        }
        self.recent_bytes += line.bytes();
        self.recent.insert(key, line);
    }

    fn bytes(&self) -> usize {
        self.recent_bytes + self.older_bytes
    }
}

#[derive(Debug, Default)]
struct Layouts {
    params: SmallVec<[(LayoutParams, u32); 4]>,
    next_id: u32,
    lines: ContentCache,
}

impl Layouts {
    /// Retiring a parameter set leaves its layouts to age out of the generations.
    fn id(&mut self, params: &LayoutParams) -> u32 {
        match self.params.iter().position(|(p, _)| p == params) {
            Some(0) => self.params[0].1,
            Some(i) => {
                let entry = self.params.remove(i);
                let id = entry.1;
                self.params.insert(0, entry);
                id
            }
            None => {
                self.params.truncate(PARAM_SETS - 1);
                let id = self.next_id;
                self.next_id = self.next_id.wrapping_add(1);
                self.params.insert(0, (params.clone(), id));
                id
            }
        }
    }

    fn get(&mut self, params: &LayoutParams, key: LineKey) -> Option<Arc<CachedLine>> {
        let id = self.id(params);
        self.lines.get((id, key))
    }

    fn insert(&mut self, params: &LayoutParams, key: LineKey, line: Arc<CachedLine>) {
        let id = self.id(params);
        self.lines.insert((id, key), line);
    }

    fn bytes(&self) -> usize {
        self.lines.bytes()
    }
}

/// Clones share L2. Each view keeps its own L1.
#[derive(Clone, Debug, Default)]
pub struct LayoutStore(Arc<Mutex<Layouts>>);

impl LayoutStore {
    fn with<R>(&self, f: impl FnOnce(&mut Layouts) -> R) -> R {
        // A panic while the lock was held leaves only cached layouts behind, each of them valid.
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut guard)
    }

    pub fn bytes(&self) -> usize {
        self.with(|l| l.bytes())
    }
}

/// Copies of a text share its stamp but can have different decorations.
/// Use the stamp because queries can run between edits before the buffer version changes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Validity {
    stamp: u64,
    buffer: BufferId,
    decor: Option<u64>,
    fillers: u64,
    params: LayoutParams,
}

#[derive(Clone, Debug, Default)]
pub struct LineCache {
    valid_for: Option<Validity>,
    l1: FxHashMap<u32, LineAt>,
    l1_bytes: usize,
    rows: FxHashMap<u32, u32>,
    decos: FxHashMap<u32, Option<Arc<LineDecos>>>,
    shapes: FxHashMap<u32, Shape>,
    folds: FxHashMap<u32, Option<FoldSpan>>,
    long: Vec<LongLine>,
    /// The line number of the first long entry while the text and parameters stay the same.
    current_long: Option<u32>,
    l2: LayoutStore,
    text: String,
    scratch: Vec<Elem>,
    pieces: Vec<Piece>,
    misses: u64,
}

impl LineCache {
    /// For a long line this returns only the first window.
    pub fn line(&mut self, doc: &Doc<'_>, params: &LayoutParams, line: u32) -> LineAt {
        self.line_for(doc, params, line, Want::Row(0))
    }

    pub fn line_for(&mut self, doc: &Doc<'_>, params: &LayoutParams, line: u32, want: Want) -> LineAt {
        self.line_with(doc, params, line, |_| want)
    }

    pub fn line_holding(&mut self, doc: &Doc<'_>, params: &LayoutParams, line: u32, pos: Pos) -> LineAt {
        self.line_with(doc, params, line, |range| {
            Want::Pos(u32_of(pos.saturating_sub(range.start)))
        })
    }

    fn line_with(
        &mut self,
        doc: &Doc<'_>,
        params: &LayoutParams,
        line: u32,
        want: impl FnOnce(&Range<Pos>) -> Want,
    ) -> LineAt {
        self.validate(doc, params);
        // Successive rows of a wrapped line share its bounds and checkpoints.
        if self.current_long == Some(line) {
            let long = &mut self.long[0];
            let start = long.start;
            let want = want(&(start..start + long.len as usize));
            let cached = long.window(doc.text(), start, want);
            return LineAt { start, cached };
        }
        let range = match self.l1.get(&line) {
            Some(at) if at.cached.complete => return at.clone(),
            Some(at) => at.start..at.start + at.cached.len() as usize,
            None => doc.text().line_range(line),
        };
        let want = want(&range);
        if let Some(at) = self.l1.get(&line).filter(|at| at.cached.covers(want, params)) {
            return at.clone();
        }
        if range.len() > LONG_LINE {
            let start = range.start;
            let cached = self
                .long_entry(doc, params, line, range)
                .window(doc.text(), start, want);
            return LineAt { start, cached };
        }
        let at = self.lay_out(doc, params, line, range, want);
        self.remember(line, at.clone());
        at
    }

    fn remember(&mut self, line: u32, at: LineAt) {
        if let Some(old) = self.l1.remove(&line) {
            self.l1_bytes -= old.cached.bytes();
        }
        let bytes = at.cached.bytes();
        if self.l1.len() >= L1_LINES || self.l1_bytes + bytes > L1_BYTES {
            self.l1.clear();
            self.l1_bytes = 0;
        }
        self.l1_bytes += bytes;
        self.remember_rows(line, at.cached.rows());
        self.l1.insert(line, at);
    }

    pub fn keep(&mut self, doc: &Doc<'_>, params: &LayoutParams, line: u32) {
        self.validate(doc, params);
        if self.l1.contains_key(&line) {
            return;
        }
        let range = doc.text().line_range(line);
        if range.len() <= LONG_LINE {
            let at = self.lay_out(doc, params, line, range, Want::Row(0));
            self.remember(line, at);
        }
    }

    /// Walks retain row counts without keeping the layouts alive in L1.
    pub fn rows(&mut self, doc: &Doc<'_>, params: &LayoutParams, line: u32) -> u32 {
        self.rows_upto(doc, params, line, u32::MAX)
    }

    /// A finite cap lets a walk stop partway through a long line.
    pub fn rows_upto(&mut self, doc: &Doc<'_>, params: &LayoutParams, line: u32, cap: u32) -> u32 {
        self.validate(doc, params);
        if let Some(&rows) = self.rows.get(&line) {
            return rows.min(cap);
        }
        if let Some(at) = self.l1.get(&line) {
            let rows = at.cached.rows();
            self.remember_rows(line, rows);
            return rows.min(cap);
        }
        let range = doc.text().line_range(line);
        if range.len() <= LONG_LINE {
            let rows = self.lay_out(doc, params, line, range, Want::Row(0)).cached.rows();
            self.remember_rows(line, rows);
            return rows.min(cap);
        }
        if params.wrap == WrapMode::None {
            self.remember_rows(line, 1);
            return 1.min(cap);
        }
        let start = range.start;
        let long = self.long_entry(doc, params, line, range);
        let rows = long.rows_upto(doc.text(), start, cap);
        if let Some(total) = long.total_rows() {
            self.remember_rows(line, total);
        }
        rows
    }

    pub fn extends_past(&mut self, doc: &Doc<'_>, params: &LayoutParams, line: u32, cells: u32) -> bool {
        let range = self.line_bounds(doc, params, line);
        if range.len() <= LONG_LINE {
            let at = self.line_for(doc, params, line, Want::Span(cells, cells));
            let m = at.cached.measure(params);
            return at.cached.layout.total_cells > m.line_units(cells);
        }
        let start = range.start;
        self.long_entry(doc, params, line, range)
            .reaches(doc.text(), start, u64::from(cells))
    }

    pub(crate) fn line_bounds(&mut self, doc: &Doc<'_>, params: &LayoutParams, line: u32) -> Range<Pos> {
        self.validate(doc, params);
        match self.l1.get(&line) {
            Some(at) => at.start..at.start + at.cached.len() as usize,
            None => doc.text().line_range(line),
        }
    }

    pub(crate) fn decos(
        &mut self,
        doc: &Doc<'_>,
        params: &LayoutParams,
        line: u32,
    ) -> Option<Arc<LineDecos>> {
        doc.decor()?;
        self.validate(doc, params);
        if let Some(found) = self.decos.get(&line) {
            return found.clone();
        }
        let lines = self.decos_window(doc, line);
        if self.decos.len() + lines.len() > ROW_COUNTS {
            self.decos.clear();
        }
        for (l, decos) in lines.clone().zip(doc.decos_of_lines(lines)) {
            self.decos.entry(l).or_insert_with(|| decos.map(Arc::new));
        }
        self.decos.get(&line).cloned().flatten()
    }

    /// Fetch ahead in the likely direction of travel, inferred from the cached neighbours.
    fn decos_window(&self, doc: &Doc<'_>, line: u32) -> Range<u32> {
        let lines = doc.lines().max(1);
        if line >= lines {
            return line..line + 1;
        }
        let known = |l: u32| self.decos.contains_key(&l);
        let upward = line > 0 && known(line + 1) && !known(line - 1);
        if upward {
            let mut first = line;
            while first > 0 && line - first + 1 < DECO_WINDOW && !known(first - 1) {
                first -= 1;
            }
            first..line + 1
        } else {
            let mut end = line + 1;
            while end < lines && end - line < DECO_WINDOW && !known(end) {
                end += 1;
            }
            line..end
        }
    }

    pub(crate) fn remembered_shape(
        &mut self,
        doc: &Doc<'_>,
        params: &LayoutParams,
        line: u32,
    ) -> Option<Shape> {
        self.validate(doc, params);
        self.shapes.get(&line).cloned()
    }

    pub(crate) fn remember_shape(&mut self, line: u32, shape: Shape) {
        if self.shapes.len() >= ROW_COUNTS {
            self.shapes.clear();
        }
        self.shapes.insert(line, shape);
    }

    /// The fold hiding `line`, when remembered (`Some(None)`: no fold).
    pub(crate) fn remembered_fold(
        &mut self,
        doc: &Doc<'_>,
        params: &LayoutParams,
        line: u32,
    ) -> Option<Option<FoldSpan>> {
        self.validate(doc, params);
        self.folds.get(&line).cloned()
    }

    pub(crate) fn remember_fold(&mut self, line: u32, fold: Option<FoldSpan>) {
        if self.folds.len() >= ROW_COUNTS {
            self.folds.clear();
        }
        self.folds.insert(line, fold);
    }

    /// How many lines were laid out (L2 misses, and long lines found anew) so far.
    pub fn misses(&self) -> u64 {
        self.misses
    }

    /// Count only exclusive L1 layouts to avoid double-counting those shared with L2.
    pub fn bytes(&self) -> usize {
        let long: usize = self.long.iter().map(LongLine::bytes).sum();
        let own: usize = self
            .l1
            .values()
            .filter(|at| Arc::strong_count(&at.cached) == 1)
            .map(|at| at.cached.bytes())
            .sum();
        own + self.l2.bytes() + long
    }

    pub fn store(&self) -> &LayoutStore {
        &self.l2
    }

    pub fn share(&mut self, store: LayoutStore) {
        self.l2 = store;
    }

    #[cfg(test)]
    pub(crate) fn long_found(&self) -> Vec<(u32, bool)> {
        self.long.iter().map(|l| (l.rows, l.done)).collect()
    }

    fn validate(&mut self, doc: &Doc<'_>, params: &LayoutParams) {
        let stamp = doc.text().stamp();
        let buffer = doc.buffer();
        let decor = doc.decor_epoch();
        let fillers = doc.fillers_stamp();
        let valid = self.valid_for.as_ref().is_some_and(|v| {
            v.stamp == stamp
                && v.buffer == buffer
                && v.decor == decor
                && v.fillers == fillers
                && v.params == *params
        });
        if !valid {
            // Long-line checkpoints share the rope across edits, but never across buffers.
            if self.valid_for.as_ref().is_some_and(|v| v.buffer != buffer) {
                self.long.clear();
            }
            self.current_long = None;
            self.l1.clear();
            self.l1_bytes = 0;
            self.rows.clear();
            self.decos.clear();
            self.shapes.clear();
            self.folds.clear();
            self.valid_for = Some(Validity {
                stamp,
                buffer,
                decor,
                fillers,
                params: params.clone(),
            });
        }
    }

    fn remember_rows(&mut self, line: u32, rows: u32) {
        if self.rows.len() >= ROW_COUNTS {
            self.rows.clear();
        }
        self.rows.insert(line, rows);
    }

    fn lay_out(
        &mut self,
        doc: &Doc<'_>,
        params: &LayoutParams,
        line: u32,
        range: Range<Pos>,
        want: Want,
    ) -> LineAt {
        let text = doc.text();
        let start = range.start;
        self.text.clear();
        for chunk in text.chunks(range) {
            self.text.push_str(chunk);
        }
        let len = u32_of(self.text.len());
        let decos = self.decos(doc, params, line);
        let decor = decos.as_deref().map(|d| &d.layout).filter(|d| !d.is_empty());
        let key = LineKey {
            hash: xxh3_128(self.text.as_bytes()),
            len,
            decor: decor.map_or(0, decor_hash),
        };
        if let Some(cached) = self
            .l2
            .with(|l| l.get(params, key))
            .filter(|c| c.covers(want, params))
        {
            return LineAt { start, cached };
        }
        self.misses += 1;
        let cached = Arc::new(if params.wrap == WrapMode::None {
            self.build_truncated(params, len, decor, want)
        } else {
            self.build(params, len, decor)
        });
        self.l2.with(|l| l.insert(params, key, cached.clone()));
        LineAt { start, cached }
    }

    fn build(&mut self, params: &LayoutParams, len: u32, decor: Option<&LineDecor>) -> CachedLine {
        if decor.is_none() && is_plain_ascii(self.text.as_bytes()) {
            let m = Measure::new(params, Unit::Cell);
            let mut rows = SmallVec::new();
            rows_from(self.text.as_bytes(), 0, &m, 0, 0, usize::MAX, &mut rows);
            let layout = LineLayout {
                rows,
                total_cells: u64::from(len),
                len,
                unit: Unit::Cell,
            };
            return CachedLine::whole(layout, Vec::new(), &self.text, true);
        }
        self.elements_of(self.text.len(), params, decor);
        let prose = decor.and_then(|d| prose_widths(&self.text, &self.scratch, &d.sized, params));
        let m = Measure::of_text(&self.scratch, prose.clone(), params);
        let layout = break_measured(&self.scratch, &m, len);
        let mut line = CachedLine::whole(layout, mem::take(&mut self.scratch), &self.text, false);
        line.pieces = mem::take(&mut self.pieces).into_boxed_slice();
        if let Some(d) = decor {
            line.sized = d.sized.clone().into_boxed_slice();
        }
        line.prose = prose;
        line
    }

    fn build_truncated(
        &mut self,
        params: &LayoutParams,
        len: u32,
        decor: Option<&LineDecor>,
        want: Want,
    ) -> CachedLine {
        let (cells, bytes) = match want {
            Want::Row(_) => (params.text_cols, 0),
            Want::Pos(rel) => (0, rel.saturating_add(1)),
            Want::Span(_, to) => (to, 0),
        };
        let mut reach = cells.max(bytes).saturating_mul(2).max(MIN_PREFIX_BYTES) as usize;
        if decor.is_none() && is_plain_ascii(self.text.as_bytes()) {
            let cut = reach.min(self.text.len());
            let mut rows = SmallVec::new();
            let m = Measure::new(params, Unit::Cell);
            rows_from(&self.text.as_bytes()[..cut], 0, &m, 0, 0, 1, &mut rows);
            let layout = LineLayout {
                rows,
                total_cells: cut as u64,
                len,
                unit: Unit::Cell,
            };
            let mut line = CachedLine::whole(layout, Vec::new(), &self.text[..cut], true);
            line.complete = cut == self.text.len();
            return line;
        }
        loop {
            let complete = reach >= self.text.len();
            let mut cut = if complete {
                self.text.len()
            } else {
                floor_boundary(&self.text, reach)
            };
            self.elements_of(cut, params, decor);
            if !complete {
                // The slice may end inside a cluster: its last one is not trusted.
                let last = self.scratch.iter().rposition(Elem::is_buffer);
                cut = last.map_or(0, |i| self.scratch[i].start as usize);
                let keep = self.scratch.partition_point(|e| (e.start as usize) < cut);
                self.scratch.truncate(keep);
            }
            let prose = decor.and_then(|d| prose_widths(&self.text[..cut], &self.scratch, &d.sized, params));
            let m = Measure::of_text(&self.scratch, prose.clone(), params);
            let (marks, total) = lx_marks(&self.scratch, &m, 0);
            if complete || (total > m.line_units(cells) && u32_of(cut) >= bytes) {
                let row = RowSpan {
                    cells: m.row_units(total),
                    ..RowSpan::default()
                };
                let layout = LineLayout {
                    rows: SmallVec::from_slice(&[row]),
                    total_cells: total,
                    len,
                    unit: m.unit(),
                };
                let mut line =
                    CachedLine::whole(layout, mem::take(&mut self.scratch), &self.text[..cut], false);
                line.pieces = mem::take(&mut self.pieces).into_boxed_slice();
                if let Some(d) = decor {
                    line.sized = d.sized.clone().into_boxed_slice();
                }
                line.prose = prose;
                line.complete = complete;
                line.marks = marks;
                return line;
            }
            reach = reach.saturating_mul(2);
        }
    }

    fn elements_of(&mut self, cut: usize, params: &LayoutParams, decor: Option<&LineDecor>) {
        let text = &self.text[..cut];
        match decor {
            Some(d) if cut == self.text.len() => {
                elements_with(text, d, &params.sizes, &mut self.scratch, &mut self.pieces);
            }
            Some(d) => {
                let before = d.before(u32_of(cut));
                elements_with(text, &before, &params.sizes, &mut self.scratch, &mut self.pieces);
            }
            None => {
                elements(text, &mut self.scratch);
                self.pieces.clear();
            }
        }
    }

    /// After an edit, reuse checkpoints from the line with the longest shared prefix.
    fn long_entry(
        &mut self,
        doc: &Doc<'_>,
        params: &LayoutParams,
        line: u32,
        range: Range<Pos>,
    ) -> &mut LongLine {
        let text = doc.text();
        let measure = long_measure(params);
        let truncated = params.wrap == WrapMode::None;
        let entry = match self
            .long
            .iter()
            .position(|l| l.is(text, &range, &measure, truncated))
        {
            Some(i) => self.long.remove(i),
            None => {
                let best = self
                    .long
                    .iter()
                    .enumerate()
                    .filter(|(_, l)| l.measure == measure && l.truncated == truncated)
                    .filter_map(|(i, l)| Some((i, l.edited_into(text, &range)?)))
                    .max_by_key(|&(_, shared)| shared);
                match best {
                    Some((i, shared)) => {
                        let mut entry = self.long.remove(i);
                        if entry.rebase(text, range, shared) {
                            self.misses += 1;
                        }
                        entry
                    }
                    _ => {
                        self.misses += 1;
                        LongLine::new(text, range, measure, truncated)
                    }
                }
            }
        };
        self.long.insert(0, entry);
        self.long.truncate(LONG_LINES);
        self.current_long = Some(line);
        &mut self.long[0]
    }
}

fn floor_boundary(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Checkpoint truncated lines in pseudo-rows without changing their tab stops.
fn long_measure(params: &LayoutParams) -> Measure {
    if params.wrap == WrapMode::None {
        let pseudo = LayoutParams {
            text_cols: PSEUDO_COLS,
            wrap: WrapMode::Char,
            ..params.clone()
        };
        Measure::new(&pseudo, Unit::Cell).uncapped_tabs()
    } else {
        Measure::new(params, Unit::Cell)
    }
}

/// Zero is reserved for lines without decorations that move breaks.
fn decor_hash(decor: &LineDecor) -> u64 {
    let mut h = FxHasher::default();
    decor.hash(&mut h);
    h.finish() | 1
}

fn first_non_plain(text: &Text, r: Range<Pos>) -> u32 {
    u32_of(plain_prefix(text, r, usize::MAX).0)
}

/// The flag distinguishes a non-plain byte from stopping at the end or the scan budget.
fn plain_prefix(text: &Text, r: Range<Pos>, budget: usize) -> (usize, bool) {
    let mut at = 0;
    for chunk in text.chunks(r) {
        let bytes = chunk.as_bytes();
        if !is_plain_ascii(bytes) {
            let k = bytes.iter().position(|&b| b.wrapping_sub(0x20) >= 0x5f);
            return (at + k.unwrap_or(0), true);
        }
        at += bytes.len();
        if at >= budget {
            break;
        }
    }
    (at, false)
}

/// Keep the source rope alive so unchanged leaves can be identified by address after edits.
#[derive(Clone, Debug)]
struct LongLine {
    source: Text,
    start: Pos,
    len: u32,
    measure: Measure,
    truncated: bool,
    /// For char wrap, `len` means all bytes are plain. Other modes set this to zero.
    first_non_plain: u32,
    checkpoints: Vec<RowState>,
    rows: u32,
    lx: u64,
    done: bool,
    /// The last windows built: (first checkpoint, checkpoints covered, rows).
    windows: SmallVec<[(u32, u32, Arc<CachedLine>); WINDOWS]>,
    /// Reuse the last group when a row count is immediately followed by a window build.
    found_last: Option<(u32, Group)>,
}

#[derive(Clone, Debug)]
struct Group {
    rows: SmallVec<[RowSpan; 2]>,
    next: Option<RowState>,
    lx: u64,
    text: String,
    elems: Vec<Elem>,
    plain: bool,
}

impl LongLine {
    fn new(text: &Text, range: Range<Pos>, measure: Measure, truncated: bool) -> Self {
        let first_non_plain = if measure.wraps_by_chars() {
            first_non_plain(text, range.clone())
        } else {
            0
        };
        let mut line = Self {
            source: text.clone(),
            start: range.start,
            len: u32_of(range.len()),
            measure,
            truncated,
            first_non_plain,
            checkpoints: vec![RowState::default()],
            rows: 0,
            lx: 0,
            done: false,
            windows: SmallVec::new(),
            found_last: None,
        };
        line.find_arithmetic();
        line
    }

    fn is(&self, text: &Text, range: &Range<Pos>, measure: &Measure, truncated: bool) -> bool {
        self.source.stamp() == text.stamp()
            && self.start == range.start
            && self.len as usize == range.len()
            && self.measure == *measure
            && self.truncated == truncated
    }

    /// Shared prefix and suffix lengths in bytes, if the edit history still covers `source`.
    /// Even on a gigabyte-long line this avoids comparing rope chunks.
    fn known_ends(&self, text: &Text, range: &Range<Pos>) -> Option<(u32, u32)> {
        let (head, tail) = text.shared_ends(&self.source)?;
        let old = self.start..self.start + self.len as usize;
        let len = range.len().min(old.len());
        let mut leading = if range.start == old.start {
            head.saturating_sub(range.start).min(len)
        } else {
            0
        };
        // An edit can shift the entire suffix, so compare positions relative to the end.
        let to_end = text.len() - range.end;
        let mut trailing = if to_end == self.source.len() - old.end {
            tail.saturating_sub(to_end).min(len)
        } else {
            0
        };
        // A line of the same length wholly inside either end is the same line, wherever it moved.
        if range.len() == old.len() && (leading == len || trailing == len) {
            (leading, trailing) = (len, len);
        }
        Some((u32_of(leading), u32_of(trailing)))
    }

    /// An edit at the very start may leave only a shared suffix.
    fn edited_into(&self, text: &Text, range: &Range<Pos>) -> Option<u32> {
        let shared = self.shared_prefix(text, range);
        let known_tail = || {
            self.known_ends(text, range)
                .is_some_and(|(_, trailing)| trailing > 0)
        };
        (shared > 0 || known_tail()).then_some(shared)
    }

    fn shared_prefix(&self, text: &Text, range: &Range<Pos>) -> u32 {
        if let Some((leading, _)) = self.known_ends(text, range) {
            return leading;
        }
        let mut old = self
            .source
            .chunks(self.start..self.start + self.len as usize)
            .map(str::as_bytes);
        let mut new = text.chunks(range.clone()).map(str::as_bytes);
        let (mut a, mut b): (&[u8], &[u8]) = (&[], &[]);
        let mut shared = 0;
        loop {
            if a.is_empty() {
                match old.next() {
                    Some(next) => a = next,
                    None => break,
                }
            }
            if b.is_empty() {
                match new.next() {
                    Some(next) => b = next,
                    None => break,
                }
            }
            let n = a.len().min(b.len());
            let same = if a.as_ptr() == b.as_ptr() {
                n
            } else {
                a[..n].iter().zip(&b[..n]).take_while(|(x, y)| x == y).count()
            };
            shared += same;
            if same < n {
                break;
            }
            (a, b) = (&a[n..], &b[n..]);
        }
        u32_of(shared)
    }

    fn compared_suffix(&self, text: &Text, range: &Range<Pos>, limit: usize) -> usize {
        let old = self
            .source
            .rope()
            .byte_slice(self.start..self.start + self.len as usize);
        let new = text.rope().byte_slice(range.clone());
        let (mut old, ..) = old.chunks_at_byte(old.len_bytes());
        let (mut new, ..) = new.chunks_at_byte(new.len_bytes());
        let (mut a, mut b): (&[u8], &[u8]) = (&[], &[]);
        let mut shared = 0;
        while shared < limit {
            if a.is_empty() {
                match old.prev() {
                    Some(prev) => a = prev.as_bytes(),
                    None => break,
                }
            }
            if b.is_empty() {
                match new.prev() {
                    Some(prev) => b = prev.as_bytes(),
                    None => break,
                }
            }
            let n = a.len().min(b.len()).min(limit - shared);
            ned_text::note_read(n);
            let (tail_a, tail_b) = (&a[a.len() - n..], &b[b.len() - n..]);
            let same = if tail_a.as_ptr() == tail_b.as_ptr() {
                n
            } else {
                let pairs = tail_a.iter().rev().zip(tail_b.iter().rev());
                pairs.take_while(|(x, y)| x == y).count()
            };
            shared += same;
            if same < n {
                break;
            }
            (a, b) = (&a[..a.len() - n], &b[..b.len() - n]);
        }
        shared
    }

    /// The first `shared` bytes are unchanged and printable ASCII. If the edit removed
    /// the first non-plain byte, the scan may need to continue into the shared suffix.
    fn non_plain_after(&self, text: &Text, range: &Range<Pos>, shared: u32) -> u32 {
        let len = u32_of(range.len());
        // Only probe ahead when finding the shared suffix would require comparing chunks.
        let limit = len.min(self.len) - shared;
        let mut known = shared;
        let mut suffix = if let Some((_, tail)) = self.known_ends(text, range) {
            tail.min(limit)
        } else {
            let (plain, found) = plain_prefix(text, range.start + shared as usize..range.end, NEAR_BYTES);
            known += u32_of(plain);
            if found || known == len {
                return known;
            }
            u32_of(self.compared_suffix(text, range, limit as usize))
        };
        // Two different characters can share trailing bytes.
        while suffix > 0 && text.rope().byte(range.end - suffix as usize) & 0xc0 == 0x80 {
            suffix -= 1;
        }
        let changed = (len - suffix).max(known);
        let at = |k: u32| range.start + k as usize;
        let found = known + first_non_plain(text, at(known)..at(changed));
        if found < changed {
            found
        } else if self.first_non_plain >= self.len - suffix {
            // It lies in the shared tail (or every byte is plain): it moved with the edit.
            len - (self.len - self.first_non_plain)
        } else {
            changed + first_non_plain(text, at(changed)..range.end)
        }
    }

    fn rebase(&mut self, text: &Text, range: Range<Pos>, shared: u32) -> bool {
        let len = u32_of(range.len());
        let same = shared == len && len == self.len;
        if !same && self.measure.wraps_by_chars() && self.first_non_plain >= shared {
            self.first_non_plain = self.non_plain_after(text, &range, shared);
        }
        self.source = text.clone();
        self.start = range.start;
        if same {
            return false;
        }
        // Word wrap can back up from the first element that did not fit. Keep a checkpoint
        // only if even the next one precedes the edit by the cluster margin.
        let safe = shared.saturating_sub(REBASE_MARGIN);
        let found = self.found();
        let kept: Vec<RowState> = (0..found)
            .take_while(|&k| k == 0 || (k + 1 < found && self.checkpoint(k + 1).start <= safe))
            .map(|k| self.checkpoint(k))
            .collect();
        self.len = len;
        self.windows.clear();
        self.found_last = None;
        let last = kept.last().copied().unwrap_or_default();
        self.rows = (u32_of(kept.len()) - 1) * CHECKPOINT_ROWS;
        self.lx = last.start_lx;
        self.checkpoints = kept;
        self.done = false;
        self.find_arithmetic();
        true
    }

    fn find_arithmetic(&mut self) {
        if self.arithmetic() {
            self.checkpoints = vec![RowState::default()];
            self.rows = self.len.div_ceil(self.measure.cols()).max(1);
            self.lx = u64::from(self.len);
            self.done = true;
        }
    }

    fn bytes(&self) -> usize {
        let found = self.found_last.as_ref().map_or(0, |(_, g)| {
            g.text.len() + g.elems.capacity() * mem::size_of::<Elem>()
        });
        mem::size_of::<Self>()
            + self.checkpoints.capacity() * mem::size_of::<RowState>()
            + self.windows.iter().map(|(_, _, w)| w.bytes()).sum::<usize>()
            + found
    }

    fn plain(&self) -> bool {
        self.first_non_plain >= self.len
    }

    fn arithmetic(&self) -> bool {
        self.plain() && self.measure.wraps_by_chars()
    }

    fn total_rows(&self) -> Option<u32> {
        self.done.then_some(self.rows)
    }

    fn checkpoint(&self, k: u32) -> RowState {
        if self.arithmetic() {
            let at = (k * CHECKPOINT_ROWS)
                .saturating_mul(self.measure.cols())
                .min(self.len);
            return RowState {
                first_elem: at,
                start: at,
                lead: 0,
                start_lx: u64::from(at),
            };
        }
        self.checkpoints[k as usize]
    }

    fn found(&self) -> u32 {
        if self.arithmetic() {
            self.rows.div_ceil(CHECKPOINT_ROWS).max(1)
        } else {
            u32_of(self.checkpoints.len())
        }
    }

    fn find_more(&mut self, text: &Text, line_start: Pos) -> bool {
        if self.done {
            return false;
        }
        let k = self.found() - 1;
        let group = self.group(text, line_start, self.checkpoint(k));
        self.rows = k * CHECKPOINT_ROWS + u32_of(group.rows.len());
        self.lx = group.lx;
        match group.next {
            Some(next) => self.checkpoints.push(next),
            None => self.done = true,
        }
        self.found_last = Some((k, group));
        true
    }

    fn rows_upto(&mut self, text: &Text, line_start: Pos, cap: u32) -> u32 {
        while !self.done && self.rows < cap {
            self.find_more(text, line_start);
        }
        self.rows.min(cap)
    }

    fn reaches(&mut self, text: &Text, line_start: Pos, lx: u64) -> bool {
        while !self.done && self.lx <= lx {
            self.find_more(text, line_start);
        }
        self.lx > lx
    }

    /// For truncation, return the requested pseudo-rows as a slice of one display row.
    fn window(&mut self, text: &Text, line_start: Pos, want: Want) -> Arc<CachedLine> {
        let want = match want {
            Want::Row(_) if self.truncated => Want::Span(0, PSEUDO_COLS),
            want => want,
        };
        let (first, count) = match want {
            Want::Row(sub) => {
                while !self.done && self.rows <= sub {
                    self.find_more(text, line_start);
                }
                let k = sub.min(self.rows.saturating_sub(1)) / CHECKPOINT_ROWS;
                (k.min(self.found() - 1), 1)
            }
            Want::Pos(rel) => {
                while !self.done && self.checkpoint(self.found() - 1).start <= rel {
                    self.find_more(text, line_start);
                }
                (self.checkpoint_of(|s| s.start <= rel), 1)
            }
            Want::Span(from, to) => {
                let (from, to) = (u64::from(from), u64::from(to));
                // A carried TAB belongs to the checkpoint that holds its byte.
                while !self.done && self.checkpoint(self.found() - 1).first_lx() <= to {
                    self.find_more(text, line_start);
                }
                let first = self.checkpoint_of(|s| s.first_lx() <= from);
                let last = if to <= from {
                    first
                } else {
                    self.checkpoint_of(|s| s.first_lx() < to)
                };
                (first, last - first + 1)
            }
        };
        if let Some(i) = self
            .windows
            .iter()
            .position(|(k, n, _)| (*k, *n) == (first, count))
        {
            self.windows[..=i].rotate_right(1);
            return self.windows[0].2.clone();
        }
        let window = Arc::new(self.build_window(text, line_start, first, count));
        self.windows.insert(0, (first, count, window.clone()));
        self.windows.truncate(WINDOWS);
        window
    }

    /// `before` must match a prefix of the checkpoints.
    fn checkpoint_of(&self, before: impl Fn(&RowState) -> bool) -> u32 {
        let (mut lo, mut hi) = (0, self.found());
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if before(&self.checkpoint(mid)) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn build_window(&mut self, text: &Text, line_start: Pos, first: u32, count: u32) -> CachedLine {
        let state = self.checkpoint(first);
        let mut group = match self.found_last.take() {
            Some((k, group)) if k == first => group,
            _ => self.group(text, line_start, state),
        };
        for _ in 1..count {
            let Some(next) = group.next else { break };
            let more = self.group(text, line_start, next);
            group = join(group, more, next.start);
        }
        let row_base = first * CHECKPOINT_ROWS;
        let (rows, next) = if self.truncated {
            let span = RowSpan {
                first_elem: if group.plain { state.start } else { 0 },
                start: state.start,
                lead: state.lead,
                start_lx: state.start_lx,
                cells: u32::try_from(group.lx - state.start_lx).unwrap_or(u32::MAX),
            };
            (SmallVec::from_slice(&[span]), None)
        } else {
            let next = group.next.map(|s| span_of(s, group.plain));
            (group.rows, next)
        };
        let rows_total = if self.truncated {
            1
        } else if self.done {
            self.rows
        } else {
            row_base + u32_of(rows.len()) + 1
        };
        let marks = if self.truncated && !group.plain {
            lx_marks(&group.elems, &self.measure, state.first_lx()).0
        } else {
            Box::new([])
        };
        CachedLine {
            layout: LineLayout {
                rows,
                total_cells: if self.done { self.lx } else { group.lx },
                len: self.len,
                unit: Unit::Cell,
            },
            elems: group.elems,
            text: group.text.into_boxed_str(),
            ascii: group.plain,
            text_base: state.start,
            row_base: if self.truncated { 0 } else { row_base },
            rows_total,
            next,
            pieces: Box::new([]),
            sized: Box::new([]),
            prose: None,
            complete: true,
            marks,
        }
    }

    fn group(&self, text: &Text, line_start: Pos, state: RowState) -> Group {
        let m = &self.measure;
        let from = state.start as usize;
        let len = self.len as usize;
        let mut want = CHECKPOINT_ROWS as usize * m.cols() as usize + 1;
        loop {
            let end = text.floor_char_boundary(line_start + (from + want).min(len)) - line_start;
            let cut = end < len;
            let slice = copy(text, line_start + from..line_start + end);
            let group = if state.lead == 0 && is_plain_ascii(slice.as_bytes()) {
                self.plain_group(slice, state, cut)
            } else {
                self.element_group(slice, state, cut)
            };
            if let Some(group) = group {
                return group;
            }
            want *= 2;
        }
    }

    fn plain_group(&self, slice: String, state: RowState, cut: bool) -> Option<Group> {
        let mut rows = SmallVec::new();
        let next = rows_from(
            slice.as_bytes(),
            0,
            &self.measure,
            state.start,
            state.start_lx,
            CHECKPOINT_ROWS as usize,
            &mut rows,
        );
        if next.is_none() && cut {
            return None;
        }
        let last = rows.last().copied().unwrap_or_default();
        let next = next.map(|at| {
            let at = u32_of(at);
            RowState {
                first_elem: state.start + at,
                start: state.start + at,
                lead: 0,
                start_lx: state.start_lx + u64::from(at),
            }
        });
        let end = next.map_or(slice.len(), |n| (n.start - state.start) as usize);
        let text = slice[..end].to_owned();
        Some(Group {
            rows,
            next,
            lx: last.start_lx + u64::from(last.cells),
            text,
            elems: Vec::new(),
            plain: true,
        })
    }

    fn element_group(&self, slice: String, state: RowState, cut: bool) -> Option<Group> {
        let mut elems = Vec::new();
        elements(&slice, &mut elems);
        if cut {
            // The slice may end inside a cluster: its last element is not trusted.
            elems.pop();
        }
        for e in &mut elems {
            e.start += state.start;
            e.end += state.start;
        }
        let mut rows = SmallVec::new();
        let from = RowState {
            first_elem: 0,
            ..state
        };
        let broken = break_from(
            &elems,
            &self.measure,
            self.len,
            from,
            CHECKPOINT_ROWS as usize,
            &mut rows,
        );
        let complete = match broken.next {
            Some(next) => (next.first_elem as usize) < elems.len() || !cut,
            None => !cut,
        };
        if !complete {
            return None;
        }
        let end = broken.next.map_or(elems.len(), |n| n.first_elem as usize);
        let text_end = elems
            .get(end)
            .map_or(slice.len(), |e| (e.start - state.start) as usize);
        elems.truncate(end);
        Some(Group {
            rows,
            next: broken.next,
            lx: broken.lx,
            text: slice[..text_end].to_owned(),
            elems,
            plain: false,
        })
    }
}

/// Truncated windows need only the joined text and elements, so discard the row breaks.
fn join(mut a: Group, b: Group, b_start: u32) -> Group {
    if !(a.plain && b.plain) {
        let a_start = b_start - u32::try_from(a.text.len()).unwrap_or(0);
        let mut elems = take_elems(&a, a_start);
        elems.extend(take_elems(&b, b_start));
        a.elems = elems;
        a.plain = false;
    }
    a.text.push_str(&b.text);
    a.next = b.next;
    a.lx = b.lx;
    a
}

fn take_elems(g: &Group, base: u32) -> Vec<Elem> {
    if !g.plain {
        return g.elems.clone();
    }
    g.text
        .bytes()
        .enumerate()
        .map(|(i, b)| Elem::ascii(base + u32::try_from(i).unwrap_or(0), b))
        .collect()
}

fn span_of(state: RowState, plain: bool) -> RowSpan {
    RowSpan {
        first_elem: if plain { state.start } else { state.first_elem },
        start: state.start,
        lead: state.lead,
        start_lx: state.start_lx,
        cells: 0,
    }
}

fn copy(text: &Text, r: Range<Pos>) -> String {
    let mut out = String::with_capacity(r.len());
    for chunk in text.chunks(r) {
        out.push_str(chunk);
    }
    out
}

#[cfg(test)]
mod tests {
    use ned_base::{BufferId, Version};
    use ned_text::{ChangeSet, Text};

    use super::*;

    #[test]
    fn a_query_inside_an_open_transaction_sees_the_edited_text() {
        let mut text = Text::from("short\nsecond line here\n");
        let mut cache = LineCache::default();
        let params = LayoutParams::default();
        let version = Version(3);
        let doc = Doc::new(BufferId::default(), &text, version);
        assert_eq!(cache.line(&doc, &params, 0).cached.layout.len, 5);
        let mut b = ChangeSet::builder(text.len());
        b.insert(0, "a much longer first line ");
        b.build().apply(&mut text);
        let doc = Doc::new(BufferId::default(), &text, version);
        assert_eq!(
            cache.line(&doc, &params, 0).cached.layout.len,
            30,
            "same version, new text"
        );
    }

    #[test]
    fn walks_through_long_lines_keep_the_caches_bounded() {
        let line = "x".repeat(1000);
        let s: String = (0..5_000).map(|i| format!("{i:08} {line}\n")).collect();
        let text = Text::from(s.as_str());
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let params = LayoutParams::default();
        let mut cache = LineCache::default();
        let rows: u32 = (0..5_000).map(|l| cache.rows(&doc, &params, l)).sum();
        assert_eq!(rows, 5_000 * 13, "1 009 cells in rows of 80");
        assert!(cache.l1.is_empty(), "walks keep no layout in L1");
        let misses = cache.misses();
        let again: u32 = (0..5_000).map(|l| cache.rows(&doc, &params, l)).sum();
        assert_eq!(
            (again, cache.misses()),
            (rows, misses),
            "the memo answers a second walk"
        );
        for l in 0..5_000 {
            cache.line(&doc, &params, l);
        }
        let held = cache.bytes();
        assert!(held <= L1_BYTES + L2_BYTES + 64 * 1024, "{held} bytes held");
    }

    fn mixed_line(bytes: usize) -> String {
        let unit = "日本語 abc\te\u{301}x ";
        unit.repeat(bytes / unit.len() + 1)
    }

    fn edited(text: &Text, at: Pos, insert: &str) -> Text {
        let mut text = text.clone();
        let at = text.floor_char_boundary(at);
        let mut b = ChangeSet::builder(text.len());
        b.insert(at, insert);
        b.build().apply(&mut text);
        text
    }

    #[test]
    fn an_edited_long_line_keeps_the_checkpoints_before_the_edit() {
        let text = Text::from(format!("start\n{}\nend\n", mixed_line(400_000)).as_str());
        let params = LayoutParams::default();
        let mut cache = LineCache::default();
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let total = cache.rows(&doc, &params, 1);
        let checkpoints = cache.long[0].checkpoints.clone();
        let misses = cache.misses();
        let text = edited(&text, 0, "x");
        let doc = Doc::new(BufferId::default(), &text, Version(2));
        assert_eq!(cache.rows(&doc, &params, 1), total);
        assert_eq!(cache.misses(), misses, "nothing found again");
        let text = edited(&text, text.line_range(1).end - 100, "ab");
        let doc = Doc::new(BufferId::default(), &text, Version(3));
        assert_eq!(cache.rows_upto(&doc, &params, 1, 64), 64);
        let kept = cache.long[0].checkpoints.clone();
        assert!(
            kept.len() + 3 >= checkpoints.len(),
            "{} of {} kept",
            kept.len(),
            checkpoints.len()
        );
        assert_eq!(kept[..], checkpoints[..kept.len()]);
        assert_eq!(cache.misses(), misses + 1);
        let fresh = LineCache::default().rows(&doc, &params, 1);
        assert_eq!(cache.rows(&doc, &params, 1), fresh, "the rows of the edited line");
        let text = edited(&text, text.line_range(1).start + 3, "y");
        let doc = Doc::new(BufferId::default(), &text, Version(4));
        cache.rows_upto(&doc, &params, 1, 1);
        assert_eq!(cache.long[0].checkpoints.len(), 2, "from the first checkpoint");
    }

    #[test]
    fn an_edited_plain_long_line_keeps_arithmetic_rows_and_its_first_non_plain_byte() {
        let params = LayoutParams::default();
        let line = "abcdefgh ".repeat(12_000);
        // Rebuilding from a string loses the edit record and forces a comparison of the lines.
        for told in [true, false] {
            let mut text = Text::from(format!("start\n{line}\nend\n").as_str());
            let mut cache = LineCache::default();
            let doc = Doc::new(BufferId::default(), &text, Version(1));
            assert_eq!(cache.rows(&doc, &params, 1), 1350, "108 000 cells in rows of 80");
            let steps: [(u32, u32, &str); 5] = [
                (5, 5, "x"),
                (50_000, 50_000, "日"),
                (3, 3, "y"),
                (50_001, 50_004, ""),
                (u32::MAX - 1, u32::MAX, "zz"),
            ];
            for (from, to, insert) in steps {
                let line = text.line_range(1);
                let at = |k: u32| (line.start + k as usize).min(line.end);
                let mut b = ChangeSet::builder(text.len());
                b.replace(at(from)..at(to), insert);
                b.build().apply(&mut text);
                if !told {
                    text = Text::from(text.slice(0..text.len()).to_string().as_str());
                }
                let doc = Doc::new(BufferId::default(), &text, Version(1));
                let rows = cache.rows(&doc, &params, 1);
                let fresh = LongLine::new(&text, text.line_range(1), long_measure(&params), false);
                assert_eq!(
                    (cache.long[0].first_non_plain, rows),
                    (fresh.first_non_plain, LineCache::default().rows(&doc, &params, 1)),
                    "after {insert:?} at {from} (told {told})"
                );
            }
        }
    }

    #[test]
    fn a_truncated_long_lines_tabs_are_as_wide_as_its_row_draws_them() {
        let text = Text::from(format!("\t{}", "a".repeat(LONG_LINE * 2)).as_str());
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let mut cache = LineCache::default();
        for cols in [24, 30, 200] {
            let params = LayoutParams {
                text_cols: cols,
                tab_width: 80,
                wrap: WrapMode::None,
                ..LayoutParams::default()
            };
            let mut tab = Vec::new();
            elements("\t", &mut tab);
            let tab_cells = Measure::new(&params, Unit::Cell).width(&tab[0], 0);
            assert_eq!(tab_cells, 80, "{cols} columns: its row's measure");
            let at = cache
                .line_for(&doc, &params, 0, Want::Pos(u32_of(LONG_LINE)))
                .cached;
            let row = at.layout.rows[0];
            assert!(row.start > 1, "{cols} columns: a later checkpoint");
            assert_eq!(
                row.start_lx,
                u64::from(tab_cells + row.start - 1),
                "{cols} columns: the checkpoint's x"
            );
        }
    }

    #[test]
    fn views_of_three_widths_share_one_store_without_thrashing() {
        let s: String = (0..40)
            .map(|i| format!("line {i} with a few words in it\n"))
            .collect();
        let text = Text::from(s.as_str());
        let store = LayoutStore::default();
        let mut views: Vec<(LineCache, LayoutParams)> = [40, 50, 60]
            .into_iter()
            .map(|cols| {
                let mut cache = LineCache::default();
                cache.share(store.clone());
                let params = LayoutParams {
                    text_cols: cols,
                    ..LayoutParams::default()
                };
                (cache, params)
            })
            .collect();
        let mut lay_out = |text: &Text| -> u64 {
            let doc = Doc::new(BufferId::default(), text, Version(1));
            views
                .iter_mut()
                .map(|(cache, params)| {
                    let before = cache.misses();
                    for line in 0..30 {
                        cache.line(&doc, params, line);
                    }
                    cache.misses() - before
                })
                .sum()
        };
        assert_eq!(lay_out(&text), 90);
        for edit in 0..3 {
            let text = edited(&text, text.line_range(35).start, &"z".repeat(edit + 1));
            assert_eq!(lay_out(&text), 0, "edit {edit}: the lines shown are all in L2");
        }
    }
}
