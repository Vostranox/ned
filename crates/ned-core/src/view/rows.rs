// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Read-only cursor rows can show another buffer's text, such as old lines in a comparison.
//! The selection holds buffer anchors. [`OnRows`] tracks the head and mark on the displayed rows.
//! Rows above a line anchor at its start. Rows below anchor at the next line's start or EOF.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, Pos, ViewId};
use ned_display::{HitTarget, cluster_cells};
use ned_layout::{CursorRow, RecenterAt, RowPaint, RowSpot, Spot};
use ned_text::{
    CursorRows, DecorFilter, DecorKind, DecorLayer, Goal, RegionState, Selection, SelectionSet, Text,
};
use unicode_segmentation::UnicodeSegmentation;

use super::view::{View, with_layout};
use crate::editor::Editor;

#[derive(Clone, Copy, Debug)]
pub struct Owner {
    /// Return true if rows might appear here so motions know to check the layout.
    pub shows: fn(&Editor, ViewId) -> bool,
    /// Decorates `lines` in `view` in addition to the visible lines, so a copy can reach beyond them.
    pub cover: fn(&mut Editor, ViewId, Range<u32>),
}

#[derive(Default)]
struct Owners(Vec<Owner>);

pub fn own(ed: &mut Editor, owner: Owner) {
    ed.ext.get_or_default::<Owners>().0.push(owner);
}

