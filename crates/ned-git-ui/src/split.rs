// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Side-by-side hunks store both sides in one line. The separator distinguishes a filler from
//! an empty line. Keep clipping and padding in decorations so resizing leaves the text searchable.
//! Copy takes one side, but staging takes both halves of each selected change.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, ColumnUnit, FaceId, ItemKey, Pos, ViewId};
use ned_core::Editor;
use ned_core::select::shape::RegionShape;
use ned_git::diff_model::{ModelFile, Refinement};
use ned_git::parse::diff::{FileDiff, Hunk, LineKind};
use ned_git::patch::{BodyRow, RegionLines};
use ned_git::repo::RepoSnapshot;
use ned_text::{
    CursorRel, DecorKind, DecorScope, Decoration, Gravity, Side, StyledText, Text, cluster_cells,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::diff_buffer::{ModelItem, Part};
use crate::diff_look::{self, LookFaces};
use crate::sections::{self, Change, HunkPart, SectionData, What};

/// Row separators must be one byte because `Split::side` skips one byte.
pub(crate) const SEP: char = '\u{1f}';

const SEP_OLD_FILLER: char = '\u{1c}';

const SEP_NEW_FILLER: char = '\u{1d}';

/// Literal separators in file text become `␟` so they can't split the row.
const ESCAPED: char = '\u{241f}';

const TAB_CELLS: usize = 4;

/// The narrowest a line number's column gets: four digits and a space.
const MIN_NUMBER_CELLS: usize = 5;

const MIN_TEXT: usize = 8;

/// The decorations of the rows draw over the diff look's.
const PRIORITY: i32 = 0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Half {
    /// The line's number, 1-based.
    pub number: u32,
    /// Its text, without its line break.
    pub text: String,
    pub changed: bool,
    /// The byte ranges of `text` the change touched word by word (empty: the line as a whole).
    pub refined: Vec<Range<u32>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Row {
    pub old: Option<Half>,
    pub new: Option<Half>,
}

impl Row {
    pub(crate) fn line(&self) -> String {
        let (old, new) = (self.old.as_ref(), self.new.as_ref());
        let sep = match (old, new) {
            (None, _) => SEP_OLD_FILLER,
            (_, None) => SEP_NEW_FILLER,
            _ => SEP,
        };
        fn text(half: Option<&Half>) -> &str {
            half.map_or("", |h| h.text.as_str())
        }
        let mut out = String::with_capacity(text(old).len() + text(new).len() + 1);
        push_escaped(&mut out, text(old));
        out.push(sep);
        push_escaped(&mut out, text(new));
        out
    }
}

fn push_escaped(out: &mut String, text: &str) {
    if text.contains(is_sep) {
        out.extend(text.chars().map(|c| if is_sep(c) { ESCAPED } else { c }));
    } else {
        out.push_str(text);
    }
}

fn is_sep(c: char) -> bool {
    matches!(c, SEP | SEP_OLD_FILLER | SEP_NEW_FILLER)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Split {
    /// The separator's byte in the line.
    pub at: usize,
    pub old_filler: bool,
    pub new_filler: bool,
}

impl Split {
    pub(crate) fn of(line: &str) -> Option<Split> {
        let at = line.find(is_sep)?;
        let sep = &line[at..];
        Some(Split {
            at,
            old_filler: sep.starts_with(SEP_OLD_FILLER),
            new_filler: sep.starts_with(SEP_NEW_FILLER),
        })
    }

    pub(crate) fn of_line(text: &Text, line: u32) -> Option<(Split, Range<Pos>)> {
        let range = text.line_range(line);
        let split = Split::of(&text.slice(range.clone()).to_cow())?;
        Some((split, range))
    }

    pub(crate) fn side(&self, new: bool, start: Pos, end: Pos) -> Range<Pos> {
        if new {
            start + self.at + 1..end
        } else {
            start..start + self.at
        }
    }

    pub(crate) fn filler(&self, new: bool) -> bool {
        if new { self.new_filler } else { self.old_filler }
    }
}

/// `true` for the new side. The separator ends the old side and belongs to it.
pub(crate) fn side_of(split: &Split, start: Pos, pos: Pos) -> bool {
    pos > start + split.at
}

/// Pair removals with additions in order between context lines, skipping `\ No newline` markers.
pub(crate) fn body_rows(diff: &FileDiff, hunk: &Hunk) -> Vec<BodyRow> {
    let kinds: Vec<LineKind> = diff.hunk_lines(hunk).map(|line| line.kind).collect();
    pair_rows(&kinds)
}

/// Keep pairing in sync with the separate [`ModelFile::alignment`] implementation.
pub(crate) fn pair_rows(kinds: &[LineKind]) -> Vec<BodyRow> {
    let mut rows = Vec::with_capacity(kinds.len());
    let index = |k: usize| u32::try_from(k).ok();
    let mut i = 0;
    while i < kinds.len() {
        match kinds[i] {
            LineKind::Context => {
                rows.push((index(i), index(i)));
                i += 1;
                continue;
            }
            LineKind::NoNewline => {
                i += 1;
                continue;
            }
            LineKind::Added | LineKind::Removed => {}
        }
        let start = i;
        while i < kinds.len() && kinds[i] != LineKind::Context {
            i += 1;
        }
        let of_kind = |kind: LineKind| -> Vec<usize> { (start..i).filter(|&k| kinds[k] == kind).collect() };
        let (removed, added) = (of_kind(LineKind::Removed), of_kind(LineKind::Added));
        for k in 0..removed.len().max(added.len()) {
            rows.push((
                removed.get(k).copied().and_then(index),
                added.get(k).copied().and_then(index),
            ));
        }
    }
    rows
}

/// Each body line's number on the old and on the new side (the side it is not on keeps the next one).
fn numbers_of(kinds: &[LineKind], hunk: &Hunk) -> Vec<(u32, u32)> {
    let (mut old, mut new) = (hunk.old.0.max(1), hunk.new.0.max(1));
    kinds
        .iter()
        .map(|kind| {
            let at = (old, new);
            match kind {
                LineKind::Removed => old += 1,
                LineKind::Added => new += 1,
                LineKind::Context => {
                    old += 1;
                    new += 1;
                }
                LineKind::NoNewline => {}
            }
            at
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HalfMeta {
    /// Its body line (0: the line after the `@@` line).
    pub body: u32,
    /// Its line number, 1-based.
    pub number: u32,
    pub changed: bool,
}

pub(crate) type RowMeta = (Option<HalfMeta>, Option<HalfMeta>);

pub(crate) fn hunk_meta(diff: &FileDiff, hunk: &Hunk) -> Vec<RowMeta> {
    let kinds: Vec<LineKind> = diff.hunk_lines(hunk).map(|line| line.kind).collect();
    let numbers = numbers_of(&kinds, hunk);
    let half = |i: Option<u32>, old: bool| -> Option<HalfMeta> {
        let i = i?;
        let (o, n) = numbers.get(i as usize)?;
        Some(HalfMeta {
            body: i,
            number: if old { *o } else { *n },
            changed: kinds.get(i as usize) != Some(&LineKind::Context),
        })
    };
    pair_rows(&kinds)
        .into_iter()
        .map(|(old, new)| (half(old, true), half(new, false)))
        .collect()
}

/// Use the same number width on both sides and across all hunks in the file.
pub(crate) fn largest_number(diff: &FileDiff) -> u32 {
    diff.hunks
        .last()
        .map_or(1, |h| (h.old.0 + h.old.1).max(h.new.0 + h.new.1))
}

pub(crate) fn hunk_rows(diff: &FileDiff, hunk: &Hunk, refinement: Option<&Refinement>) -> Vec<Row> {
    let prefix = if diff.combined { 2 } else { 1 };
    let lines: Vec<(LineKind, String)> = diff
        .hunk_lines(hunk)
        .map(|line| {
            let text = line.text.get(prefix..).unwrap_or_default();
            let text = String::from_utf8_lossy(text);
            (line.kind, text.trim_end_matches(['\n', '\r']).to_owned())
        })
        .collect();
    let kinds: Vec<LineKind> = lines.iter().map(|(kind, _)| *kind).collect();
    let numbers = numbers_of(&kinds, hunk);
    let half = |i: Option<u32>, old: bool| -> Option<Half> {
        let i = i? as usize;
        let (kind, text) = lines.get(i)?;
        let (o, n) = numbers.get(i)?;
        Some(Half {
            number: if old { *o } else { *n },
            text: text.clone(),
            changed: *kind != LineKind::Context,
            refined: refinement
                .and_then(|r| r.lines.get(i))
                .map_or_else(Vec::new, |ranges| ranges.to_vec()),
        })
    };
    pair_rows(&kinds)
        .into_iter()
        .map(|(old, new)| Row {
            old: half(old, true),
            new: half(new, false),
        })
        .collect()
}

/// `lines` starts at zero just after the hunk heading, in displayed rows for a split hunk.
pub(crate) fn region_lines(
    ed: &Editor,
    b: BufferId,
    view: ViewId,
    key: ItemKey,
    region: &Range<Pos>,
    lines: Range<u32>,
) -> RegionLines {
    let shown = hunk_rows_at(ed, b, key).zip(ed.buffers.get(b));
    let Some((heading, (rows, buffer))) =
        shown.and_then(|(rows, buffer)| Some((buffer.items.range(key)?.start, (rows, buffer))))
    else {
        return RegionLines::Body(lines);
    };
    let text = buffer.text();
    let new = ed
        .views
        .get(view)
        .map(|v| v.sels.primary())
        .is_none_or(|sel| region_side(text, sel.mark.unwrap_or(sel.head), sel.head));
    let first = text.line_of(heading) + 1;
    let covered = covered_rows(text, region, new, first + lines.start..first + lines.end);
    RegionLines::Rows {
        rows: Arc::from(rows),
        selected: covered.start - first..covered.end - first,
        new,
    }
}

/// Match `shape_region` when an endpoint lies in the opposite column.
fn covered_rows(text: &Text, region: &Range<Pos>, new: bool, lines: Range<u32>) -> Range<u32> {
    let side =
        |line| Split::of_line(text, line).map(|(split, range)| split.side(new, range.start, range.end));
    let (mut start, mut end) = (lines.start, lines.end);
    if start < end && side(end - 1).is_some_and(|side| region.end <= side.start) {
        end -= 1;
    }
    if start < end && side(start).is_some_and(|side| region.start > side.end) {
        start += 1;
    }
    start..end
}

pub(crate) enum HunkSource {
    Model(Arc<ModelFile>),
    /// A snapshot's diff (the status and staging buffers write their hunks from it).
    Snapshot {
        snapshot: Arc<RepoSnapshot>,
        change: Change,
        file: usize,
    },
}

impl HunkSource {
    pub(crate) fn of(ed: &Editor, b: BufferId, key: ItemKey) -> Option<(HunkSource, usize)> {
        let item = ed.buffers.get(b)?.items.get(key)?;
        if let Some(found) = ModelItem::of(ed, b, item) {
            let (file, hunk) = found.part.text_hunk()?;
            return Some((HunkSource::Model(found.model.file(file)?), hunk));
        }
        let SectionData { snapshot, what } = SectionData::of(ed, b, item)?;
        let What::Hunk {
            change,
            file,
            part: HunkPart::Hunk(hunk),
        } = what
        else {
            return None;
        };
        Some((
            HunkSource::Snapshot {
                snapshot,
                change,
                file,
            },
            hunk,
        ))
    }

    pub(crate) fn diff(&self) -> Option<&FileDiff> {
        match self {
            HunkSource::Model(file) => Some(file.diff()),
            HunkSource::Snapshot {
                snapshot,
                change,
                file,
            } => sections::diff_of(snapshot, *change)?.files.get(*file),
        }
    }
}

/// Whether hunk section `key` was written as rows, independent of separators in the file.
pub(crate) fn hunk_split(buffer: &ned_core::buffer::Buffer, key: ItemKey) -> bool {
    buffer.items.get(key).is_some_and(|item| {
        sections::DiffItem::<What>::of(item).is_some_and(|r| r.paired)
            || sections::DiffItem::<Part>::of(item).is_some_and(|r| r.paired)
    })
}

pub(crate) fn hunk_rows_at(ed: &Editor, b: BufferId, key: ItemKey) -> Option<Vec<BodyRow>> {
    let buffer = ed.buffers.get(b)?;
    if !hunk_split(buffer, key) {
        return None;
    }
    let (source, hunk) = HunkSource::of(ed, b, key)?;
    let diff = source.diff()?;
    Some(body_rows(diff, diff.hunks.get(hunk)?))
}

/// Return the chosen side and its line. On a filler use the facing line.
pub(crate) fn body_line_at(ed: &Editor, b: BufferId, key: ItemKey, pos: Pos) -> Option<(bool, HalfMeta)> {
    let buffer = ed.buffers.get(b)?;
    if !hunk_split(buffer, key) {
        return None;
    }
    let text = buffer.text();
    let heading = text.line_of(buffer.items.range(key)?.start);
    let line = text.line_of(pos);
    let row = line.checked_sub(heading + 1)?;
    let (source, index) = HunkSource::of(ed, b, key)?;
    let diff = source.diff()?;
    let (left, right) = *hunk_meta(diff, diff.hunks.get(index)?).get(row as usize)?;
    let (split, range) = Split::of_line(text, line)?;
    let old = right.is_none() || (left.is_some() && !side_of(&split, range.start, pos));
    Some((old, if old { left? } else { right? }))
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ShowsRows;

fn shows_rows(buffer: &ned_core::buffer::Buffer) -> bool {
    buffer.ext.get::<ShowsRows>().is_some()
}

pub(crate) fn shows_rows_in(ed: &Editor, b: BufferId) -> bool {
    ed.buffers.get(b).is_some_and(shows_rows)
}

pub(crate) fn set_shows_rows(ed: &mut Editor, b: BufferId, on: bool) {
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    if on {
        buffer.ext.insert(ShowsRows);
        buffer.ext.insert(GIT_SHAPE);
    } else {
        buffer.ext.remove::<ShowsRows>();
        buffer.ext.remove::<RegionShape>();
    }
}

/// Prefer the selected window, then the widest visible one, then the widest on other tabs.
pub(crate) fn deciding_view(ed: &Editor, b: BufferId, width: impl Fn(&ViewId) -> u32) -> Option<ViewId> {
    let selected = ed
        .focused_frame()
        .and_then(|f| ed.frames.get(f))
        .and_then(|f| f.tab())
        .map(|t| t.selected)
        .filter(|v| ed.views.get(*v).is_some_and(|v| v.buffer == b));
    selected
        .or_else(|| sections::windows_showing(ed, b).into_iter().max_by_key(&width))
        .or_else(|| {
            ed.views
                .iter()
                .filter(|(_, v)| v.buffer == b)
                .map(|(id, _)| id)
                .max_by_key(width)
        })
}

pub(crate) fn layout_cols(ed: &Editor, b: BufferId) -> Option<usize> {
    let width = |v: &ViewId| ed.views.get(*v).map_or(0, |v| v.layout.text_cols());
    Some(width(&deciding_view(ed, b, width)?) as usize)
}

pub(crate) const GIT_SHAPE: RegionShape = RegionShape {
    region: shape_region,
    line: line_bounds,
    filler: passes_over,
};

/// Use the mark's side, then the head's. Selecting the whole buffer defaults to the new side.
pub(crate) fn region_side(text: &Text, mark: Pos, head: Pos) -> bool {
    [mark, head]
        .into_iter()
        .find_map(|at| {
            let (split, range) = Split::of_line(text, text.line_of(at))?;
            Some(side_of(&split, range.start, at))
        })
        .unwrap_or(true)
}

/// Clamp endpoints to the selected column. Fillers and separators contribute no text.
pub(crate) fn shape_region(text: &Text, mark: Pos, head: Pos, within: Range<Pos>) -> Option<Vec<Range<Pos>>> {
    let new = region_side(text, mark, head);
    let (start, end) = (mark.min(head), mark.max(head));
    let (first, last) = (text.line_of(start), text.line_of(end));
    let lines = first.max(text.line_of(within.start))..=last.min(text.line_of(within.end));
    let mut out = Vec::new();
    let mut has_rows = false;
    for line in lines {
        let row = Split::of_line(text, line);
        has_rows |= row.is_some();
        let span = match row {
            Some((split, _)) if split.filler(new) => continue,
            Some((split, range)) => split.side(new, range.start, range.end),
            None => text.line_range(line),
        };
        let from = if line == first {
            start.clamp(span.start, span.end)
        } else {
            span.start
        };
        let to = if line == last {
            end.clamp(span.start, span.end)
        } else {
            span.end
        };
        out.push(from..to.max(from));
    }
    has_rows.then_some(out)
}

/// Line motions stay on the starting side. From a heading they enter the new side.
pub(crate) fn line_bounds(text: &Text, at: Pos, line: u32) -> Option<Range<Pos>> {
    let (split, range) = Split::of_line(text, line)?;
    let new = Split::of_line(text, text.line_of(at)).is_none_or(|(row, on)| side_of(&row, on.start, at));
    Some(split.side(new, range.start, range.end))
}

/// Vertical motion skips fillers only when it starts on a row.
pub(crate) fn passes_over(text: &Text, at: Pos, line: u32) -> bool {
    let Some((row, on)) = Split::of_line(text, text.line_of(at)) else {
        return false;
    };
    let new = side_of(&row, on.start, at);
    Split::of_line(text, line).is_some_and(|(split, _)| split.filler(new))
}

/// For a filler, prefer the nearest line on the other side, breaking ties toward later rows.
/// Stop at headings and folded runs.
pub(crate) fn other_side(text: &Text, head: Pos) -> Option<Pos> {
    let unit = ColumnUnit::Char;
    let (line, col) = text.to_line_col(head, unit);
    let (row, range) = Split::of_line(text, line)?;
    let new = !side_of(&row, range.start, head);
    let here = row.side(!new, range.start, range.end);
    let column = col.saturating_sub(text.to_line_col(here.start, unit).1);
    let last = text.line_of(text.len());
    let later = nearest_side(text, new, line, line..=last);
    let earlier = nearest_side(text, new, line, (0..line).rev());
    let (_, there) = match (later, earlier) {
        (Some(later), Some(earlier)) if earlier.0 < later.0 => earlier,
        (later, earlier) => later.or(earlier)?,
    };
    let (line, start) = text.to_line_col(there.start, unit);
    let at = text.from_line_col(line, start.saturating_add(column), unit);
    Some(at.clamp(there.start, there.end))
}

fn nearest_side(
    text: &Text,
    new: bool,
    line: u32,
    lines: impl Iterator<Item = u32>,
) -> Option<(u32, Range<Pos>)> {
    lines
        .map_while(|l| Some((l, Split::of_line(text, l)?)))
        .find(|(_, (split, _))| !split.filler(new))
        .map(|(l, (split, range))| (l.abs_diff(line), split.side(new, range.start, range.end)))
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Tints {
    pub removed: FaceId,
    pub added: FaceId,
    pub refine_removed: FaceId,
    pub refine_added: FaceId,
    pub removed_text: Option<FaceId>,
    pub added_text: Option<FaceId>,
    /// `git.diff_text = git` suppresses both line and word tints.
    pub tinted: bool,
    pub filler: FaceId,
    pub number: FaceId,
    pub rule: FaceId,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FillerFace(pub FaceId);

impl Tints {
    pub(crate) fn of(ed: &Editor) -> Option<Tints> {
        let look = ed.ext.get::<LookFaces>()?;
        let filler = ed.ext.get::<FillerFace>()?.0;
        let text = diff_look::diff_text(ed);
        Some(Tints {
            removed: look.removed_line,
            added: look.added_line,
            refine_removed: look.refine_removed,
            refine_added: look.refine_added,
            removed_text: text.colour(look.removed_text),
            added_text: text.colour(look.added_text),
            tinted: text.tinted(),
            filler,
            number: look.line_number,
            rule: look.hunk_rule,
        })
    }

    fn line(&self, new: bool) -> Option<FaceId> {
        let tint = if new { self.added } else { self.removed };
        self.tinted.then_some(tint)
    }

    fn of_side(&self, new: bool) -> SideTints {
        let (word, text) = if new {
            (self.refine_added, self.added_text)
        } else {
            (self.refine_removed, self.removed_text)
        };
        SideTints {
            line: self.line(new),
            word: self.tinted.then_some(word),
            text,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SideTints {
    line: Option<FaceId>,
    word: Option<FaceId>,
    text: Option<FaceId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Columns {
    /// A line number and the space after it.
    pub number: usize,
    pub text: usize,
}

impl Columns {
    pub(crate) fn new(cols: usize, largest: u32) -> Columns {
        let digits = largest.max(1).ilog10() as usize + 1;
        let number = (digits + 1).max(MIN_NUMBER_CELLS);
        let text = (cols.saturating_sub(1) / 2).saturating_sub(number).max(MIN_TEXT);
        Columns { number, text }
    }

    pub(crate) fn side(self) -> usize {
        self.number + self.text
    }
}

/// Syntax and refinement ranges are byte offsets within each side.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RowInfo<'a> {
    pub old: Option<HalfInfo<'a>>,
    pub new: Option<HalfInfo<'a>>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HalfInfo<'a> {
    pub number: u32,
    pub changed: bool,
    pub refined: &'a [Range<u32>],
    pub syntax: &'a [(Range<u32>, FaceId)],
}

/// `cut` and tab positions are byte offsets. Widths are in display cells.
#[derive(Debug, Default, PartialEq, Eq)]
struct Fit {
    cut: Option<usize>,
    cells: usize,
    tabs: Vec<(usize, usize)>,
}

/// Count tab stops from the start of each side's text, excluding its line number.
fn fit(text: &str, width: usize) -> Fit {
    let mut out = Fit::default();
    // Remember where an ellipsis would fit, but only cut if the text overflows.
    let mut cut = None;
    for (at, cluster) in text.grapheme_indices(true) {
        let cells = if cluster == "\t" {
            TAB_CELLS - out.cells % TAB_CELLS
        } else {
            usize::from(cluster_cells(cluster).max(1))
        };
        if cut.is_none() && out.cells + cells > width.saturating_sub(1) {
            cut = Some((at, out.cells));
        }
        if cluster == "\t" {
            out.tabs.push((at, cells));
        }
        out.cells += cells;
        if out.cells > width {
            let (at, before) = cut.unwrap_or((at, out.cells - cells));
            out.tabs.retain(|(tab, _)| *tab < at);
            out.cut = Some(at);
            out.cells = before + 1;
            return out;
        }
    }
    out
}

fn decoration(range: Range<Pos>, kind: DecorKind, priority: i32) -> Decoration {
    Decoration {
        range,
        kind,
        priority,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn spaces(cells: usize, face: Option<FaceId>) -> StyledText {
    StyledText::plain(&" ".repeat(cells), face)
}

pub(crate) fn joined(pieces: &[(&str, Option<FaceId>)]) -> StyledText {
    let mut text = String::new();
    let mut faces = Vec::new();
    for (piece, face) in pieces {
        let start = u32::try_from(text.len()).unwrap_or(u32::MAX);
        text.push_str(piece);
        if let Some(face) = face {
            faces.push((start..u32::try_from(text.len()).unwrap_or(u32::MAX), *face));
        }
    }
    StyledText {
        text: Arc::from(text),
        faces: Arc::from(faces),
    }
}

fn number_text(number: u32, cols: Columns) -> String {
    format!("{number:>w$} ", w = cols.number - 1)
}

/// Returns the number of cells occupied after clipping and tab expansion.
fn side_decorations(
    out: &mut Vec<Decoration>,
    bytes: Range<Pos>,
    text: &str,
    half: &HalfInfo<'_>,
    tint: SideTints,
    cols: Columns,
) -> usize {
    let fit = fit(text, cols.text);
    let shown_end = fit.cut.map_or(bytes.end, |cut| bytes.start + cut);
    let line_face = tint.line.filter(|_| half.changed);
    let clip = |r: &Range<u32>| -> Option<Range<Pos>> {
        let start = bytes.start + r.start as usize;
        let end = (bytes.start + r.end as usize).min(shown_end);
        (start < end).then_some(start..end)
    };
    for (range, face) in half.syntax {
        if let Some(range) = clip(range) {
            out.push(decoration(
                range,
                DecorKind::Highlight { face: *face },
                PRIORITY + 5,
            ));
        }
    }
    if half.changed && bytes.start < shown_end {
        for (face, priority) in [(tint.line, PRIORITY), (tint.text, PRIORITY + 1)] {
            if let Some(face) = face {
                out.push(decoration(
                    bytes.start..shown_end,
                    DecorKind::Underlay { face },
                    priority,
                ));
            }
        }
        if let Some(word) = tint.word {
            for range in half.refined.iter().filter_map(clip) {
                out.push(decoration(
                    range,
                    DecorKind::Underlay { face: word },
                    PRIORITY + 2,
                ));
            }
        }
    }
    for (at, cells) in &fit.tabs {
        let at = bytes.start + at;
        out.push(decoration(
            at..at + 1,
            DecorKind::Conceal {
                replacement: Some(spaces(*cells, line_face)),
            },
            PRIORITY,
        ));
    }
    if let Some(cut) = fit.cut {
        out.push(decoration(
            bytes.start + cut..bytes.end,
            DecorKind::Conceal {
                replacement: Some(StyledText::plain("…", line_face)),
            },
            PRIORITY,
        ));
    }
    fit.cells
}

pub(crate) fn row_decorations(
    start: Pos,
    line: &str,
    info: &RowInfo<'_>,
    cols: Columns,
    tints: &Tints,
) -> Option<Vec<Decoration>> {
    let split = Split::of(line)?;
    let end = start + line.len();
    let mut out = Vec::new();
    let inline = |at: Pos, text: StyledText, side: Side, cursor: CursorRel| {
        decoration(at..at, DecorKind::Inline { text, side, cursor }, PRIORITY)
    };
    let filler = " ".repeat(cols.side());
    let old_cells = match &info.old {
        Some(half) if !split.old_filler => {
            let number = number_text(half.number, cols);
            out.push(inline(
                start,
                StyledText::plain(&number, Some(tints.number)),
                Side::Before,
                CursorRel::AfterText,
            ));
            let bytes = split.side(false, start, end);
            let text = &line[..split.at];
            Some((
                side_decorations(&mut out, bytes, text, half, tints.of_side(false), cols),
                half.changed,
            ))
        }
        _ => {
            out.push(inline(
                start,
                StyledText::plain(&filler, Some(tints.filler)),
                Side::Before,
                CursorRel::AfterText,
            ));
            None
        }
    };
    let pad = old_cells.map_or(String::new(), |(cells, _)| {
        " ".repeat(cols.text.saturating_sub(cells))
    });
    let pad_face = old_cells.and_then(|(_, changed)| tints.line(false).filter(|_| changed));
    let new_number = info
        .new
        .as_ref()
        .filter(|_| !split.new_filler)
        .map(|half| number_text(half.number, cols));
    // Put the new line number before its text so clicks land on the new side.
    let sep = start + split.at;
    out.push(decoration(
        sep..sep + 1,
        DecorKind::Conceal {
            replacement: Some(joined(&[(&pad, pad_face), ("│", Some(tints.rule))])),
        },
        PRIORITY,
    ));
    // Keep point at the start of a new-side filler even when a copy leaves both sides empty.
    let (number, cursor) = match &new_number {
        Some(number) => (
            StyledText::plain(number, Some(tints.number)),
            CursorRel::AfterText,
        ),
        None => (
            StyledText::plain(&filler, Some(tints.filler)),
            CursorRel::BeforeText,
        ),
    };
    out.push(inline(sep + 1, number, Side::Before, cursor));
    if let Some(half) = info.new.as_ref().filter(|_| !split.new_filler) {
        new_side(
            &mut out,
            split.side(true, start, end),
            &line[split.at + 1..],
            half,
            cols,
            tints,
        );
    }
    Some(out)
}

fn new_side(
    out: &mut Vec<Decoration>,
    bytes: Range<Pos>,
    text: &str,
    half: &HalfInfo<'_>,
    cols: Columns,
    tints: &Tints,
) {
    let end = bytes.end;
    let cells = side_decorations(out, bytes, text, half, tints.of_side(true), cols);
    if let Some(tint) = tints.line(true).filter(|_| half.changed)
        && cells < cols.text
    {
        out.push(decoration(
            end..end,
            DecorKind::Inline {
                text: spaces(cols.text - cells, Some(tint)),
                side: Side::Before,
                cursor: CursorRel::BeforeText,
            },
            PRIORITY,
        ));
    }
}

/// A line typed into the new side during hunk editing has no separator. Give it an old-side filler.
pub(crate) fn new_side_decorations(
    start: Pos,
    line: &str,
    half: &HalfInfo<'_>,
    cols: Columns,
    tints: &Tints,
) -> Vec<Decoration> {
    let lead = joined(&[
        (&" ".repeat(cols.side()), Some(tints.filler)),
        ("│", Some(tints.rule)),
        (&number_text(half.number, cols), Some(tints.number)),
    ]);
    let mut out = vec![decoration(
        start..start,
        DecorKind::Inline {
            text: lead,
            side: Side::Before,
            cursor: CursorRel::AfterText,
        },
        PRIORITY,
    )];
    new_side(&mut out, start..start + line.len(), line, half, cols, tints);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn half(number: u32, text: &str, changed: bool) -> Half {
        Half {
            number,
            text: text.to_owned(),
            changed,
            refined: Vec::new(),
        }
    }

    #[test]
    fn a_region_selects_within_the_side_it_starts_in() {
        let rows = [
            Row {
                old: Some(half(1, "one", false)),
                new: Some(half(1, "ONE", false)),
            },
            Row {
                old: Some(half(2, "two", true)),
                new: None,
            },
            Row {
                old: Some(half(3, "three", false)),
                new: Some(half(2, "THREE", false)),
            },
        ];
        let lines: Vec<String> = rows.iter().map(Row::line).collect();
        let text = Text::from(format!("@@ heading\n{}\n", lines.join("\n")).as_str());
        let starts: Vec<Pos> = (1..4).map(|l| text.line_range(l).start).collect();
        let all = 0..text.len();
        let copied = |ranges: Vec<Range<Pos>>| -> Vec<String> {
            ranges
                .into_iter()
                .map(|r| text.slice(r).to_cow().into_owned())
                .collect()
        };
        let left = shape_region(&text, starts[0] + 1, starts[2] + 2, all.clone()).expect("shaped");
        assert_eq!(copied(left), ["ne", "two", "th"]);
        let right = shape_region(&text, starts[0] + 4, starts[2] + 1, all.clone()).expect("shaped");
        assert_eq!(
            copied(right),
            ["ONE", ""],
            "the old side of the last row ends the region there"
        );
        let from_heading = shape_region(&text, 2, starts[1] + 2, all.clone()).expect("shaped");
        assert_eq!(copied(from_heading), [" heading", "one", "tw"]);
        let whole = shape_region(&text, 0, text.len(), all.clone()).expect("shaped");
        let whole = copied(whole);
        assert_eq!(whole, ["@@ heading", "ONE", "THREE", ""]);
        assert!(whole.iter().all(|line| !line.contains(is_sep)), "{whole:?}");
    }

    #[test]
    fn a_region_stages_the_rows_it_covers_on_its_side() {
        use ned_git::{PatchBuilder, PatchError};
        use tokio_util::bytes::Bytes;

        let diff = ned_git::parse::diff::parse(&Bytes::from_static(
            b"diff --git a/m.txt b/m.txt\nindex 1111111..2222222 100644\n--- a/m.txt\n+++ b/m.txt\n\
              @@ -1,4 +1,3 @@\n a\n-b\n-c\n+B\n d\n",
        ));
        let builder = PatchBuilder::new(&diff);
        // a|a, b|B, c|filler, d|d.
        let rows: Arc<[BodyRow]> = Arc::from(pair_rows(&[
            LineKind::Context,
            LineKind::Removed,
            LineKind::Removed,
            LineKind::Added,
            LineKind::Context,
        ]));
        let lines = |selected: Range<u32>, new: bool| RegionLines::Rows {
            rows: Arc::clone(&rows),
            selected,
            new,
        };
        let text = |patch: Bytes| String::from_utf8(patch.to_vec()).expect("utf-8");
        let old = lines(1..3, false).patch(&builder, 0, 0, false).expect("old side");
        assert!(
            text(old).ends_with("@@ -1,4 +1,3 @@\n a\n-b\n+B\n-c\n d\n"),
            "both rows' changes"
        );
        let new = lines(1..3, true).patch(&builder, 0, 0, false).expect("new side");
        assert!(
            text(new).ends_with("@@ -1,4 +1,4 @@\n a\n-b\n+B\n c\n d\n"),
            "the filler row's removal is not covered"
        );
        assert_eq!(
            lines(2..3, true).patch(&builder, 0, 0, false),
            Err(PatchError::NoChangeOnSide { new: true }),
            "a region on the filler alone says so"
        );
    }

    fn rows_with_fillers() -> Text {
        let rows = [
            Row {
                old: Some(half(1, "one", false)),
                new: Some(half(1, "one", false)),
            },
            Row {
                old: Some(half(2, "two", true)),
                new: None,
            },
            Row {
                old: None,
                new: Some(half(2, "three", true)),
            },
        ];
        let lines: Vec<String> = rows.iter().map(Row::line).collect();
        Text::from(format!("@@ heading\n{}\n", lines.join("\n")).as_str())
    }

    #[test]
    fn the_other_side_is_looked_for_in_the_rows_of_points_hunk_only() {
        let removed = Row {
            old: Some(half(9, "gone", true)),
            new: None,
        };
        let first = rows_with_fillers();
        let first = first.slice(0..first.len());
        let text = Text::from(format!("{first}@@ next hunk\n{}\n", removed.line()).as_str());
        let (two, three, gone) = (text.line_range(2), text.line_range(3), text.line_range(5));
        assert_eq!(
            other_side(&text, gone.start + 2),
            None,
            "the new side of the hunk is all fillers: no line past the heading"
        );
        assert_eq!(
            other_side(&text, three.start + 2),
            Some(two.start + 1),
            "the added line's old side: the removed line of its hunk, not the next hunk's"
        );
    }
}
