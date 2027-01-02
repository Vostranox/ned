// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Shared candidate rows. Measure layout in cells and map highlights from
//! source bytes to display bytes after clipping and rearranging text.

use std::borrow::Cow;
use std::ops::Range;

use std::sync::Arc;

use ned_base::{FaceId, FrameId};
use ned_core::Editor;
use ned_core::cx::Cx;
use ned_core::face::{ColorRef, FaceSpec, Height};
use ned_core::prompt::annotation::{Field, FieldAt, SEPARATOR, separator_after};
use ned_core::registry::Registrar;
use ned_display::StyleFlags;
use ned_display::metrics::ProseMetrics;
use ned_match::{Highlight, MatchSnapshot, name_start};
use ned_platform::path::listing_char;
use ned_text::ProseStyle;
use smallvec::SmallVec;
use unicode_width::UnicodeWidthChar;

use super::Model;
use super::canvas::{Canvas, ProseSpan};
use crate::source::Candidate;
use crate::source::feed::{Feed, depth};

pub const PICKER_BORDER_FACE: &str = "picker-border";
pub const PREVIEW_LINE_FACE: &str = "picker-preview-line";
pub const PREVIEW_MATCH_FACE: &str = "picker-preview-match";
pub const PICKER_PROMPT_FACE: &str = "picker-prompt";
pub const ICON_FACE: &str = "completions-icon";
/// Cards measure variable-pitch directories at the face's size. Other layouts keep the grid.
pub const PATH_FACE: &str = "completion-path";
/// A separate face lets themes distinguish documentation from paths while sharing their defaults.
pub const DOC_FACE: &str = "completion-doc";

pub(crate) const PROSE_UNITS: usize = 64;

#[derive(Clone, Debug)]
pub(crate) struct PathProse {
    pub(crate) prose: Arc<ProseMetrics>,
    pub(crate) cell: f32,
    pub(crate) style: ProseStyle,
    pub(crate) pct: u16,
}

impl PathProse {
    pub(crate) fn of(cx: &mut Cx<'_>, frame: FrameId, name: &str) -> Option<PathProse> {
        let metrics = ned_core::view::frame::metrics_of(cx, frame);
        let ed = cx.editor();
        let face = ed.reg.faces.id(name)?;
        let (style, _) = ned_core::face::face_style(ed, face)?;
        if !style.flags.contains(StyleFlags::PROSE) {
            return None;
        }
        let Some(prose) = metrics.prose.clone() else {
            ned_core::view::frame::hold_for_prose(ed);
            return None;
        };
        Some(PathProse {
            prose,
            cell: metrics.advance(),
            style: ProseStyle::of(style.weight, style.italic),
            pct: style.size_pct,
        })
    }

    /// How wide `text` draws, in [`PROSE_UNITS`]ths of a cell, rounded up.
    pub(crate) fn units(&self, text: &str) -> usize {
        let px: f32 = text
            .chars()
            .filter(|&c| unicode_width::UnicodeWidthChar::width(c) != Some(0))
            .map(|c| {
                let cells = u8::try_from(c.width().unwrap_or(1)).unwrap_or(1);
                self.prose.advance(self.style, c, cells, self.pct)
            })
            .sum();
        (f64::from(px) / f64::from(self.cell.max(1.0)) * PROSE_UNITS as f64).ceil() as usize
    }

    fn span(&self, (range, text): (Range<usize>, &str), face: FaceId) -> ProseSpan {
        ProseSpan {
            range,
            face,
            pct: self.pct,
            style: self.style,
            cells: self.units(text).div_ceil(PROSE_UNITS),
        }
    }
}
pub const SEARCH_RUNNING_FACE: &str = "picker-running";
pub const SEARCH_FAILED_FACE: &str = "picker-failed";
pub const PROMPT_COUNT_FACE: &str = "prompt-count";
pub const PROMPT_COUNT_RUNNING_FACE: &str = "prompt-count-running";
pub const PROMPT_COUNT_FAILED_FACE: &str = "prompt-count-failed";

/// A click belongs to the item and the query that placed it at this index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RowId {
    pub index: usize,
    feed: (u64, u64),
    epoch: u64,
    item: u32,
}

/// Each snapshot must read candidates from the feed that produced it.
#[derive(Clone, Copy)]
pub(crate) struct Rows<'a> {
    snapshot: Option<&'a MatchSnapshot>,
    feed: Option<&'a Feed>,
    order: Option<&'a GroupOrder>,
    titled: bool,
    dimmed: bool,
    note: Option<&'a str>,
}

impl<'a> Rows<'a> {
    pub(crate) fn new(
        snapshot: Option<&'a MatchSnapshot>,
        feed: Option<&'a Feed>,
        order: Option<&'a GroupOrder>,
    ) -> Rows<'a> {
        Rows {
            snapshot,
            feed,
            order,
            titled: true,
            dimmed: false,
            note: None,
        }
    }

    pub(crate) fn titled(self, titled: bool) -> Rows<'a> {
        Rows { titled, ..self }
    }

    /// Dim stale rows and errors until the new search returns its first batch.
    pub(crate) fn dimmed(self, dimmed: bool) -> Rows<'a> {
        Rows { dimmed, ..self }
    }

    /// An empty note suppresses the presenter's default message.
    pub(crate) fn noted(self, note: Option<&'a str>) -> Rows<'a> {
        Rows { note, ..self }
    }

    pub(crate) fn note(&self) -> Option<&'a str> {
        self.note
    }

    pub(crate) fn is_dimmed(&self) -> bool {
        self.dimmed
    }

    pub(crate) fn note_face(&self, faces: &Faces) -> Option<FaceId> {
        if self.dimmed { faces.dimmed } else { faces.failed }
    }

    pub(crate) fn len(&self) -> usize {
        self.snapshot.map_or(0, MatchSnapshot::len)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn get(&self, k: usize) -> Option<&'a Candidate> {
        self.entry(k).map(|(_, item)| item)
    }

    pub(crate) fn entry(&self, index: usize) -> Option<(RowId, &'a Candidate)> {
        let (feed, snapshot) = (self.feed?, self.snapshot?);
        let k = self.order.map_or(index, |order| order.row(index));
        let id = RowId {
            index,
            feed: feed.identity(),
            epoch: snapshot.epoch(),
            item: snapshot.row(k)?.id,
        };
        Some((id, feed.candidate(id.item)?))
    }

    /// Widths cover the entire feed, including unmatched candidates.
    pub(crate) fn widest(&self) -> Widest {
        self.feed.map(Feed::widest).unwrap_or_default()
    }

    pub(crate) fn matches(&self, text: &str) -> bool {
        self.snapshot
            .is_some_and(|snapshot| snapshot.pattern().is_match(text))
    }

    pub(crate) fn highlights(&self, text: &str, out: &mut Vec<Highlight>) {
        out.clear();
        if let Some(snapshot) = self.snapshot {
            snapshot.pattern().highlight(text, out);
        }
    }

    pub(crate) fn group(&self, k: usize) -> Option<&'a str> {
        self.get(k).and_then(|c| c.group.as_deref())
    }

    /// Include the first visible group's title even when the group starts above the view.
    pub(crate) fn lines(&self, from: usize, to: usize) -> usize {
        let to = to.min(self.len());
        (from..to)
            .map(|k| 1 + usize::from(self.title_before(k, from)))
            .sum()
    }

    pub(crate) fn title_before(&self, k: usize, first: usize) -> bool {
        if !self.titled {
            return false;
        }
        let Some(group) = self.group(k) else {
            return false;
        };
        k == first || k == 0 || self.group(k - 1) != Some(group)
    }
}