fn may_show(ed: &Editor, view: ViewId) -> bool {
    ed.ext
        .get::<Owners>()
        .is_some_and(|owners| owners.0.iter().any(|o| (o.shows)(ed, view)))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OnRows {
    head: Option<Stand>,
    mark: Option<Stand>,
    /// Selection generation for both endpoints, write count for the head alone.
    written: (u64, u64),
}

impl OnRows {
    fn is_empty(&self) -> bool {
        self.head.is_none() && self.mark.is_none()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Stand {
    spot: RowSpot,
    at: Pos,
    /// The buffer and line shown here. Wrapping the host line can move the row.
    source: (BufferId, u32),
}

fn written(sels: &SelectionSet) -> (u64, u64) {
    (sels.generation(), sels.writes())
}

/// A write clears the head's row even at the same anchor. The mark keeps its row while its anchor holds.
fn held(v: &View) -> OnRows {
    let rows = v.rows;
    if rows.is_empty() {
        return rows;
    }
    let primary = *v.sels.primary();
    let same = v.sels.len() == 1 && rows.written.0 == v.sels.generation();
    let unwritten = same && rows.written == written(&v.sels);
    OnRows {
        head: rows.head.filter(|s| unwritten && s.at == primary.head),
        mark: rows.mark.filter(|s| same && Some(s.at) == primary.mark),
        written: rows.written,
    }
}

fn current(ed: &mut Editor, view: ViewId) -> OnRows {
    let Some(v) = ed.views.get(view) else {
        return OnRows::default();
    };
    if v.rows.is_empty() {
        return v.rows;
    }
    ed.flush(v.buffer);
    let mut kept = held(&ed.views[view]);
    for stand in [&mut kept.head, &mut kept.mark] {
        *stand = stand.and_then(|mut s| {
            s.spot.row = row_showing(ed, view, s.spot.line, s.source, s.spot.row)?;
            Some(s)
        });
    }
    ed.views[view].rows = kept;
    kept
}

pub fn head(ed: &mut Editor, view: ViewId) -> Option<RowSpot> {
    current(ed, view).head.map(|s| s.spot)
}

/// Checks the selection only, so key lookup needs no layout query.
pub fn head_as_kept(ed: &Editor, view: ViewId) -> Option<RowSpot> {
    Some(held(ed.views.get(view)?).head?.spot)
}

/// Owners must keep these lines decorated even when they scroll out of view.
pub fn stood_lines(ed: &Editor, view: ViewId) -> impl Iterator<Item = u32> + use<> {
    let on = ed.views.get(view).map(held).unwrap_or_default();
    [on.head, on.mark].into_iter().flatten().map(|s| s.spot.line)
}

pub fn row_at(ed: &mut Editor, view: ViewId, spot: RowSpot) -> Option<CursorRow> {
    with_layout(ed, view, |layout, doc| {
        layout.cursor_row(doc, spot.line, spot.row)
    })
    .flatten()
}

pub(crate) fn row_showing(
    ed: &mut Editor,
    view: ViewId,
    line: u32,
    (source, shows): (BufferId, u32),
    near: u32,
) -> Option<u32> {
    with_layout(ed, view, |layout, doc| {
        let matches = |r: CursorRow| r.rows.source == source && r.lines().contains(&shows);
        // A row above a long line need not measure the whole line on every redisplay.
        if layout.cursor_row(doc, line, near).is_some_and(matches) {
            return Some(near);
        }
        let info = layout.block_info(doc, line);
        (0..info.above)
            .chain(info.above + info.text..info.rows())
            .find(|&row| row != near && layout.cursor_row(doc, line, row).is_some_and(matches))
    })
    .flatten()
}

fn anchor(text: &Text, spot: RowSpot, above: bool) -> Pos {
    if above {
        text.line_range(spot.line).start
    } else if spot.line + 1 < text.line_count() {
        text.line_range(spot.line + 1).start
    } else {
        text.len()
    }
}

fn endpoint(ed: &mut Editor, view: ViewId, spot: Spot) -> Option<(Pos, Option<Stand>)> {
    let spot = match spot {
        Spot::Pos(p) => return Some((p, None)),
        Spot::Row(spot) => spot,
    };
    let row = row_at(ed, view, spot)?;
    let source = (row.rows.source, row.lines().start);
    let buffer = ed.views.get(view)?.buffer;
    let at = anchor(ed.buffers.get(buffer)?.text(), spot, row.above);
    Some((at, Some(Stand { spot, at, source })))
}

/// Read the old rows before `change` invalidates them. Save the write count afterwards.
fn write(
    ed: &mut Editor,
    view: ViewId,
    change: impl FnOnce(&mut SelectionSet),
    stands: impl FnOnce(OnRows) -> OnRows,
) {
    let Some(v) = ed.views.get_mut(view) else {
        return;
    };
    let on = held(v);
    change(&mut v.sels);
    v.rows = OnRows {
        written: written(&v.sels),
        ..stands(on)
    };
}

fn set_primary(sels: &mut SelectionSet, f: impl FnOnce(Selection) -> Selection) {
    let primary = sels.primary_index();
    let kept = *sels.primary();
    sels.set(primary, f(kept));
}

/// Only a single cursor can stand on a cursor row.
pub fn place(ed: &mut Editor, view: ViewId, head: Spot, goal: Option<Goal>) {
    let Some((at, stand)) = endpoint(ed, view, head) else {
        return;
    };
    if stand.is_some() && ed.views[view].sels.len() != 1 {
        return;
    }
    write(
        ed,
        view,
        |sels| {
            set_primary(sels, |kept| Selection {
                head: at,
                goal,
                ..kept
            })
        },
        |on| OnRows { head: stand, ..on },
    );
}

/// Returns the rows moved, or `None` to let ordinary motion run when no cursor row was involved.
pub fn vertical(ed: &mut Editor, view: ViewId, n: i32) -> Option<i32> {
    let from = start(ed, view)?;
    let goal = ed.views.get(view)?.sels.primary().goal;
    let moved = with_layout(ed, view, |layout, doc| layout.move_rows(doc, from, goal, n)).flatten()?;
    place(ed, view, moved.spot, Some(moved.goal));
    Some(moved.moved)
}

/// Counts each cursor row as a line. `false` leaves the motion to the ordinary command.
pub fn half_page(ed: &mut Editor, view: ViewId, down: bool) -> bool {
    let Some(from) = start(ed, view) else {
        return false;
    };
    let to = with_layout(ed, view, |layout, doc| {
        let half = i32::try_from((layout.rows() / 2).max(1)).unwrap_or(1);
        let to = layout.move_lines(doc, from, if down { half } else { -half })?;
        match to {
            Spot::Row(spot) => layout.recenter_row(doc, spot),
            Spot::Pos(p) => layout.recenter(doc, p, RecenterAt::Middle, 0),
        }
        Some(to)
    })
    .flatten();
    let Some(to) = to else {
        return false;
    };
    place(ed, view, to, None);
    true
}

/// After paging, `left` means the text cursor scrolled out of view. Return `false` for ordinary landing.
pub fn paged(ed: &mut Editor, view: ViewId, down: bool, left: bool) -> bool {
    if start(ed, view).is_none() {
        return false;
    }
    let on = current(ed, view);
    let to = with_layout(ed, view, |layout, doc| match on.head {
        Some(stand) if layout.shows_row(doc, stand.spot) => Some(None),
        Some(_) => layout.edge_cursor_row(doc, down).map(Some),
        None if left => layout.edge_cursor_row(doc, down).map(Some),
        None => None,
    })
    .flatten();
    match to {
        Some(Some(spot)) => place(ed, view, Spot::Row(spot), None),
        Some(None) => {}
        None => return false,
    }
    true
}

fn start(ed: &mut Editor, view: ViewId) -> Option<Spot> {
    if ed.views.get(view)?.rows.head.is_none() && !may_show(ed, view) {
        return None;
    }
    let on = current(ed, view);
    let v = ed.views.get(view)?;
    (v.sels.len() == 1).then(|| spot_of(on.head, v.sels.primary().head))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Along {
    Clusters(i64),
    Start,
    End,
    Indentation,
}

pub fn along(ed: &mut Editor, view: ViewId, how: Along) -> bool {
    along_by(ed, view, |_, text, at| match how {
        Along::Clusters(n) => clusters(text, at, n),
        Along::Start => 0,
        Along::End => text.len(),
        Along::Indentation => text.len() - text.trim_start_matches([' ', '\t']).len(),
    })
}

/// Moves within the displayed text of a cursor row, keeping its buffer anchor. `target` receives
/// the text and current byte offset and must return a byte offset on a character boundary in it.
pub fn along_by(ed: &mut Editor, view: ViewId, target: impl FnOnce(&Editor, &str, Pos) -> Pos) -> bool {
    let Some(spot) = head(ed, view) else {
        return false;
    };
    let Some(row) = row_at(ed, view, spot) else {
        return false;
    };
    let text = &*row.text;
    let at = byte_at(text, spot.col);
    let to = target(ed, text, at);
    let col = cells(&text[..to]).min(row.reach);
    place(ed, view, Spot::Row(RowSpot { col, ..spot }), None);
    true
}

/// The starting byte of the cluster at cell `col`, or the end of `text` past its last cell.
fn byte_at(text: &str, col: u32) -> usize {
    let mut x = 0;
    for (at, g) in text.grapheme_indices(true) {
        let w = u32::from(cluster_cells(g).max(1));
        if x + w > col {
            return at;
        }
        x += w;
    }
    text.len()
}

fn cells(text: &str) -> u32 {
    text.graphemes(true)
        .map(|g| u32::from(cluster_cells(g).max(1)))
        .sum()
}

fn clusters(text: &str, at: usize, n: i64) -> usize {
    let steps = usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX);
    if n >= 0 {
        text[at..]
            .grapheme_indices(true)
            .map(|(i, g)| at + i + g.len())
            .take(steps)
            .last()
            .unwrap_or(at)
    } else {
        text[..at]
            .grapheme_indices(true)
            .rev()
            .map(|(i, _)| i)
            .take(steps)
            .last()
            .unwrap_or(at)
    }
}

/// The first byte of the first cluster starting at or beyond cell `col`, or the end of `line`.
pub fn source_byte(line: &str, col: u32, tab: u32) -> usize {
    let tab = tab.max(1);
    let mut x = 0;
    for (at, g) in line.grapheme_indices(true) {
        if x >= col {
            return at;
        }
        x += if g == "\t" {
            tab - x % tab
        } else {
            u32::from(cluster_cells(g).max(1))
        };
    }
    line.len()
}

pub(crate) fn press(ed: &mut Editor, view: ViewId, target: HitTarget) -> Option<Spot> {
    let spot = spot_hit(ed, view, target)?;
    if !super::pointer::collapse_for_click(ed, view) {
        return None;
    }
    place(ed, view, spot, None);
    if let Some(v) = ed.views.get_mut(view) {
        v.sels.set_region(RegionState::Inactive);
    }
    Some(spot)
}

fn spot_hit(ed: &mut Editor, view: ViewId, target: HitTarget) -> Option<Spot> {
    let HitTarget::Virtual {
        anchor,
        idx: row,
        col,
        ..
    } = target
    else {
        return None;
    };
    let buffer = super::flushed_buffer_of(ed, view).ok()?;
    let text = ed.buffers.get(buffer)?.text();
    let line = text.line_of(anchor.min(text.len()));
    let shown = row_at(ed, view, RowSpot { line, row, col: 0 })?;
    Some(Spot::Row(RowSpot {
        line,
        row,
        col: shown.col_at(u32::from(col)),
    }))
}

/// A missing starting row cancels the drag. Return `false` when neither endpoint is on a row.
pub(crate) fn drag(ed: &mut Editor, view: ViewId, anchor: Spot, target: HitTarget) -> bool {
    let head = match (target, spot_hit(ed, view, target)) {
        (_, Some(spot)) => spot,
        (HitTarget::Pos(p), None) if matches!(anchor, Spot::Row(_)) => Spot::Pos(p),
        _ => return false,
    };
    // Resolve both ends before moving either. Neither may turn into a writable anchor.
    if let Some((at, cursor)) = endpoint(ed, view, head)
        && let Some((from, mark)) = endpoint(ed, view, anchor)
        && super::pointer::collapse_for_click(ed, view)
    {
        let state = if head == anchor {
            RegionState::Inactive
        } else {
            RegionState::Active
        };
        write(
            ed,
            view,
            |sels| {
                set_primary(sels, |_| Selection {
                    head: at,
                    mark: Some(from),
                    goal: None,
                });
                sels.set_region(state);
            },
            |on| OnRows {
                head: cursor,
                mark,
                ..on
            },
        );
    } else {
        super::pointer::cancel_drag(ed);
    }
    true
}

pub(crate) fn leave(ed: &mut Editor, view: ViewId) {
    if let Some(v) = ed.views.get_mut(view) {
        v.rows = OnRows::default();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Follow {
    MarkAtHead,
    Exchange,
}

pub(crate) fn follow(ed: &mut Editor, view: ViewId, how: Follow, change: impl FnOnce(&mut SelectionSet)) {
    write(ed, view, change, |on| match how {
        Follow::MarkAtHead => OnRows { mark: on.head, ..on },
        Follow::Exchange => OnRows {
            head: on.mark,
            mark: on.head,
            ..on
        },
    });
}

/// When its row scrolls out of view, the head falls back to its buffer anchor.
pub(crate) fn scrolled(ed: &mut Editor, view: ViewId) {
    let Some(stand) = current(ed, view).head else {
        return;
    };
    let shown = with_layout(ed, view, |layout, doc| layout.shows_row(doc, stand.spot)).unwrap_or(false);
    if !shown && let Some(v) = ed.views.get_mut(view) {
        v.rows.head = None;
    }
}

pub(crate) fn paint_of(ed: &mut Editor, view: ViewId) -> RowPaint {
    let on = current(ed, view);
    let Some(v) = ed.views.get(view) else {
        return RowPaint::default();
    };
    let primary = *v.sels.primary();
    let region = match (on.head, on.mark, primary.mark) {
        (None, None, _) | (_, _, None) => None,
        (head, mark, Some(at)) => Some((spot_of(head, primary.head), spot_of(mark, at))),
    };
    RowPaint {
        cursor: on.head.map(|s| s.spot),
        region,
    }
}

fn spot_of(stand: Option<Stand>, at: Pos) -> Spot {
    stand.map_or(Spot::Pos(at), |s| Spot::Row(s.spot))
}

/// An inactive mark on a read-only row does not block edits at the head.
pub fn refusal(ed: &mut Editor, view: ViewId) -> Option<Arc<str>> {
    let active = ed.views.get(view)?.sels.region.is_active();
    refusal_at(ed, view, active)
}

/// Rectangles use both endpoints even when the mark is inactive. A cursor row's
/// anchor is not the displayed text, so it cannot supply a rectangle corner.
pub(crate) fn rectangle_refusal(ed: &mut Editor, view: ViewId) -> Option<Arc<str>> {
    refusal_at(ed, view, true)
}

fn refusal_at(ed: &mut Editor, view: ViewId, include_mark: bool) -> Option<Arc<str>> {
    let on = current(ed, view);
    let stand = on.head.or(on.mark.filter(|_| include_mark))?;
    Some(Arc::clone(&row_at(ed, view, stand.spot)?.rows.refusal))
}

/// The row label, first source line (zero-based) and display column.
pub fn position(ed: &mut Editor, view: ViewId) -> Option<(Arc<str>, (u32, u32))> {
    let spot = head(ed, view)?;
    let row = row_at(ed, view, spot)?;
    Some((Arc::clone(&row.rows.label), (row.lines().start, spot.col)))
}

/// `Row` holds the selected cells and whether the selection continues past the row.
enum Piece {
    Text(Range<Pos>),
    Row(CursorRow, Range<u32>, bool),
}

/// Interleave buffer text and cursor rows in display order when either endpoint is on a row.
pub fn selected_text(ed: &mut Editor, view: ViewId) -> Option<String> {
    let on = current(ed, view);
    if on.is_empty() {
        return None;
    }
    let v = ed.views.get(view)?;
    let (buffer, primary) = (v.buffer, *v.sels.primary());
    let held = (primary.head, primary.mark?);
    let ends = (spot_of(on.head, held.0), spot_of(on.mark, held.1));
    let text = ed.buffers.get(buffer)?.text().clone();
    let lines = span(&text, ends);
    // Owners decorate the visible lines with a margin. A copy may need rows beyond that margin.
    let owners = ed.ext.get::<Owners>().map(|o| o.0.clone()).unwrap_or_default();
    for owner in owners {
        (owner.cover)(ed, view, lines.clone());
    }
    let anchors = row_lines(ed, view, buffer, &text, lines);
    let pieces = with_layout(ed, view, |layout, doc| {
        let (from, to) = if layout.ordered(doc, ends) == ends {
            held
        } else {
            (held.1, held.0)
        };
        let mut pieces = Vec::new();
        let mut done = from;
        for line in anchors {
            let info = layout.block_info(doc, line);
            for row in (0..info.above).chain(info.above + info.text..info.rows()) {
                let Some(shown) = layout.cursor_row(doc, line, row) else {
                    continue;
                };
                let at = RowSpot { line, row, col: 0 };
                let Some((cells, past_end)) = layout.region_on_row(doc, ends, at.top(), shown.cells()) else {
                    continue;
                };
                let stands_at = anchor(&text, at, shown.above).clamp(done, to);
                if stands_at > done {
                    pieces.push(Piece::Text(done..stands_at));
                    done = stands_at;
                }
                pieces.push(Piece::Row(shown, cells, past_end));
            }
        }
        if to > done {
            pieces.push(Piece::Text(done..to));
        }
        pieces
    })?;
    let mut out = String::new();
    for piece in pieces {
        match piece {
            Piece::Text(range) => out.push_str(&text.slice(range).to_cow()),
            Piece::Row(row, cells, past_end) => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                row_text(ed, &row, &cells, past_end, &mut out);
            }
        }
    }
    Some(out)
}

fn span(text: &Text, ends: (Spot, Spot)) -> Range<u32> {
    let line = |spot: Spot| match spot {
        Spot::Pos(p) => text.line_of(p.min(text.len())),
        Spot::Row(s) => s.line,
    };
    let (a, b) = (line(ends.0), line(ends.1));
    a.min(b)..a.max(b) + 1
}

fn row_lines(ed: &Editor, view: ViewId, buffer: BufferId, text: &Text, lines: Range<u32>) -> Vec<u32> {
    let Some(store) = ed.buffers.get(buffer).map(|b| b.decor()) else {
        return Vec::new();
    };
    let bytes = text.line_range(lines.start).start..text.len().min(text.line_range(lines.end - 1).end + 1);
    let filter = DecorFilter {
        view: Some(view),
        layer: DecorLayer::Doc,
        namespaces: None,
    };
    let mut found: Vec<u32> = store
        .query(bytes, &filter)
        .filter(|(_, _, d)| {
            matches!(d.kind, DecorKind::VirtualLines { .. })
                && d.data.as_ref().is_some_and(|data| data.is::<CursorRows>())
        })
        .map(|(range, _, _)| text.line_of(range.start.min(text.len())))
        .filter(|l| lines.contains(l))
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// Copy from the source to preserve tabs. `past_end` includes text clipped by the window.
fn row_text(ed: &Editor, row: &CursorRow, cells: &Range<u32>, past_end: bool, out: &mut String) {
    let Some(source) = ed.buffers.get(row.rows.source).map(|b| b.text()) else {
        return;
    };
    let lines = row.lines();
    let line = |l: u32| source.slice(source.line_range(l)).to_cow();
    if lines.len() > 1 {
        // Selecting the start of a multi-line row copies all its lines.
        if cells.start == 0 && (past_end || !cells.is_empty()) {
            let rest: Vec<_> = lines.map(line).collect();
            out.push_str(&rest.join("\n"));
            if past_end {
                out.push('\n');
            }
        }
        return;
    }
    let Some(l) = lines.clone().next().filter(|&l| l < source.line_count()) else {
        return;
    };
    let shown = line(l);
    let from = source_byte(&shown, cells.start, row.rows.tab);
    let to = if past_end {
        shown.len()
    } else {
        source_byte(&shown, cells.end, row.rows.tab)
    };
    out.push_str(&shown[from.min(to)..to]);
    if past_end {
        out.push('\n');
    }
}
