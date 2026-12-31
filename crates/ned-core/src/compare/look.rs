// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Scope comparison decorations to their windows. Limit work to the visible lines plus a
//! screen on either side, extending the range for inline selections.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, ViewId};
use ned_layout::Top;
use ned_text::{
    CursorRows, DecorKind, DecorScope, Decoration, Gravity, Placement, StyledText, Text, VRow, cluster_cells,
};
use unicode_segmentation::UnicodeSegmentation;

use super::model::{Model, Side};
use super::session::{self, Layout};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::option::TAB_WIDTH;
use crate::option::store::opt;
use crate::syntax::snippet::SnippetFaces;
use crate::view::rows;

const WOVEN_BYTES: usize = 1024;

/// The most lines of one side of a hunk measured for their wrapped rows; the rest count a row each.
const MEASURED: u32 = 512;

/// A single huge deletion could otherwise allocate a filler row for every deleted line.
const FILLER_ROWS: u32 = 2_000;

/// Stop following inside huge hunks before the shorter side runs out of filler.
const FOLLOWED_ROWS: u32 = FILLER_ROWS;

/// Include surrounding syntax so multiline strings and comments keep their colours.
const CONTEXT_LINES: u32 = 50;

/// One extra row represents all remaining lines, including when copying a selection.
const WOVEN_LINES: u32 = 400;

#[derive(Clone, Copy, Debug)]
pub(super) struct Faces {
    pub(super) added: FaceId,
    pub(super) removed: FaceId,
    pub(super) filler: FaceId,
    pub(super) added_word: FaceId,
    pub(super) removed_word: FaceId,
}

struct Weave {
    syntax: Option<SnippetFaces>,
    tab: usize,
    /// A's buffer, whose lines take the cursor. `None` for text without a source buffer.
    source: Option<BufferId>,
    /// Whether to mark changed blanks.
    marks: bool,
}

const SPACE_MARK: char = '\u{2423}';

const TAB_MARK: char = '\u{2192}';

pub const READ_ONLY: &str = "The old lines are read-only: C copies the hunk, R puts it back";

const OLD: &str = "old";

fn namespace(ed: &mut Editor) -> ned_base::NamespaceId {
    crate::decor::namespace(ed, super::NAMESPACE)
}

pub(super) fn clear(ed: &mut Editor, b: BufferId) {
    let ns = namespace(ed);
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.derived().decor.replace(ns, None, Vec::new());
    }
}

pub(super) fn decorate_all(cx: &mut Cx<'_>, id: u64) {
    decorate(cx, id, Side::B);
    decorate(cx, id, Side::A);
}

pub(super) fn decorate(cx: &mut Cx<'_>, id: u64, side: Side) {
    let ed = cx.editor();
    let wanted = session::get(ed, id)
        .and_then(|c| c.view(side))
        .and_then(|view| shown_lines(ed, view));
    if let Some(wanted) = wanted {
        decorate_at(ed, id, side, wanted);
    }
}

pub(super) fn decorate_at(ed: &mut Editor, id: u64, side: Side, wanted: Range<u32>) {
    decorate_with(ed, id, side, wanted, 0..0);
}

pub(super) fn weaves(ed: &Editor, view: ViewId) -> bool {
    session::of_view(ed, view).is_some_and(|(c, side)| c.layout == Layout::Inline && side == Side::B)
}

/// A copy can reach old lines outside the decorated range.
pub(super) fn cover(ed: &mut Editor, view: ViewId, lines: Range<u32>) {
    let id = session::of_view(ed, view)
        .filter(|(c, side)| c.layout == Layout::Inline && *side == Side::B)
        .map(|(c, _)| c.id);
    if let (Some(id), Some(shown)) = (id, shown_lines(ed, view)) {
        decorate_with(ed, id, Side::B, shown, lines);
    }
}