/// Rotate rows at the leading group, preserving interleaved groups in visit order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GroupOrder {
    offset: usize,
    len: usize,
}

impl GroupOrder {
    pub(crate) fn new(offset: usize, len: usize) -> GroupOrder {
        GroupOrder { offset, len }
    }

    pub(crate) fn offset(&self) -> usize {
        self.offset
    }

    pub(crate) fn row(&self, k: usize) -> usize {
        if self.len == 0 {
            k
        } else {
            (k + self.offset) % self.len
        }
    }

    pub(crate) fn position(&self, row: usize) -> usize {
        if self.len == 0 {
            row
        } else {
            (row + self.len - self.offset % self.len) % self.len
        }
    }
}

/// Exact input, input with a slash and the default can be promoted out of item order.
const FRONT_ROWS: usize = 3;

fn partition(mut lo: usize, mut hi: usize, before: impl Fn(usize) -> bool) -> usize {
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if before(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Within a depth, search by id during the walk and by text once sorted.
/// Avoid scanning all rows before the selection.
pub(crate) fn row_of(
    snapshot: &MatchSnapshot,
    item: (u32, &str),
    hint: usize,
    in_item_order: bool,
) -> Option<usize> {
    let (id, text) = item;
    let is = |k: usize| snapshot.row(k).is_some_and(|row| row.id == id);
    if is(hint) {
        return Some(hint);
    }
    let len = snapshot.len();
    let front = FRONT_ROWS.min(len);
    if let Some(k) = (0..front).find(|&k| is(k)) {
        return Some(k);
    }
    let id_before = |k: usize| snapshot.row(k).is_some_and(|row| row.id < id);
    if in_item_order {
        let k = partition(front, len, id_before);
        return is(k).then_some(k);
    }
    let bucket = depth(text);
    let depth_of = |k: usize| snapshot.row(k).map_or(u16::MAX, |row| depth(row.text));
    let lo = partition(front, len, |k| depth_of(k) < bucket);
    let hi = partition(lo, len, |k| depth_of(k) <= bucket);
    let by_id = partition(lo, hi, id_before);
    if is(by_id) {
        return Some(by_id);
    }
    let by_text = partition(lo, hi, |k| {
        snapshot.row(k).is_some_and(|row| (row.text, row.id) < (text, id))
    });
    is(by_text).then_some(by_text)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GroupTitles {
    /// Only while the rows in view span two groups or more.
    Auto,
    Always,
    Never,
}

impl GroupTitles {
    pub(crate) fn named(name: &str) -> GroupTitles {
        match name {
            "auto" => GroupTitles::Auto,
            "always" => GroupTitles::Always,
            _ => GroupTitles::Never,
        }
    }
}

/// Rows stripped of their group prefix always need titles.
pub(crate) fn shows_titles(rows: &Rows<'_>, shown: Range<usize>, strip: bool, titles: GroupTitles) -> bool {
    match titles {
        _ if strip => true,
        GroupTitles::Always => true,
        GroupTitles::Never => false,
        GroupTitles::Auto => {
            let shown = shown.start..shown.end.min(rows.len());
            let Some(group) = rows.group(shown.start) else {
                return shown.into_iter().any(|k| rows.group(k).is_some());
            };
            (shown.start + 1..shown.end).any(|k| rows.group(k) != Some(group))
        }
    }
}

pub(crate) fn fitting(rows: &Rows<'_>, first: usize, height: usize) -> usize {
    let mut lines = 0;
    let mut k = first;
    while k < rows.len() {
        lines += 1 + usize::from(rows.title_before(k, first));
        if lines > height {
            break;
        }
        k += 1;
    }
    k - first
}

/// Visit each group once, even if it spans several runs.
pub(crate) fn rotate_group(
    rows: &Rows<'_>,
    feed: &Feed,
    start: usize,
    n: isize,
    reverse: bool,
) -> Option<usize> {
    if feed.group_count() < 2 {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let mut starts = Vec::new();
    let mut current = 0;
    for i in 0..rows.len() {
        let Some(group) = rows.group(i) else { continue };
        if !seen.insert(group) {
            continue;
        }
        if i == start {
            current = starts.len();
        }
        starts.push(i);
        // A forward step usually needs only the start of the next group, even in a large search.
        if (n < 0) == reverse && n != 0 && i > start && starts.len() - current > n.unsigned_abs() {
            break;
        }
        if starts.len() == feed.group_count() {
            break;
        }
    }
    if starts.len() < 2 {
        return None;
    }
    let step = n.unsigned_abs() % starts.len();
    let offset = if (n < 0) != reverse {
        starts.len() - step
    } else {
        step
    };
    Some(starts[(current + offset) % starts.len()])
}

/// If the leading group drops out, use the next group in item order when
/// available and row zero otherwise.
pub(crate) fn lead_start(snapshot: &MatchSnapshot, feed: &Feed, lead: &str) -> usize {
    let rows = Rows::new(Some(snapshot), Some(feed), None);
    let len = rows.len();
    let starts = |k: usize| rows.group(k) == Some(lead) && (k == 0 || rows.group(k - 1) != Some(lead));
    let front = FRONT_ROWS.min(len);
    if let Some(k) = (0..front).find(|&k| starts(k)) {
        return k;
    }
    match feed.group_start(lead) {
        Some(first) if feed.in_item_order() => {
            let k = partition(front, len, |k| snapshot.row(k).is_some_and(|row| row.id < first));
            // The first run may be filtered out while a later run of the same group remains.
            (k..len)
                .find(|&i| starts(i))
                .unwrap_or(if k < len { k } else { 0 })
        }
        _ => (front..len).find(|&k| starts(k)).unwrap_or(0),
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Faces {
    pub(crate) current: Option<FaceId>,
    pub(crate) group_title: Option<FaceId>,
    pub(crate) group_separator: Option<FaceId>,
    pub(crate) annotation: Option<FaceId>,
    pub(crate) icon: Option<FaceId>,
    pub(crate) prompt: Option<FaceId>,
    pub(crate) success: Option<FaceId>,
    pub(crate) narrow: Option<FaceId>,
    pub(crate) border: Option<FaceId>,
    pub(crate) matches: [Option<FaceId>; 4],
    pub(crate) path: Option<FaceId>,
    pub(crate) doc: Option<FaceId>,
    /// Matches found by the source before the picker filters the rows.
    pub(crate) source_match: Option<FaceId>,
    pub(crate) dimmed: Option<FaceId>,
    pub(crate) failed: Option<FaceId>,
    pub(crate) prose_path: Option<PathProse>,
    pub(crate) prose_doc: Option<PathProse>,
}

impl Faces {
    pub(crate) fn of(ed: &Editor) -> Faces {
        let id = |name: &str| ed.reg.faces.id(name);
        Faces {
            current: id("completion-current"),
            group_title: id("completion-group-title"),
            group_separator: id("completion-group-separator"),
            annotation: id("completion-annotation"),
            icon: id(ICON_FACE),
            prompt: id("prompt-label"),
            success: id("success"),
            narrow: id("picker-narrow"),
            border: id(PICKER_BORDER_FACE),
            source_match: id("picker-source-match"),
            dimmed: id("shadow"),
            failed: id(SEARCH_FAILED_FACE),
            path: id(PATH_FACE),
            doc: id(DOC_FACE),
            matches: [
                id("completion-match-0"),
                id("completion-match-1"),
                id("completion-match-2"),
                id("completion-match-3"),
            ],
            prose_path: None,
            prose_doc: None,
        }
    }

    /// A separator without a visible rule would leave blank cells before the title.
    pub(crate) fn with_drawn_rule(self, ed: &mut Editor) -> Faces {
        let group_separator = self.group_separator.filter(|&face| {
            ned_core::face::face_style(ed, face).is_some_and(|(style, _)| {
                style.strike.is_some() || style.underline.is_some() || style.overline.is_some()
            })
        });
        Faces {
            group_separator,
            ..self
        }
    }

    fn of_component(&self, component: usize) -> Option<FaceId> {
        self.matches[component % self.matches.len()]
    }
}

pub(crate) struct Shown {
    pub(crate) text: String,
    /// `(source byte, shown byte)` at the start of every source character kept, in order.
    map: Vec<(usize, usize)>,
    /// First visible source byte after clipping the start.
    from: usize,
    /// The end of the source bytes shown (the rest was cut).
    kept: usize,
    /// Display end offset before a trailing `…`.
    body: usize,
    /// Omitted source range and display byte of its replacement `…`.
    elided: Option<(Range<usize>, usize)>,
    cut: bool,
}

impl Shown {
    pub(crate) fn of(text: &str, width: usize, collapse: bool) -> Shown {
        let mut blank = false;
        Shown::line(text, width, |c| {
            let replaced = match c {
                '\n' => Some('↲'),
                '\t' | ' ' if collapse && blank => None,
                '\t' if collapse => Some(' '),
                c => Some(c),
            };
            blank = c == ' ' || c == '\t';
            replaced
        })
    }

    fn file(text: &str, width: usize) -> Shown {
        Shown::line(text, width, |c| Some(listing_char(c)))
    }

    fn line(text: &str, width: usize, mut show: impl FnMut(char) -> Option<char>) -> Shown {
        let mut shown = Shown {
            text: String::with_capacity(text.len().min(width * 4)),
            map: Vec::new(),
            from: 0,
            kept: 0,
            body: 0,
            elided: None,
            cut: false,
        };
        if width == 0 {
            shown.cut = !text.is_empty();
            return shown;
        }
        let mut cells = 0;
        for (at, c) in text.char_indices() {
            let end = at + c.len_utf8();
            let Some(c) = show(c) else {
                continue;
            };
            let w = c.width().unwrap_or(0);
            if cells + w > width.saturating_sub(1) && end < text.len() || cells + w > width {
                shown.text.push('…');
                shown.cut = true;
                return shown;
            }
            shown.map.push((at, shown.text.len()));
            shown.text.push(c);
            cells += w;
            shown.kept = end;
            shown.body = shown.text.len();
        }
        shown
    }

    pub(crate) fn tail(text: &str, width: usize) -> Shown {
        if path_cells(text) <= width {
            return Shown::file(text, width);
        }
        let mut room = width.saturating_sub(1);
        let mut from = text.len();
        for (at, c) in text.char_indices().rev() {
            let Some(left) = room.checked_sub(cell_width(listing_char(c))) else {
                break;
            };
            room = left;
            from = at;
        }
        Shown::suffix(text, from, width > 0)
    }

    fn suffix(text: &str, from: usize, ellipsis: bool) -> Shown {
        let mut shown = Shown {
            text: String::with_capacity(text.len() - from + '…'.len_utf8()),
            map: Vec::new(),
            from,
            kept: text.len(),
            body: 0,
            elided: None,
            cut: false,
        };
        if ellipsis {
            shown.text.push('…');
        }
        shown.cut = true;
        for (at, c) in text[from..].char_indices() {
            shown.map.push((from + at, shown.text.len()));
            shown.text.push(listing_char(c));
        }
        shown.body = shown.text.len();
        shown
    }

    /// Keep the last components and, if space permits, the first. Clip from the
    /// start when even the last component is too wide.
    pub(crate) fn middle(dir: &str, width: usize) -> Shown {
        Shown::middle_by(dir, width, path_cells)
    }

    /// Give `width` in the same units as `measure`, which can be fractions of a cell.
    pub(crate) fn middle_by(dir: &str, width: usize, measure: impl Fn(&str) -> usize) -> Shown {
        if measure(dir) <= width {
            return Shown::file(dir, path_cells(dir));
        }
        // The first component ends after its `/` (a root's `/` is part of it), the last one before the
        // trailing `/`.
        let root = usize::from(dir.starts_with('/'));
        let end = dir.trim_end_matches('/').len();
        let first = dir[root.min(end)..end].find('/').map_or(0, |k| root + k + 1);
        let fits = |head: usize| {
            let room = width.saturating_sub(measure(&dir[..head]) + measure("…"));
            dir[head..end]
                .match_indices('/')
                .map(|(k, _)| head + k)
                .find(|&from| from > head && measure(&dir[from..]) <= room)
                .map(|from| (head, from))
        };
        let Some((head, from)) = fits(first).or_else(|| fits(0)) else {
            let Some(room) = width.checked_sub(measure("…")) else {
                return Shown::file(dir, 0);
            };
            let mut from = dir.len();
            for (at, _) in dir.char_indices().rev() {
                if measure(&dir[at..]) > room {
                    break;
                }
                from = at;
            }
            return Shown::suffix(dir, from, true);
        };
        let mut shown = Shown {
            text: String::with_capacity(head + '…'.len_utf8() + dir.len() - from),
            map: Vec::new(),
            from: 0,
            kept: dir.len(),
            body: 0,
            elided: None,
            cut: false,
        };
        let push = |shown: &mut Shown, at: usize, c: char| {
            shown.map.push((at, shown.text.len()));
            shown.text.push(listing_char(c));
        };
        for (at, c) in dir[..head].char_indices() {
            push(&mut shown, at, c);
        }
        shown.elided = Some((head..from, shown.text.len()));
        shown.cut = true;
        push(&mut shown, head, '…');
        for (at, c) in dir[from..].char_indices() {
            push(&mut shown, from + at, c);
        }
        shown.body = shown.text.len();
        shown
    }

    pub(crate) fn cut(&self) -> bool {
        self.cut
    }

    /// Rebase source offsets so highlights for the whole path still apply.
    fn shifted(mut self, by: usize) -> Shown {
        for (src, _) in &mut self.map {
            *src += by;
        }
        self.from += by;
        self.kept += by;
        if let Some((gap, _)) = &mut self.elided {
            *gap = gap.start + by..gap.end + by;
        }
        self
    }

    /// A match starting in an omitted directory segment highlights its `…`.
    pub(crate) fn range(&self, range: &Range<usize>) -> Option<Range<usize>> {
        if range.start >= self.kept || range.end <= self.from {
            return None;
        }
        let start = match &self.elided {
            Some((gap, at)) if gap.contains(&range.start) => *at,
            _ => self.map.iter().find(|(src, _)| *src >= range.start)?.1,
        };
        let end = self
            .map
            .iter()
            .find(|(src, _)| *src >= range.end)
            .map_or(self.body, |(_, dst)| *dst);
        (start < end).then_some(start..end)
    }
}

pub(crate) fn match_faces(
    shown: &Shown,
    highlights: &[Highlight],
    faces: &Faces,
) -> SmallVec<[(Range<usize>, FaceId); 4]> {
    highlights
        .iter()
        .filter_map(|h| Some((shown.range(&h.range)?, faces.of_component(h.component)?)))
        .collect()
}

pub(crate) type Styled = SmallVec<[(Range<usize>, FaceId); 4]>;

/// Later faces win. Apply source styles, then source matches, then filter matches.
pub(crate) fn row_faces(
    shown: &Shown,
    (candidate, text): (&Candidate, &str),
    highlights: &[Highlight],
    faces: &Faces,
) -> Styled {
    if candidate.dimmed
        && let Some(face) = faces.dimmed
    {
        return smallvec::smallvec![(0..shown.text.len(), face)];
    }
    // The source's ranges index the candidate's text. They apply to that text or a suffix
    // (a row without its group prefix), but not to an unrelated title ([`Candidate::title`]).
    let cut = candidate.text.len().saturating_sub(text.len());
    let own = candidate.text.ends_with(text);
    let shown_range = |r: &Range<u32>| {
        let end = (r.end as usize).checked_sub(cut)?;
        let start = (r.start as usize).max(cut) - cut;
        shown.range(&(start..end))
    };
    let styles = candidate.styles.iter().filter(|_| own);
    let mut styled: Styled = styles
        .filter_map(|(r, face)| Some((shown_range(r)?, *face)))
        .collect();
    if let Some(face) = faces.source_match.filter(|_| own) {
        styled.extend(
            candidate
                .highlights
                .iter()
                .filter_map(|r| Some((shown_range(r)?, face))),
        );
    }
    styled.extend(match_faces(shown, highlights, faces));
    styled
}

const ANNOTATION_GAP: usize = 2;

/// Cap the info column's position in cells so one very long name does not push the info far
/// from the other names.
const INFO_COLUMN: usize = 60;

const ICON_CELLS: usize = 2;

/// The blanks between a file's name and its directory in every layout.
pub(crate) const DIR_GAP: usize = 2;

const DIR_CELLS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Align {
    Column,
    /// Right-align keys and plain annotations. Values share a column.
    Right,
    /// Clip long names before the info column. Fields use the card layout.
    Info,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnnotationAt {
    Column(usize),
    Directory(usize),
    Right(usize),
    Info { info: usize, fields: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RowLayout {
    pub(crate) width: usize,
    pub(crate) annotation: Option<AnnotationAt>,
    pub(crate) path: bool,
    pub(crate) icons: bool,
    /// Dim file directories and location line numbers.
    pub(crate) places: bool,
    /// Grouped locations begin with `LINE:` after removing the file prefix.
    pub(crate) lines: bool,
}

/// Only consume `LINE:`. The code itself can start with digits and a colon.
fn line_end(candidate: &Candidate, text: &str, lines: bool) -> Option<usize> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let line = lines && candidate.group.is_some() && digits > 0 && text[digits..].starts_with(':');
    line.then_some(digits + 1)
}

pub(crate) struct FileRow<'a> {
    /// Group titles have no candidate, so they get no marks or match highlights.
    candidate: Option<&'a Candidate>,
    path: Cow<'a, str>,
    /// Byte offset of the name in `path`.
    name: usize,
}

impl<'a> FileRow<'a> {
    /// Keep the trailing slash with the directory name.
    pub(crate) fn of(candidate: &'a Candidate, text: &'a str, paths: bool) -> Option<FileRow<'a>> {
        if paths || candidate.path {
            return Some(FileRow {
                candidate: Some(candidate),
                ..FileRow::title(text)
            });
        }
        let name = candidate.title.as_deref().unwrap_or(text);
        // The directory still participates in path matching when the title already shows it.
        let dir = candidate.dir.as_deref().filter(|dir| {
            !dir.is_empty()
                && ned_core::buffer::name::split_context(name).is_none_or(|(_, context)| context != *dir)
        });
        match dir {
            Some(dir) => {
                let dir = dir.strip_suffix('/').unwrap_or(dir);
                Some(FileRow {
                    candidate: Some(candidate),
                    path: Cow::Owned(format!("{dir}/{name}")),
                    name: dir.len() + 1,
                })
            }
            None => candidate.title.is_some().then_some(FileRow {
                candidate: Some(candidate),
                path: Cow::Borrowed(name),
                name: 0,
            }),
        }
    }

    pub(crate) fn title(path: &'a str) -> FileRow<'a> {
        FileRow {
            candidate: None,
            path: Cow::Borrowed(path),
            name: name_start(path),
        }
    }

    pub(crate) fn cells(&self) -> usize {
        let gap = if self.name > 0 { DIR_GAP } else { 0 };
        path_cells(&self.path) + gap
    }

    /// Match the name first, then the full path, just as the matcher does.
    pub(crate) fn highlights(&self, rows: &Rows<'_>, spans: &mut Vec<Highlight>) {
        let name = &self.path[self.name..];
        if self.name == 0 || !rows.matches(name) {
            rows.highlights(&self.path, spans);
            return;
        }
        rows.highlights(name, spans);
        for highlight in spans.iter_mut() {
            highlight.range = highlight.range.start + self.name..highlight.range.end + self.name;
        }
    }

    pub(crate) fn name(&self, room: usize, spans: &[Highlight], faces: &Faces) -> (Shown, Styled) {
        let path = &*self.path;
        let shown = Shown::tail(&path[self.name..], room).shifted(self.name);
        let styled = match self.candidate {
            Some(candidate) => row_faces(&shown, (candidate, path), spans, faces),
            None => faces
                .group_title
                .map(|face| (0..shown.text.len(), face))
                .into_iter()
                .collect(),
        };
        (shown, styled)
    }

    pub(crate) fn dir(&self, room: usize, spans: &[Highlight], faces: &Faces) -> Option<(Shown, Styled)> {
        if self.name == 0 || room < DIR_CELLS {
            return None;
        }
        let path = &*self.path;
        let shown = match &faces.prose_path {
            Some(prose) => Shown::middle_by(&path[..self.name], room * PROSE_UNITS, |s| prose.units(s)),
            None => Shown::middle(&path[..self.name], room),
        };
        let styled = self.candidate.map_or_else(Styled::new, |candidate| {
            row_faces(&shown, (candidate, path), spans, faces)
        });
        Some((shown, styled))
    }

    fn write(&self, canvas: &mut Canvas, (room, marks): (usize, usize), spans: &[Highlight], faces: &Faces) {
        let (name, styled) = self.name(room, spans, faces);
        canvas.push_styled(&name.text, styled);
        if let Some(candidate) = self.candidate {
            marks_into(canvas, candidate, marks);
        }
        let left = room.saturating_sub(cells(&name.text) + DIR_GAP);
        let Some((dir, matched)) = self.dir(left, spans, faces) else {
            return;
        };
        canvas.push(&" ".repeat(DIR_GAP), None);
        let start = canvas.text().len();
        push_path(canvas, &dir.text, faces);
        overlay_all(canvas, start, matched);
    }
}

fn push_path(canvas: &mut Canvas, text: &str, faces: &Faces) {
    let start = canvas.text().len();
    canvas.push(text, faces.path);
    if let (Some(prose), Some(face)) = (&faces.prose_path, faces.path) {
        canvas.prose(prose.span((start..canvas.text().len(), text), face));
    }
}

pub(crate) fn candidate_row(
    canvas: &mut Canvas,
    (candidate, text): (&Candidate, &str),
    rows: &Rows<'_>,
    faces: &Faces,
    spans: &mut Vec<Highlight>,
    layout: RowLayout,
) {
    let lead = if layout.icons {
        icon_into(canvas, candidate, faces);
        ICON_CELLS
    } else {
        0
    };
    let width = layout.width;
    // Keep column padding, including leading spaces that align zoxide scores.
    let annotation = candidate.annotation.as_deref().map(|a| match layout.annotation {
        Some(AnnotationAt::Info { .. } | AnnotationAt::Directory(_)) => a.trim_end(),
        _ => a.trim(),
    });
    let fields = candidate
        .fields
        .as_deref()
        .filter(|_| layout.annotation.is_some());
    let marks = marks_cells(candidate);
    let file = layout
        .places
        .then(|| FileRow::of(candidate, text, layout.path))
        .flatten();
    let line = line_end(candidate, text, layout.lines).filter(|_| layout.places && file.is_none());
    let shown_cells = file.as_ref().map_or_else(|| cells(text), FileRow::cells);
    // Keep a readable name and status before spending the rest of the row on a directory.
    let status_room = if marks == 0 {
        0
    } else {
        (lead + shown_cells.min(width.saturating_sub(lead) / 2) + marks).min(width)
    };
    let (right, room) = match (layout.annotation, annotation, fields) {
        (Some(AnnotationAt::Right(_) | AnnotationAt::Info { .. }), _, Some(fields)) => {
            (None, fields_text_room(fields, lead + shown_cells + marks, width))
        }
        (Some(AnnotationAt::Right(_)), Some(annotation), None) if !annotation.is_empty() => {
            let kept = (lead + shown_cells + marks).min(width / 2).max(status_room);
            let room = width.saturating_sub(kept + ANNOTATION_GAP);
            let shown = (room > 0).then(|| Shown::of(annotation, room, false));
            let text_room = shown
                .as_ref()
                .map_or(width, |a| width - ANNOTATION_GAP - cells(&a.text));
            (shown, text_room)
        }
        (Some(AnnotationAt::Info { info, .. } | AnnotationAt::Directory(info)), Some(annotation), _)
            if !annotation.is_empty() =>
        {
            (None, info.saturating_sub(ANNOTATION_GAP).max(status_room))
        }
        _ => (None, width),
    };
    let (room, marks) = name_and_marks(room.saturating_sub(lead), shown_cells, marks);
    match file {
        Some(file) => {
            file.highlights(rows, spans);
            file.write(canvas, (room, marks), spans, faces);
        }
        None => {
            rows.highlights(text, spans);
            let shown = if layout.path {
                Shown::file(text, room)
            } else {
                Shown::of(text, room, false)
            };
            let styled = row_faces(&shown, (candidate, text), spans, faces);
            let line = line
                .zip(faces.path)
                .and_then(|(end, face)| Some((shown.range(&(0..end))?, face)));
            match line {
                Some(line) => {
                    let start = canvas.text().len();
                    canvas.push_styled(&shown.text, [line]);
                    overlay_all(canvas, start, styled);
                }
                None => canvas.push_styled(&shown.text, styled),
            }
            marks_into(canvas, candidate, marks);
        }
    }
    if let (Some(at), Some(fields)) = (layout.annotation, fields) {
        fields_into(canvas, fields, at, width, faces);
        return;
    }
    let used = canvas.line_width();
    if let Some(right) = right {
        let blanks = width.saturating_sub(used + cells(&right.text));
        canvas.push(&" ".repeat(blanks), None);
        canvas.push(&right.text, faces.annotation);
        return;
    }
    let column = match layout.annotation {
        Some(
            AnnotationAt::Column(column)
            | AnnotationAt::Info { info: column, .. }
            | AnnotationAt::Directory(column),
        ) => column,
        Some(AnnotationAt::Right(_)) | None => return,
    };
    let Some(annotation) = annotation.filter(|a| !a.is_empty()) else {
        return;
    };
    let gap = column.saturating_sub(used).max(ANNOTATION_GAP);
    if used + gap + 1 >= width {
        return;
    }
    canvas.push(&" ".repeat(gap), None);
    let annotation = Shown::of(annotation, width - used - gap, false);
    if matches!(layout.annotation, Some(AnnotationAt::Directory(_))) {
        push_path(canvas, &annotation.text, faces);
    } else {
        canvas.push(&annotation.text, faces.annotation);
    }
}

/// Overlay matches so they retain the smaller size of `PATH_FACE`.
fn overlay_all(canvas: &mut Canvas, start: usize, styled: impl IntoIterator<Item = (Range<usize>, FaceId)>) {
    for (range, face) in styled {
        canvas.overlay(start + range.start..start + range.end, face);
    }
}

/// Split the row between its name and its trailing marks. A long running command can use all
/// the space after a short terminal name, or half the row when both are long.
fn name_and_marks(width: usize, name: usize, marks: usize) -> (usize, usize) {
    let marks = marks.min(width - name.min(width / 2));
    (width - marks, marks)
}

fn marks_into(canvas: &mut Canvas, candidate: &Candidate, mut room: usize) {
    for (mark, face) in &candidate.marks {
        if room < 2 {
            break;
        }
        canvas.push(" ", None);
        let width = cells(mark);
        if width >= room {
            canvas.push(&Shown::of(mark, room - 1, false).text, Some(*face));
            break;
        }
        canvas.push(mark, Some(*face));
        room -= width + 1;
    }
}

pub(crate) fn icon_into(canvas: &mut Canvas, candidate: &Candidate, faces: &Faces) {
    match candidate.icon {
        Some(icon) => canvas.push(&format!("{} ", icon.glyph), candidate.icon_face.or(faces.icon)),
        None => canvas.push(&" ".repeat(ICON_CELLS), None),
    }
}

fn marks_cells(candidate: &Candidate) -> usize {
    candidate.marks.iter().map(|(mark, _)| 1 + cells(mark)).sum()
}

fn name_cells(candidate: &Candidate, paths: bool) -> usize {
    let text = &*candidate.text;
    let shown = FileRow::of(candidate, text, paths).map_or_else(|| cells(text), |file| file.cells());
    shown + marks_cells(candidate)
}

/// Measure the entire feed so filtering and scrolling keep the icon and info columns fixed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Widest {
    pub(crate) name: usize,
    pub(crate) info: usize,
    pub(crate) icon: bool,
}

impl Widest {
    pub(crate) fn with(self, candidate: &Candidate, paths: bool) -> Widest {
        let icon = self.icon || candidate.icon.is_some();
        match (candidate.annotation.as_deref(), &candidate.fields) {
            (Some(info), fields) if (fields.is_none() || paths) && !info.trim().is_empty() => Widest {
                name: self.name.max(name_cells(candidate, paths)),
                info: self.info.max(cells(info.trim_end())),
                icon,
            },
            _ => Widest { icon, ..self },
        }
    }
}

fn has_icons(model: &Model<'_>, end: usize) -> bool {
    model.icons && (model.first..end).any(|k| model.rows.get(k).is_some_and(|c| c.icon.is_some()))
}

fn shown_fields(fields: &[Field]) -> impl Iterator<Item = &Field> {
    fields.iter().filter(|f| !f.is_empty())
}

fn fields_cells(placed: &[&Field], at: FieldAt) -> usize {
    let Some((last, before)) = placed.split_last() else {
        return 0;
    };
    let text = |f: &Field| match at {
        FieldAt::Column => f.column_cells() + cells(separator_after(f)),
        FieldAt::Right => cells(&f.text) + SEPARATOR.len(),
    };
    before.iter().map(|f| text(f)).sum::<usize>()
        + match at {
            FieldAt::Column => cells(&last.column_text()),
            FieldAt::Right => cells(&last.text),
        }
}

/// Reserve the whole key first, then the name, values and finally documentation.
fn fields_text_room(fields: &[Field], text: usize, width: usize) -> usize {
    let annotation = |cells: usize| if cells == 0 { 0 } else { cells + ANNOTATION_GAP };
    let placed = |at: FieldAt| -> Vec<&Field> {
        shown_fields(fields)
            .filter(|f| f.at() == at && !f.is_doc())
            .collect()
    };
    let room = width.saturating_sub(annotation(fields_cells(&placed(FieldAt::Right), FieldAt::Right)));
    let values = annotation(fields_cells(&placed(FieldAt::Column), FieldAt::Column));
    room.saturating_sub(values).max(text.min(room))
}

/// Cards put documentation after each row's value so a long value elsewhere
/// cannot crowd it out. Info rows align documentation in a shared column.
fn fields_into(canvas: &mut Canvas, fields: &[Field], at: AnnotationAt, width: usize, faces: &Faces) {
    let used = canvas.line_width();
    let (column, right) = match at {
        AnnotationAt::Column(column) => (column, String::new()),
        AnnotationAt::Right(column)
        | AnnotationAt::Directory(column)
        | AnnotationAt::Info { fields: column, .. } => {
            let keys: Vec<&str> = shown_fields(fields)
                .filter(|f| f.at() == FieldAt::Right)
                .map(|f| &*f.text)
                .collect();
            let keys = keys.join(SEPARATOR);
            let room = width.saturating_sub(used + ANNOTATION_GAP);
            let keys = if keys.is_empty() || room == 0 {
                String::new()
            } else {
                Shown::of(&keys, room, false).text
            };
            (column, keys)
        }
    };
    let end = match cells(&right) {
        0 => width,
        keys => width - keys - ANNOTATION_GAP,
    };
    let all_in_column = matches!(at, AnnotationAt::Column(_));
    let in_row: Vec<&Field> = shown_fields(fields)
        .filter(|f| all_in_column || f.at() == FieldAt::Column)
        .collect();
    let gap = match in_row.first() {
        Some(first) if first.is_doc() && !all_in_column => ANNOTATION_GAP,
        _ => column.saturating_sub(used).max(ANNOTATION_GAP),
    };
    let mut written = used;
    if used + gap < end && !in_row.is_empty() {
        canvas.push(&" ".repeat(gap), None);
        written = used + gap + fit_fields(canvas, &in_row, end - used - gap, at, faces);
    }
    if !right.is_empty() {
        canvas.push(&" ".repeat(width - written - cells(&right)), None);
        canvas.push(&right, faces.annotation);
    }
}

fn fit_fields(canvas: &mut Canvas, fields: &[&Field], room: usize, at: AnnotationAt, faces: &Faces) -> usize {
    let mut used = 0;
    // Defer padding to avoid trailing blanks.
    let mut blanks = 0;
    for (k, field) in fields.iter().enumerate() {
        if used + blanks >= room {
            break;
        }
        let left = room - used - blanks;
        let text = field.column_text();
        let directory = matches!(at, AnnotationAt::Directory(_));
        let prose = if directory {
            faces.prose_path.as_ref().zip(faces.path)
        } else {
            faces.prose_doc.as_ref().zip(faces.doc).filter(|_| field.is_doc())
        };
        let (piece, face) = match prose {
            Some((prose, _)) if field.is_doc() => (
                cut_words_by(&unmarked(&text), left * PROSE_UNITS, |s| prose.units(s)),
                faces.doc,
            ),
            None if field.is_doc() => (cut_words(&unmarked(&text), left), faces.doc),
            _ if directory => (Shown::of(&text, left, false).text, faces.path),
            _ => (Shown::of(&text, left, false).text, faces.annotation),
        };
        let piece = piece.trim_end();
        if piece.is_empty() && prose.is_some() && field.is_doc() {
            // Prose whose `…` alone is wider than the room left.
            break;
        }
        canvas.push(&" ".repeat(blanks), None);
        let start = canvas.text().len();
        canvas.push(piece, face);
        let taken = match prose {
            Some((prose, face)) => {
                let span = prose.span((start..canvas.text().len(), piece), face);
                let taken = span.cells;
                canvas.prose(span);
                taken
            }
            None => cells(piece),
        };
        used += blanks + taken;
        let padded =
            !matches!(at, AnnotationAt::Right(_)) || fields.get(k + 1).is_some_and(|next| !next.is_doc());
        let pad = if padded {
            field.column_cells().saturating_sub(taken)
        } else {
            0
        };
        blanks = pad + cells(separator_after(field));
    }
    used
}

/// An alias can have two documentation fields, one naming the target and one describing it.
pub(crate) fn doc_text(candidate: &Candidate) -> Option<String> {
    let docs: Vec<Cow<'_, str>> = shown_fields(candidate.fields.as_deref()?)
        .filter(|f| f.is_doc())
        .map(|f| unmarked(&f.text))
        .collect();
    (!docs.is_empty()).then(|| docs.join(SEPARATOR))
}

fn unmarked(doc: &str) -> Cow<'_, str> {
    if !doc.contains('`') {
        return Cow::Borrowed(doc);
    }
    let mut out = String::with_capacity(doc.len());
    let mut rest = doc;
    while let Some(open) = rest.find('`') {
        let ticks = backticks(&rest[open..]);
        let body = &rest[open + ticks..];
        // A span ends at the next run of as many backticks; a run no other closes is text.
        let Some(end) = closing_run(body, ticks) else {
            out.push_str(&rest[..open + ticks]);
            rest = body;
            continue;
        };
        out.push_str(&rest[..open]);
        let code = &body[..end];
        // One blank inside each end goes, so a span can start or end with a backtick (`` `a ``).
        let code = match code.strip_prefix(' ').and_then(|c| c.strip_suffix(' ')) {
            Some(inner) if !inner.trim().is_empty() => inner,
            _ => code,
        };
        out.push_str(code);
        rest = &body[end + ticks..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn backticks(text: &str) -> usize {
    text.len() - text.trim_start_matches('`').len()
}

fn closing_run(text: &str, ticks: usize) -> Option<usize> {
    let mut at = 0;
    while let Some(found) = text[at..].find('`') {
        let start = at + found;
        let run = backticks(&text[start..]);
        if run == ticks {
            return Some(start);
        }
        at = start + run;
    }
    None
}

pub(crate) fn cut_words(text: &str, room: usize) -> String {
    cut_at_word(text, room).0
}

/// In a variable-pitch font even the ellipsis can exceed one cell. Omit it if it won't fit.
pub(crate) fn cut_words_by(text: &str, room: usize, measure: impl Fn(&str) -> usize) -> String {
    let shown = Shown::of(text, cells(text), false).text;
    if measure(&shown) <= room {
        return shown;
    }
    let ellipsis = measure("…");
    let fits = |end: usize| measure(&shown[..end]) + ellipsis <= room;
    let at_words = shown
        .match_indices(' ')
        .map(|(k, _)| shown[..k].trim_end().len())
        .filter(|&end| end > 0)
        .take_while(|&end| fits(end))
        .last();
    let end = at_words.unwrap_or_else(|| {
        shown
            .char_indices()
            .map(|(k, _)| k)
            .skip(1)
            .take_while(|&k| fits(k))
            .last()
            .unwrap_or(0)
    });
    if end == 0 && ellipsis > room {
        return String::new();
    }
    format!("{}…", &shown[..end])
}

/// Return the source byte count. Replacing a line feed with `↲` changes the display length.
fn cut_at_word(text: &str, room: usize) -> (String, usize) {
    if room == 0 {
        return (String::new(), 0);
    }
    let shown = Shown::of(text, room, false);
    if shown.kept == text.len() {
        return (shown.text, text.len());
    }
    let fits = &text[..shown.kept];
    let words = if text[shown.kept..].starts_with(' ') {
        fits
    } else {
        fits.rfind(' ').map_or(fits, |blank| &fits[..blank])
    };
    let words = words.trim_end();
    (format!("{}…", Shown::of(words, room, false).text), words.len())
}

pub(crate) fn whole_words(text: &str, room: usize) -> Option<String> {
    let (shown, kept) = cut_at_word(text, room);
    let whole = kept == text.len() || kept > 0 && text[kept..].starts_with(char::is_whitespace);
    whole.then_some(shown)
}

pub(crate) fn cells(text: &str) -> usize {
    text.chars().map(cell_width).sum()
}

fn path_cells(text: &str) -> usize {
    text.chars().map(listing_char).map(cell_width).sum()
}

/// A line feed occupies one cell because rows display it as `↲`.
pub(crate) fn cell_width(c: char) -> usize {
    if c == '\n' { 1 } else { c.width().unwrap_or(0) }
}

/// Leave room for the current candidate and its group heading when a list has a footer.
pub(crate) fn candidate_height(height: usize, notes: usize, has_rows: bool) -> usize {
    height - notes.min(height.saturating_sub(if has_rows { 2 } else { 0 }))
}

pub(crate) fn rows_into(
    canvas: &mut Canvas,
    model: &Model<'_>,
    (width, height): (usize, usize),
    faces: &Faces,
    align: Align,
) {
    let rows = candidate_height(height, model.footer.len(), !model.rows.is_empty());
    let foot = height - rows;
    rows_body(canvas, model, (width, rows), faces, align);
    for (index, line) in model.footer.iter().take(foot).enumerate() {
        if index > 0 || !model.rows.is_empty() {
            canvas.newline();
        }
        note_into(canvas, line, width, 1, faces.dimmed);
    }
}

fn rows_body(
    canvas: &mut Canvas,
    model: &Model<'_>,
    (width, height): (usize, usize),
    faces: &Faces,
    align: Align,
) {
    let rows = &model.rows;
    if rows.is_empty() {
        if let Some(note) = rows.note().filter(|note| !note.is_empty()) {
            note_into(canvas, note, width, height, rows.note_face(faces));
        }
        return;
    }
    let end = visible_end(model, height);
    let all = rows.widest();
    let icons = match align {
        Align::Info => model.icons && all.icon,
        Align::Column | Align::Right => has_icons(model, end),
    };
    let annotation = model.annotate.then(|| {
        let lead = if icons { ICON_CELLS } else { 0 };
        let widest = (model.first..end)
            .filter_map(|k| rows.get(k))
            .map(|c| cells(row_text(c, model.strip_groups)))
            .max()
            .unwrap_or(0)
            + lead;
        let fields = (widest + ANNOTATION_GAP).min(width / 2);
        if model.category == &crate::source::Category::Directory && !matches!(align, Align::Column) {
            return AnnotationAt::Directory(info_column(lead + all.name, all.info, width));
        }
        match align {
            Align::Column => AnnotationAt::Column(annotation_column(std::iter::once(widest), width)),
            Align::Right => AnnotationAt::Right(fields),
            Align::Info => AnnotationAt::Info {
                info: info_column(lead + all.name, all.info, width),
                fields,
            },
        }
    });
    let layout = RowLayout {
        width,
        annotation,
        path: matches!(
            model.category,
            crate::source::Category::File | crate::source::Category::Directory
        ),
        icons,
        // The square picker leaves the directory before the file name.
        places: align != Align::Column,
        lines: model.strip_groups,
    };
    let mut spans: Vec<Highlight> = Vec::new();
    for k in model.first..end {
        let Some((id, candidate)) = rows.entry(k) else {
            break;
        };
        if rows.title_before(k, model.first)
            && let Some(group) = candidate.group.as_deref()
        {
            if model.group_paths {
                path_title(canvas, group, width, faces);
            } else {
                group_title(canvas, group, width, faces);
            }
            canvas.newline();
        }
        if Some(k) == model.selected {
            canvas.mark_current();
        }
        if !rows.is_dimmed() {
            canvas.row_menu(id, candidate.menu);
        }
        let text = row_text(candidate, model.strip_groups);
        if rows.is_dimmed() {
            dimmed_row(canvas, (candidate, text), faces, layout);
        } else {
            candidate_row(canvas, (candidate, text), rows, faces, &mut spans, layout);
        }
        if k + 1 < end {
            canvas.newline();
        }
    }
}

fn dimmed_row(canvas: &mut Canvas, (candidate, text): (&Candidate, &str), faces: &Faces, layout: RowLayout) {
    let mut width = layout.width;
    if layout.icons {
        icon_into(canvas, candidate, faces);
        width = width.saturating_sub(ICON_CELLS);
    }
    let file = layout
        .places
        .then(|| FileRow::of(candidate, text, layout.path))
        .flatten();
    let Some(file) = file else {
        let shown = if layout.path {
            Shown::file(text, width)
        } else {
            Shown::of(text, width, false)
        };
        canvas.push(&shown.text, faces.dimmed);
        return;
    };
    let start = canvas.text().len();
    file.write(
        canvas,
        name_and_marks(width, file.cells(), marks_cells(candidate)),
        &[],
        faces,
    );
    if let Some(dimmed) = faces.dimmed {
        canvas.overlay(start..canvas.text().len(), dimmed);
    }
}

fn note_into(canvas: &mut Canvas, note: &str, width: usize, height: usize, face: Option<FaceId>) {
    let mut rest = note;
    for row in 1..=height {
        let end = if row < height {
            row_end(rest, width)
        } else {
            rest.len()
        };
        let (text, next) = rest.split_at(end);
        canvas.push(&Shown::of(text, width, true).text, face);
        rest = next;
        if rest.is_empty() {
            return;
        }
        canvas.newline();
    }
}

/// Consume at least one character so wrapping advances even when the first glyph is too wide.
fn row_end(text: &str, width: usize) -> usize {
    let mut cells = 0;
    for (at, c) in text.char_indices() {
        cells += match c {
            '\n' | '\t' => 1,
            c => c.width().unwrap_or(0),
        };
        if cells > width && at > 0 {
            return at;
        }
    }
    text.len()
}

/// Strip `GROUP:` only for display. Filtering and export need the full text.
pub(crate) fn row_text(candidate: &Candidate, strip: bool) -> &str {
    candidate
        .group
        .as_deref()
        .filter(|_| strip)
        .and_then(|group| candidate.text.strip_prefix(group)?.strip_prefix(':'))
        .unwrap_or(&candidate.text)
}

pub(crate) fn visible_end(model: &Model<'_>, height: usize) -> usize {
    model.first + fitting(&model.rows, model.first, height)
}

pub(crate) fn annotation_column(widths: impl Iterator<Item = usize>, width: usize) -> usize {
    let widest = widths.max().unwrap_or(0);
    let column = (widest + 2).div_ceil(10) * 10;
    column.max(20).min(width / 2)
}

/// Keep the info whole unless that would leave less than a third of the row for names.
pub(crate) fn info_column(name: usize, info: usize, width: usize) -> usize {
    let room = (width / 3).max(width.saturating_sub(ANNOTATION_GAP + info));
    name.min(INFO_COLUMN - ANNOTATION_GAP).min(room) + ANNOTATION_GAP
}

/// The separator face draws the rule across the blanks on either side of the title.
pub(crate) fn group_title(canvas: &mut Canvas, title: &str, width: usize, faces: &Faces) {
    let Some(separator) = faces.group_separator else {
        canvas.push(&Shown::of(title, width, true).text, faces.group_title);
        return;
    };
    let lead = "    ";
    let title = Shown::of(title, width.saturating_sub(lead.len() + 2), true);
    canvas.push(lead, Some(separator));
    canvas.push(&title.text, faces.group_title);
    canvas.push(" ", Some(separator));
    let used = canvas.line_width();
    let rule = width.saturating_sub(used);
    canvas.push(&" ".repeat(rule), Some(separator));
}

pub(crate) fn path_title(canvas: &mut Canvas, path: &str, width: usize, faces: &Faces) {
    let (lead, rim) = match faces.group_separator {
        Some(_) => ("    ", 2),
        None => ("", 0),
    };
    canvas.push(lead, faces.group_separator);
    FileRow::title(path).write(canvas, (width.saturating_sub(lead.len() + rim), 0), &[], faces);
    if let Some(separator) = faces.group_separator {
        canvas.push(" ", Some(separator));
        let rule = width.saturating_sub(canvas.line_width());
        canvas.push(&" ".repeat(rule), Some(separator));
    }
}

/// With no candidate selected, `*` means the input can be submitted and `!` means it cannot.
pub(crate) fn count(selected: Option<usize>, total: usize, input_ok: bool) -> String {
    let index = match selected {
        Some(k) => (k + 1).to_string(),
        None if input_ok => "*".to_owned(),
        None => "!".to_owned(),
    };
    format!("{:<6} ", format!("{index}/{total}"))
}

/// Create parent faces before the theme loads so inherited face IDs stay valid.
pub(crate) fn install_faces(reg: &mut Registrar<'_>) {
    let inherit = |reg: &mut Registrar<'_>, name: &str| -> SmallVec<[FaceId; 2]> {
        smallvec::smallvec![ned_core::face::ensure_face(reg.editor(), name)]
    };
    let border = FaceSpec {
        inherit: inherit(reg, "shadow"),
        ..FaceSpec::default()
    };
    reg.face(PICKER_BORDER_FACE, border);
    let line = FaceSpec {
        inherit: inherit(reg, "highlight"),
        extend: Some(true),
        ..FaceSpec::default()
    };
    reg.face(PREVIEW_LINE_FACE, line);
    let matches = FaceSpec {
        inherit: inherit(reg, "lazy-highlight"),
        ..FaceSpec::default()
    };
    reg.face(PREVIEW_MATCH_FACE, matches);
    let prompt = FaceSpec {
        fg: Some(ColorRef::Palette("fg".into())),
        ..FaceSpec::default()
    };
    reg.face(PICKER_PROMPT_FACE, prompt);
    let icon = FaceSpec {
        fg: Some(ColorRef::Palette("fg-muted".into())),
        ..FaceSpec::default()
    };
    reg.face(ICON_FACE, icon);
    let path = FaceSpec {
        fg: Some(ColorRef::Palette("fg-muted".into())),
        height: Some(Height::Relative(90)),
        inherit: inherit(reg, ned_core::face::VARIABLE_PITCH_FACE),
        ..FaceSpec::default()
    };
    reg.face(PATH_FACE, path);
    let doc = FaceSpec {
        inherit: inherit(reg, PATH_FACE),
        ..FaceSpec::default()
    };
    reg.face(DOC_FACE, doc);
    for (name, parent) in [
        (SEARCH_RUNNING_FACE, "warning"),
        (SEARCH_FAILED_FACE, "error"),
        (PROMPT_COUNT_RUNNING_FACE, SEARCH_RUNNING_FACE),
        (PROMPT_COUNT_FAILED_FACE, SEARCH_FAILED_FACE),
    ] {
        let spec = FaceSpec {
            inherit: inherit(reg, parent),
            ..FaceSpec::default()
        };
        reg.face(name, spec);
    }
    let count = FaceSpec {
        inherit: inherit(reg, super::style::PLACEHOLDER_FACE),
        ..FaceSpec::default()
    };
    reg.face(PROMPT_COUNT_FACE, count);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_feed_in_documentation_is_shown_and_never_cut_past_the_end() {
        assert_eq!(cut_words("a\n", 10), "a↲");
        assert_eq!(Shown::of("a\n界", 3, false).kept, 2);
        assert_eq!(Shown::of("a\nb", 2, false).text, "a…");
        assert_eq!(whole_words("a\nb", 10).as_deref(), Some("a↲b"));
        assert_eq!(
            whole_words("one\ntwo three four", 12).as_deref(),
            Some("one↲two…")
        );
        assert_eq!(cut_words("one\ntwo three four", 12), "one↲two…");
        assert_eq!(whole_words("Supercalifragilistic", 8), None);
    }

    #[test]
    fn paths_cut_from_their_start_keep_their_last_components_and_highlights() {
        let path = "/home/me/repos/src";
        assert_eq!(Shown::middle("/", 0).text, "");
        assert_eq!(Shown::tail(path, 18).text, path, "whole when it fits");
        let cut = Shown::tail(path, 10);
        assert_eq!(cut.text, "…repos/src");
        assert_eq!(cut.range(&(15..18)), Some(9..12), "`src` after the 3-byte …");
        assert_eq!(
            cut.range(&(6..13)),
            Some(3..7),
            "the part of `me/repos` that shows"
        );
        assert_eq!(cut.range(&(0..5)), None, "cut away");
        assert_eq!(Shown::tail("a\nbc", 2).text, "…c");
    }
}