/// Keep old rows under the cursor or mark decorated even when they scroll out of view.
fn decorate_with(ed: &mut Editor, id: u64, side: Side, wanted: Range<u32>, also: Range<u32>) {
    let Some(c) = session::get(ed, id) else {
        return;
    };
    let (layout, buffer, other) = (c.layout, c.buffer(side), c.buffer(side.other()));
    let Some(view) = c.view(side) else {
        return;
    };
    let other_view = c.view(side.other());
    // The last drawn model may lag behind the latest edit.
    let Some(model) = c.model.as_ref().map(|(m, _)| Arc::clone(m)) else {
        return;
    };
    let widths = [view, other_view.unwrap_or(view)].map(|v| text_cols(ed, v));
    let count = ed.buffers.get(buffer).map_or(0, |b| b.text().line_count());
    let also = match layout {
        Layout::Inline if side == Side::B => {
            rows::stood_lines(ed, view).fold(also, |held, line| hull(&held, &(line..line + 1)))
        }
        _ => also,
    };
    if c.decorated[side.index()].as_ref().is_some_and(|(on, at)| {
        *at == widths && covers(on, &wanted, count) && (also.is_empty() || hull(on, &also) == *on)
    }) {
        return;
    }
    let Some(faces) = ed.ext.get::<Faces>().copied() else {
        return;
    };
    ed.flush(buffer);
    ed.flush(other);
    let (Some(mine), Some(theirs)) = (
        ed.buffers.get(buffer).map(|b| b.text().clone()),
        ed.buffers.get(other).map(|b| b.text().clone()),
    ) else {
        return;
    };
    let lines = hull(&margin(&wanted, mine.line_count()), &also);
    let scope = DecorScope::View(view);
    let decorations = match layout {
        Layout::SideBySide => {
            let fills = fills(ed, &model, side, (view, other_view), &lines);
            side_by_side(&model, side, &mine, scope, &lines, faces, &fills)
        }
        Layout::Inline if side == Side::B => {
            let weave = Weave {
                syntax: SnippetFaces::of_buffer(ed, other),
                tab: opt(ed, TAB_WIDTH, buffer, view).max(1) as usize,
                source: Some(other),
                marks: false,
            };
            inline(&model, (&mine, &theirs), scope, &lines, faces, &weave)
        }
        Layout::Inline => Vec::new(),
    };
    let ns = namespace(ed);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.derived().decor.replace(ns, None, decorations);
    }
    if let Some(c) = session::get_mut(ed, id) {
        c.decorated[side.index()] = Some((lines, widths));
    }
}

fn shown_lines(ed: &Editor, view: ViewId) -> Option<Range<u32>> {
    let v = ed.views.get(view)?;
    Some(match v.visible {
        Some(shown) => shown.first_line..shown.last_line + 1,
        None => {
            let top = v.layout.top().block;
            top..top + v.layout.rows().max(1)
        }
    })
}

fn text_cols(ed: &Editor, view: ViewId) -> u32 {
    ed.views
        .get(view)
        .and_then(|v| v.visible)
        .map_or(0, |shown| shown.text_cols)
}

/// Keep half a screen in reserve so small scrolls reuse the decorations.
fn covers(on: &Range<u32>, wanted: &Range<u32>, count: u32) -> bool {
    let half = wanted.len() as u32 / 2;
    (on.start == 0 || on.start + half <= wanted.start) && (on.end > count || wanted.end + half <= on.end)
}

fn hull(a: &Range<u32>, b: &Range<u32>) -> Range<u32> {
    if b.is_empty() {
        a.clone()
    } else {
        a.start.min(b.start)..a.end.max(b.end)
    }
}

/// Include one past the last line for a deletion at EOF.
fn margin(lines: &Range<u32>, count: u32) -> Range<u32> {
    let screen = (lines.len() as u32).max(24);
    lines.start.saturating_sub(screen)..(lines.end + screen).min(count + 1)
}

fn shown_in(scope: DecorScope, range: Range<usize>, kind: DecorKind) -> Decoration {
    Decoration {
        range,
        kind,
        priority: 90,
        scope,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn tint(text: &Text, lines: &Range<u32>, scope: DecorScope, face: FaceId) -> Option<Decoration> {
    if lines.is_empty() {
        return None;
    }
    let start = text.line_range(lines.start).start;
    let end = text.line_range(lines.end - 1).end;
    Some(shown_in(scope, start..end, DecorKind::LineFace { face }))
}

/// Keep syntax colours above word tints. Clip stale model ranges to the current text.
fn word_tints(
    text: &Text,
    words: &[Range<usize>],
    lines: &Range<u32>,
    scope: DecorScope,
    face: FaceId,
) -> impl Iterator<Item = Decoration> {
    let shown = if lines.is_empty() {
        0..0
    } else {
        text.line_range(lines.start).start..text.line_range(lines.end - 1).end
    };
    let first = words.partition_point(|w| w.end <= shown.start);
    words[first..]
        .iter()
        .take_while(move |w| w.start < shown.end)
        .map(move |w| w.start.max(shown.start)..w.end.min(shown.end))
        .filter(|w| !w.is_empty())
        .map(move |w| shown_in(scope, w, DecorKind::Underlay { face }))
}

fn rows_at(scope: DecorScope, at: usize, placement: Placement, rows: Vec<VRow>) -> Decoration {
    shown_in(
        scope,
        at..at,
        DecorKind::VirtualLines {
            placement,
            rows: Arc::from(rows),
            wrap: false,
            embed: None,
        },
    )
}

fn text_rows(ed: &mut Editor, view: Option<ViewId>, lines: &Range<u32>) -> u32 {
    let measured = lines.start..lines.end.min(lines.start + MEASURED);
    let rest = (lines.len() - measured.len()) as u32;
    let rows = view.and_then(|view| {
        crate::view::view::with_layout(ed, view, |layout, doc| {
            measured
                .clone()
                .map(|line| layout.block_info(doc, line).text.max(1))
                .sum::<u32>()
        })
    });
    rows.unwrap_or(measured.len() as u32) + rest
}

/// Empty hunks put filler below the preceding line. `None` means above the first line.
fn fills(
    ed: &mut Editor,
    model: &Model,
    side: Side,
    views: (ViewId, Option<ViewId>),
    lines: &Range<u32>,
) -> Vec<(Option<u32>, u32)> {
    let mut out = Vec::new();
    for hunk in &model.hunks()[model.hunks_in(side, lines.clone())] {
        let (mine, theirs) = (hunk.lines(side), hunk.lines(side.other()));
        let own = text_rows(ed, Some(views.0), mine);
        let other = text_rows(ed, views.1, theirs);
        if other > own {
            let below = if mine.is_empty() {
                mine.start.checked_sub(1)
            } else {
                Some(mine.end - 1)
            };
            out.push((below, (other - own).min(FILLER_ROWS)));
        }
    }
    out
}

fn side_by_side(
    model: &Model,
    side: Side,
    text: &Text,
    scope: DecorScope,
    lines: &Range<u32>,
    faces: Faces,
    fills: &[(Option<u32>, u32)],
) -> Vec<Decoration> {
    let (face, word) = match side {
        Side::A => (faces.removed, faces.removed_word),
        Side::B => (faces.added, faces.added_word),
    };
    let mut out = Vec::new();
    for i in model.hunks_in(side, lines.clone()) {
        let mine = model.hunks()[i].lines(side);
        let shown = mine.start.max(lines.start)..mine.end.min(lines.end);
        out.extend(tint(text, &shown, scope, face));
        if let Some(words) = model.words(i) {
            let words = match side {
                Side::A => &words.a,
                Side::B => &words.b,
            };
            out.extend(word_tints(text, words, &shown, scope, word));
        }
    }
    let filler = VRow {
        indent: 0,
        text: StyledText::plain("", None),
        face: Some(faces.filler),
        extend: true,
    };
    for &(below, rows) in fills {
        let rows = vec![filler.clone(); rows as usize];
        out.push(match below {
            Some(line) => rows_at(scope, text.line_range(line).start, Placement::Below, rows),
            None => rows_at(scope, 0, Placement::Above, rows),
        });
    }
    out
}

/// The trust review uses this in every window without a comparison session. Mark changed
/// blanks explicitly because tint alone can miss them.
pub fn inline_text(
    ed: &Editor,
    model: &Model,
    (b, a): (&Text, &Text),
    syntax: Option<SnippetFaces>,
    tab: usize,
) -> Vec<Decoration> {
    let Some(faces) = ed.ext.get::<Faces>().copied() else {
        return Vec::new();
    };
    let weave = Weave {
        syntax,
        tab: tab.max(1),
        source: None,
        marks: true,
    };
    inline(
        model,
        (b, a),
        DecorScope::Buffer,
        &(0..b.line_count() + 1),
        faces,
        &weave,
    )
}

fn inline(
    model: &Model,
    (b, a): (&Text, &Text),
    scope: DecorScope,
    lines: &Range<u32>,
    faces: Faces,
    weave: &Weave,
) -> Vec<Decoration> {
    let mut out = Vec::new();
    for i in model.hunks_in(Side::B, lines.clone()) {
        let hunk = &model.hunks()[i];
        let words = model.words(i);
        let shown = hunk.b.start.max(lines.start)..hunk.b.end.min(lines.end);
        out.extend(tint(b, &shown, scope, faces.added));
        if let Some(words) = words {
            out.extend(word_tints(b, &words.b, &shown, scope, faces.added_word));
            if weave.marks {
                out.extend(blank_marks(b, &words.b, &shown, scope, faces.added_word));
            }
        }
        if hunk.a.is_empty() {
            continue;
        }
        let removed = words.map_or(&[][..], |w| &w.a);
        let woven = hunk.a.start..hunk.a.end.min(hunk.a.start + WOVEN_LINES);
        let mut rows = woven_rows(a, &woven, removed, weave, faces);
        if woven.end < hunk.a.end {
            rows.push(more_rows(hunk.a.end - woven.end, faces.removed));
        }
        let count = b.line_count();
        let mut woven = if hunk.b.start < count || count == 0 {
            rows_at(scope, b.line_range(hunk.b.start).start, Placement::Above, rows)
        } else {
            rows_at(scope, b.line_range(count - 1).start, Placement::Below, rows)
        };
        // Old rows accept motion and selection but reject edits.
        woven.data = weave.source.map(|source| {
            Arc::new(CursorRows {
                source,
                lines: hunk.a.clone(),
                tab: u32::try_from(weave.tab).unwrap_or(u32::MAX),
                refusal: Arc::from(READ_ONLY),
                label: Arc::from(OLD),
            }) as ned_base::Payload
        });
        out.push(woven);
    }
    out
}

fn blank_marks(
    text: &Text,
    words: &[Range<usize>],
    lines: &Range<u32>,
    scope: DecorScope,
    face: FaceId,
) -> Vec<Decoration> {
    let shown = super::model::line_bytes(text, lines);
    let mut out = Vec::new();
    for blanks in super::words::blanks(text, words) {
        if blanks.start < shown.start || blanks.end > shown.end {
            continue;
        }
        for (at, c) in text.slice(blanks.clone()).to_cow().char_indices() {
            let mark = match c {
                ' ' => SPACE_MARK,
                '\t' => TAB_MARK,
                _ => continue,
            };
            let at = blanks.start + at;
            let mark = StyledText {
                text: Arc::from(mark.to_string()),
                faces: Arc::from([(0..u32::try_from(mark.len_utf8()).unwrap_or(0), face)]),
            };
            out.push(shown_in(scope, at..at + 1, DecorKind::Overlay { text: mark }));
        }
    }
    out
}

pub(super) fn woven_count(a: &Range<u32>) -> u32 {
    let len = a.len() as u32;
    len.min(WOVEN_LINES) + u32::from(len > WOVEN_LINES)
}

fn more_rows(rest: u32, face: FaceId) -> VRow {
    VRow {
        indent: 0,
        text: StyledText::plain(
            &format!("\u{22ef} {rest} more lines: side by side shows them"),
            None,
        ),
        face: Some(face),
        extend: true,
    }
}

fn woven_rows(
    a: &Text,
    lines: &Range<u32>,
    words: &[Range<usize>],
    weave: &Weave,
    faces: Faces,
) -> Vec<VRow> {
    let colours = weave
        .syntax
        .as_ref()
        .map(|syntax| colours_of(syntax, a, lines))
        .unwrap_or_default();
    let mut colours = colours.as_slice();
    let marked = if weave.marks {
        super::words::blanks(a, words)
    } else {
        Vec::new()
    };
    let mut marked = marked.as_slice();
    let mut words = words;
    lines
        .clone()
        .map(|line| {
            let range = a.line_range(line);
            let first = marked.partition_point(|m| m.end <= range.start);
            marked = &marked[first..];
            let marks: Vec<Range<usize>> = marked
                .iter()
                .take_while(|m| m.start < range.end)
                .map(|m| m.start.max(range.start) - range.start..m.end.min(range.end) - range.start)
                .collect();
            // Words first: earlier faces win where they overlap, and a word sets only its background.
            let mut spans = Vec::new();
            let first = words.partition_point(|w| w.end <= range.start);
            words = &words[first..];
            for w in words.iter().take_while(|w| w.start < range.end) {
                let w = w.start.max(range.start) - range.start..w.end.min(range.end) - range.start;
                spans.push((w, faces.removed_word));
            }
            let first = colours.partition_point(|(c, _)| c.end <= range.start);
            colours = &colours[first..];
            for (c, face) in colours.iter().take_while(|(c, _)| c.start < range.end) {
                let c = c.start.max(range.start) - range.start..c.end.min(range.end) - range.start;
                spans.push((c, *face));
            }
            woven(a, range, &spans, &marks, weave.tab, faces.removed)
        })
        .collect()
}

fn colours_of(syntax: &SnippetFaces, a: &Text, lines: &Range<u32>) -> Vec<(Range<usize>, FaceId)> {
    let context = lines.start.saturating_sub(CONTEXT_LINES)
        ..lines.end.saturating_add(CONTEXT_LINES).min(a.line_count());
    let read = super::model::line_bytes(a, &context);
    let wanted = super::model::line_bytes(a, lines);
    let source = a.slice(read.clone()).to_cow();
    let at = |p: usize| p.saturating_sub(read.start).min(source.len());
    let wanted = at(wanted.start)..at(wanted.end);
    // The faces come as bytes from the start of the range highlighted.
    let base = read.start + wanted.start;
    syntax
        .highlight(&source, wanted)
        .into_iter()
        .map(|(r, face)| (r.start + base..r.end + base, face))
        .collect()
}

/// Tab stops count display cells, including both cells of wide characters. Spans use bytes.
fn woven(
    a: &Text,
    range: Range<usize>,
    spans: &[(Range<usize>, FaceId)],
    marks: &[Range<usize>],
    tab: usize,
    face: FaceId,
) -> VRow {
    let cut = a.floor_char_boundary(range.start + range.len().min(WOVEN_BYTES));
    let raw = a.slice(range.start..cut).to_cow();
    let mut shown = String::with_capacity(raw.len());
    // Where each byte of the line lands in the row, and the row's end past the last.
    let mut moved = vec![0u32; raw.len() + 1];
    let mut column = 0;
    for (at, cluster) in raw.grapheme_indices(true) {
        let start = u32::try_from(shown.len()).unwrap_or(u32::MAX);
        moved[at..at + cluster.len()].fill(start);
        let marked = marks.iter().any(|m| m.contains(&at));
        if cluster == "\t" {
            let width = tab - column % tab;
            if marked {
                shown.push(TAB_MARK);
            }
            shown.extend(std::iter::repeat_n(' ', width - usize::from(marked)));
            column += width;
        } else if marked && cluster == " " {
            shown.push(SPACE_MARK);
            column += 1;
        } else {
            shown.push_str(cluster);
            column += usize::from(cluster_cells(cluster).max(1));
        }
    }
    moved[raw.len()] = u32::try_from(shown.len()).unwrap_or(u32::MAX);
    let to = |p: usize| moved[p.min(raw.len())];
    let faces: Vec<(Range<u32>, FaceId)> = spans
        .iter()
        .map(|(r, face)| (to(r.start)..to(r.end), *face))
        .filter(|(r, _)| !r.is_empty())
        .collect();
    VRow {
        indent: 0,
        text: StyledText {
            text: Arc::from(shown),
            faces: Arc::from(faces),
        },
        face: Some(face),
        extend: true,
    }
}

/// Ignore scroll events caused by following the other window.
pub(super) fn follow(cx: &mut Cx<'_>, id: u64, side: Side) {
    let ed = cx.editor();
    let Some(c) = session::get(ed, id) else {
        return;
    };
    let Some(view) = c.view(side) else {
        return;
    };
    let top = ed.views.get(view).map(|v| v.layout.top());
    let followed = matches!((c.synced, top), (Some((v, set)), Some(top)) if v == view && set == top);
    if let Some(c) = session::get_mut(ed, id) {
        c.synced = None;
    }
    if !followed {
        sync(cx, id, side);
    }
}

pub(super) fn sync(cx: &mut Cx<'_>, id: u64, from: Side) {
    let ed = cx.editor();
    let Some(c) = session::get(ed, id) else {
        return;
    };
    if c.layout != Layout::SideBySide {
        return;
    }
    let (Some(from_view), Some(to_view)) = (c.view(from), c.view(from.other())) else {
        return;
    };
    let Some(model) = c.model.as_ref().map(|(m, _)| Arc::clone(m)) else {
        return;
    };
    let to_buffer = c.buffer(from.other());
    let Some(v) = ed.views.get(from_view) else {
        return;
    };
    let top = v.layout.top();
    let from_line = ed
        .buffers
        .get(v.buffer)
        .map(|b| b.text().line_of(v.sels.primary().head))
        .unwrap_or(0);
    // Fillers equalize hunk heights, so count the same rows from the last unchanged line.
    // Start at its text row, past any filler for a deletion at the start.
    let anchor = model.anchor(from, top.block);
    let text_row = |ed: &mut Editor, view: ViewId, line: u32| {
        crate::view::view::with_layout(ed, view, |layout, doc| Top {
            block: line,
            row: layout.block_info(doc, line).above,
            px: 0,
        })
        .unwrap_or(Top::at(line))
    };
    let start_from = anchor.map_or(Top::at(0), |line| text_row(ed, from_view, line));
    let start_to = anchor.map_or(Top::at(0), |line| text_row(ed, to_view, model.facing(from, line)));
    let offset = crate::view::view::with_layout(ed, from_view, |layout, doc| {
        layout.rows_between(doc, start_from, top, FOLLOWED_ROWS)
    })
    .flatten();
    let Some(offset) = offset else {
        return;
    };
    let rows = ed.views.get(to_view).map_or(1, |to| to.layout.rows().max(1));
    let moved_to = |ed: &mut Editor| {
        crate::view::view::with_layout(ed, to_view, |layout, doc| {
            layout.move_top(doc, start_to, offset).0
        })
    };
    // The first pass locates the lines to decorate. The second counts their filler rows too.
    let Some(first) = moved_to(ed) else {
        return;
    };
    decorate_at(ed, id, from.other(), first.block..first.block + rows);
    let Some(target) = moved_to(ed) else {
        return;
    };
    ed.flush(to_buffer);
    let Some(to) = ed.views.get(to_view) else { return };
    let head = to.sels.primary().head;
    let moved = to.layout.top() != target;
    if moved {
        crate::view::view::with_layout(ed, to_view, |layout, _| layout.set_top(target));
        if let Some(c) = session::get_mut(ed, id) {
            c.synced = Some((to_view, target));
        }
    }
    let visible = crate::view::view::with_layout(ed, to_view, |layout, doc| {
        let (point, _) = layout.locate(doc, head);
        layout
            .rows_between(doc, target, point, rows)
            .is_some_and(|offset| (0..i64::from(rows)).contains(&offset))
    });
    if visible != Some(true) {
        let facing = model.facing(from, from_line);
        let at = ed
            .buffers
            .get(to_buffer)
            .map(|b| b.text().line_range(facing).start);
        if let (Some(at), Some(to)) = (at, ed.views.get_mut(to_view)) {
            let primary = to.sels.primary_index();
            to.sels.set(primary, ned_text::Selection::at(at));
        }
    }
}
