// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Copy-mode selections live on grid cells. The window's `SelectionSet` projects them onto text.
//! Ends on an unread row can share one position until the row is read. A write to the set
//! in the meantime replaces those hidden ends.

use std::collections::HashMap;
use std::ops::Range;

use ned_base::{Pos, Version};
use ned_core::term::CopyMotion;
use ned_text::{Goal, RegionState, SelSnapshot, Selection, SelectionSet, Text};
use ned_vt::{Backend, GridRefId, RowFacts, ScreenPoint, Scrollbar, TerminalBackend};
use smallvec::{SmallVec, smallvec};

use crate::carry::{Anchored, Named, Shown};
use crate::text::{self, COLUMNS, clamp_row};

/// `shown` can be approximate. The tracked cell determines which text stays selected.
#[derive(Clone, Copy, Debug)]
struct Pin {
    /// `None` when the engine could not track it: the next projection tries again from `shown`.
    id: Option<GridRefId>,
    past: bool,
    /// Include the line break only if the selection explicitly reached past it.
    line_break: bool,
    shown: Shown,
}

impl Pin {
    fn new(vt: &mut Backend, at: Named, shown: Pos) -> Pin {
        Pin {
            id: vt.track(at.cell).ok(),
            past: at.past,
            line_break: at.line_break,
            shown: Shown {
                pos: shown,
                ..Shown::default()
            },
        }
    }

    fn unplaced(vt: &mut Backend, at: Named, shown: Pos) -> Pin {
        let mut pin = Pin::new(vt, at, shown);
        pin.shown.approx = true;
        pin
    }

    fn untrack(self, vt: &mut Backend) {
        if let Some(id) = self.id {
            vt.untrack(id);
        }
    }

    fn move_to(&mut self, vt: &mut Backend, at: Named) {
        self.untrack(vt);
        *self = Pin::unplaced(vt, at, self.shown.pos);
    }

    /// A pruned pin falls back to the first cell. Only an untracked pin returns `None`.
    fn cell(&self, vt: &Backend) -> Option<Named> {
        let cell = vt.resolve(self.id?);
        Some(match cell {
            Some(cell) => Named {
                cell,
                past: self.past,
                line_break: self.line_break,
            },
            None => Named::at(ScreenPoint::default()),
        })
    }

    fn cell_or_first(&mut self, vt: &mut Backend) -> Option<Named> {
        let at = self.cell(vt)?;
        if self.id.is_some_and(|id| vt.resolve(id).is_none()) {
            let pin = Pin::unplaced(vt, at, self.shown.pos);
            std::mem::replace(self, pin).untrack(vt);
        }
        Some(at)
    }

    /// Keep the mapped position if it still names the pinned cell.
    fn place(&mut self, vt: &mut Backend, text: &Text, anchor: &Anchored<'_>, mapped: Option<Pos>) {
        let Some(at) = self.cell(vt) else {
            self.shown.pos = mapped.unwrap_or(self.shown.pos).min(text.len());
            if let Some(at) = anchor.cell_now(text, self.shown.pos) {
                *self = Pin::new(vt, at, self.shown.pos);
            }
            return;
        };
        let own = mapped.filter(|_| !self.shown.approx);
        self.shown = match own.filter(|pos| anchor.cell_now(text, *pos) == Some(at)) {
            Some(pos) => Shown {
                pos,
                ..Shown::default()
            },
            None => anchor.pos_of(text, at),
        };
    }

    fn on_wrapped_blanks(&self, vt: &Backend) -> bool {
        let wraps = |at: Named| {
            let mut facts: Vec<RowFacts> = Vec::new();
            let read = vt.read_row_facts(at.cell.row..at.cell.row.saturating_add(1), &mut facts);
            read.is_ok() && facts.first().is_some_and(|row| row.soft_wrapped)
        };
        self.shown.blanks > 0 && self.cell(vt).is_some_and(wraps)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrackedRegions {
    /// (mark, head) per region.
    ends: Vec<(Option<GridRefId>, Option<GridRefId>)>,
    primary: usize,
    active: bool,
    rect: bool,
}

#[derive(Clone, Copy, Debug)]
struct End {
    head: Pin,
    mark: Option<Pin>,
    goal: Option<Goal>,
}

impl End {
    fn at_column(&mut self, vt: &Backend, from: Named, row: u32) -> Named {
        let column = if from.line_break {
            0
        } else {
            u32::from(from.drawn().col)
        };
        let col = match self.goal.get_or_insert(Goal::Column(column)) {
            Goal::Column(c) | Goal::Visual { x_cells: c } | Goal::Side { column: c, .. } => {
                u16::try_from(*c).unwrap_or(u16::MAX)
            }
            Goal::Eol => u16::MAX,
        };
        on_row(vt, row, col)
    }

    fn untrack(self, vt: &mut Backend) {
        self.head.untrack(vt);
        if let Some(mark) = self.mark {
            mark.untrack(vt);
        }
    }

    fn pins(&self) -> impl Iterator<Item = &Pin> {
        std::iter::once(&self.head).chain(&self.mark)
    }

    fn ids(&self) -> (Option<GridRefId>, Option<GridRefId>) {
        (self.head.id, self.mark.and_then(|m| m.id))
    }

    fn region(&self) -> Option<(Shown, Shown)> {
        Some((self.mark?.shown, self.head.shown))
    }
}

#[derive(Clone, Debug, Default)]
struct Entry {
    /// Indices sharing one position, primary first.
    ends: SmallVec<[usize; 2]>,
    head: Pos,
}

#[derive(Debug, Default)]
pub(crate) struct Model {
    ends: Vec<End>,
    primary: usize,
    region: RegionState,
    rect: bool,
    entries: Vec<Entry>,
    /// A change in generation or version signals a write to the set.
    synced: Option<(u64, u64)>,
    len: usize,
    version: Version,
    /// The primary end is where entering copy mode or following put it.
    by_entry: bool,
    /// The primary head was pinned to another cell since the view last showed it.
    moved: bool,
}

/// A click on the second half of a wide character lands after it.
pub(crate) fn on_row_text(vt: &Backend, at: Named) -> Option<Named> {
    let row = text::row_text(vt, at.cell.row)?;
    let col = |pos| row.to_line_col(pos, COLUMNS).1;
    let pos = row.from_line_col(0, u32::from(at.drawn().col), COLUMNS);
    Some(Named::in_row(at.cell.row, col(pos), col(row.len())))
}

/// Resolve a column on the destination row even when its text is still a placeholder.
fn on_row(vt: &Backend, row: u32, col: u16) -> Named {
    let start = Named::at(ScreenPoint { row, col: 0 });
    if col == 0 {
        return start;
    }
    on_row_text(vt, Named::at(ScreenPoint { row, col })).unwrap_or(start)
}

fn boundary(vt: &Backend, last: u32, end: bool) -> Named {
    if !end {
        return Named::at(ScreenPoint::default());
    }
    let mut at = on_row(vt, last, u16::MAX);
    // A quiet restored console has more blank rows below the last reachable one.
    at.line_break = u64::from(last) + 1 == vt.scrollbar().total;
    at
}

pub(crate) fn state_of(set: &SelectionSet) -> (u64, u64) {
    (set.generation(), set.version())
}

impl Model {
    /// Treat the old selection as synced so it cannot override the program's cursor on entry.
    pub(crate) fn at_cursor(vt: &mut Backend, state: Option<(u64, u64)>, version: Version) -> Model {
        let mut model = Model {
            synced: state,
            version,
            ..Model::default()
        };
        model.follow(vt);
        model
    }

    pub(crate) fn written(&self, state: (u64, u64)) -> bool {
        self.synced != Some(state)
    }

    pub(crate) fn version(&self) -> Version {
        self.version
    }

    pub(crate) fn region_active(&self) -> bool {
        self.region.is_active()
    }

    pub(crate) fn take_moved(&mut self) -> bool {
        std::mem::take(&mut self.moved)
    }

    pub(crate) fn head(&self, vt: &Backend) -> Option<ScreenPoint> {
        Some(self.ends.get(self.primary)?.head.cell(vt)?.cell)
    }

    /// The position past the last newline stays on its pinned row even if
    /// subsequent output gives that text position a new row of its own.
    pub(crate) fn cursor(&self, vt: &Backend) -> Option<ScreenPoint> {
        let at = self.ends.get(self.primary)?.head.cell(vt)?;
        let mut head = at.drawn();
        head.col = if at.line_break {
            0
        } else {
            head.col.min(vt.size().cols.saturating_sub(1))
        };
        Some(head)
    }

    pub(crate) fn unread_heads(&self) -> bool {
        self.ends.iter().any(|end| end.head.shown.approx)
    }

    /// Text commands and restored selections can also point into the blank
    /// screen below a saved history. Its last reachable row is blank.
    pub(crate) fn limit_to(&mut self, vt: &mut Backend, last: u32) {
        for end in &mut self.ends {
            for pin in std::iter::once(&mut end.head).chain(&mut end.mark) {
                if pin.cell(vt).is_some_and(|at| at.cell.row > last) {
                    pin.move_to(vt, Named::at(ScreenPoint { row: last, col: 0 }));
                }
            }
        }
    }

    /// Return the requested viewport top and whether the primary motion completed.
    /// A page scroll moves only the primary head and keeps its mark, including at EOF.
    pub(crate) fn motion(
        &mut self,
        vt: &mut Backend,
        bar: &Scrollbar,
        tail: u64,
        motion: CopyMotion,
    ) -> (Option<u32>, bool) {
        let height = clamp_row(bar.len).max(1);
        let last = clamp_row(tail + bar.len.saturating_sub(1));
        let mut top = None;
        let mut full = true;
        for (i, end) in self.ends.iter_mut().enumerate() {
            let primary = i == self.primary;
            let Some(from) = end.head.cell(vt) else { continue };
            let row = from.cell.row;
            let to = match motion {
                CopyMotion::Page { .. } | CopyMotion::Scroll(_) | CopyMotion::Recenter(_) if !primary => {
                    continue;
                }
                CopyMotion::Recenter(at) => {
                    top = Some(row.saturating_sub(at.rows_above(height, 0)));
                    break;
                }
                CopyMotion::Page { rows, .. } | CopyMotion::Scroll(rows) => {
                    let first = bar.offset.saturating_add_signed(rows).min(tail);
                    top = Some(clamp_row(first));
                    if first == bar.offset {
                        if !matches!(motion, CopyMotion::Page { counted: false, .. }) {
                            break;
                        }
                        let edge = boundary(vt, last, rows > 0);
                        full = edge != from;
                        edge
                    } else {
                        let target =
                            row.clamp(clamp_row(first), clamp_row(first + bar.len.saturating_sub(1)));
                        if target == row {
                            break;
                        }
                        if matches!(motion, CopyMotion::Scroll(_)) {
                            end.at_column(vt, from, target)
                        } else {
                            Named::at(ScreenPoint { row: target, col: 0 })
                        }
                    }
                }
                CopyMotion::HalfPage { down } => {
                    let half = (height / 2).max(1);
                    let target = if down {
                        row.saturating_add(half)
                    } else {
                        row.saturating_sub(half)
                    };
                    if primary {
                        top = Some(target.min(last).saturating_sub(height / 2));
                    }
                    if target > last {
                        boundary(vt, last, true)
                    } else {
                        Named::at(ScreenPoint { row: target, col: 0 })
                    }
                }
                CopyMotion::Vertical(0) => break,
                CopyMotion::Vertical(n) => {
                    let target = row.checked_add_signed(n).filter(|&r| r <= last);
                    if let Some(target) = target {
                        end.at_column(vt, from, target)
                    } else {
                        if primary {
                            full = false;
                        }
                        boundary(vt, last, n > 0)
                    }
                }
                CopyMotion::Boundary { end } => boundary(vt, last, end),
            };
            if to != from {
                end.head.move_to(vt, to);
                if primary {
                    self.by_entry = false;
                    self.moved = true;
                }
            }
        }
        (top, full)
    }

    pub(crate) fn head_pin(&self) -> Option<(GridRefId, bool)> {
        let pin = self.ends.get(self.primary)?.head;
        Some((pin.id?, pin.line_break))
    }

    pub(crate) fn at_shell_cursor(&self) -> bool {
        self.by_entry && !self.region_active()
    }

    /// Point and the active mark, even when a shorter draft puts both at one text position.
    pub(crate) fn primary_cells(&self, vt: &Backend) -> Option<(ScreenPoint, Option<ScreenPoint>)> {
        let end = self.ends.get(self.primary)?;
        let head = end.head.cell(vt)?.drawn();
        let mark = match end.mark {
            Some(mark) if self.region_active() => Some(mark.cell(vt)?.drawn()),
            _ => None,
        };
        Some((head, mark))
    }

    pub(crate) fn cells(&self, vt: &Backend) -> (usize, Vec<(ScreenPoint, Option<ScreenPoint>)>) {
        let cell = |pin: &Pin| pin.cell(vt).map(Named::drawn);
        let cells = self
            .ends
            .iter()
            .map(|end| {
                let head = cell(&end.head).unwrap_or_default();
                (head, end.mark.as_ref().and_then(cell))
            })
            .collect();
        (self.primary, cells)
    }

    pub(crate) fn rect(&self) -> bool {
        self.rect
    }

    /// Text positions cannot distinguish the trimmed blanks before a soft wrap.
    /// Rectangles use the ends of the lines even when the grid has trailing blanks.
    pub(crate) fn on_wrapped_blanks(&self, vt: &Backend) -> bool {
        let marked = self.ends.iter().filter(|end| end.mark.is_some());
        self.region.is_active()
            && !self.rect
            && marked.flat_map(End::pins).any(|pin| pin.on_wrapped_blanks(vt))
    }

    pub(crate) fn primary_region(&self) -> Option<(Shown, Shown)> {
        self.ends.get(self.primary)?.region()
    }

    pub(crate) fn shown_regions(&self) -> Vec<(Shown, Shown)> {
        let at = |end: &Shown| (end.pos, end.blanks);
        let mut out: Vec<_> = self
            .ends
            .iter()
            .filter_map(End::region)
            .map(|(mark, head)| {
                if at(&mark) < at(&head) {
                    (mark, head)
                } else {
                    (head, mark)
                }
            })
            .collect();
        out.sort_by_key(|(from, _)| at(from));
        out
    }

    /// With `shared`, only return rows whose ends share a selection entry.
    pub(crate) fn unread_rows(&self, vt: &Backend, shared: bool) -> Vec<u32> {
        let rows = |end: &End| {
            let pins = end.pins().filter(|pin| pin.shown.approx);
            pins.filter_map(|pin| Some(pin.cell(vt)?.cell.row))
                .collect::<SmallVec<[u32; 2]>>()
        };
        let mut out: Vec<u32> = if shared {
            let crowded = self.entries.iter().filter(|e| e.ends.len() > 1);
            crowded
                .flat_map(|e| &e.ends)
                .filter_map(|&i| self.ends.get(i))
                .flat_map(rows)
                .collect()
        } else {
            self.ends.iter().flat_map(rows).collect()
        };
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Repinning a pruned cell changes the region IDs even without a selection write.
    pub(crate) fn regions(&mut self, vt: &mut Backend) -> (TrackedRegions, Option<Range<u32>>) {
        let mut ends = Vec::new();
        let mut rows: Option<Range<u32>> = None;
        for end in &mut self.ends {
            let Some(mark) = &mut end.mark else {
                continue;
            };
            let (from, to) = (mark.cell_or_first(vt), end.head.cell_or_first(vt));
            ends.push((mark.id, end.head.id));
            for row in [from, to].into_iter().flatten().map(|at| at.cell.row) {
                let after = row.saturating_add(1);
                rows = Some(rows.map_or(row..after, |r| r.start.min(row)..r.end.max(after)));
            }
        }
        (
            TrackedRegions {
                ends,
                primary: self.primary,
                active: self.region_active(),
                rect: self.rect,
            },
            rows,
        )
    }

    pub(crate) fn regions_exact(&self) -> bool {
        let marked = self.ends.iter().filter(|end| end.mark.is_some());
        marked.flat_map(End::pins).all(|pin| !pin.shown.approx)
    }

    pub(crate) fn untrack(&mut self, vt: &mut Backend) {
        for end in self.ends.drain(..) {
            end.untrack(vt);
        }
    }

    pub(crate) fn follow(&mut self, vt: &mut Backend) {
        // After the row's text the cursor is on a blank, which a narrower grid may have no cell for.
        let cursor = Named::at(vt.cursor());
        let at = on_row_text(vt, cursor).unwrap_or(cursor);
        self.by_entry = true;
        let Some(end) = self.ends.get_mut(self.primary) else {
            let head = Pin::unplaced(vt, at, 0);
            self.ends = vec![End {
                head,
                mark: None,
                goal: None,
            }];
            self.primary = 0;
            self.moved = true;
            return;
        };
        end.goal = None;
        if end.head.cell(vt) == Some(at) {
            return;
        }
        end.head.move_to(vt, at);
        self.moved = true;
    }

    pub(crate) fn select(&mut self, vt: &mut Backend, head: Named, mark: Option<Named>) {
        self.untrack(vt);
        self.ends = vec![End {
            head: Pin::unplaced(vt, head, 0),
            mark: mark.map(|mark| Pin::unplaced(vt, mark, 0)),
            goal: None,
        }];
        self.primary = 0;
        self.region = match mark {
            Some(_) => RegionState::Active,
            None => RegionState::Inactive,
        };
        self.rect = false;
        self.by_entry = false;
        self.moved = true;
    }

    /// Return whether to reconsider following the program's cursor.
    /// Without an anchor the rows are gone. Honour dismissals but discard regions
    /// whose new positions cannot be pinned.
    pub(crate) fn adopt(
        &mut self,
        vt: &mut Backend,
        text: &Text,
        anchor: Option<&Anchored<'_>>,
        set: &SelSnapshot,
        state: (u64, u64),
    ) -> bool {
        let shape = |m: &Model| (m.region, m.rect, m.len);
        let primary = |m: &Model| m.ends.get(m.primary).map(End::ids);
        let (old_shape, old_primary) = (shape(self), primary(self));
        self.region = set.region;
        match anchor {
            Some(anchor) => self.adopt_ends(vt, text, anchor, set),
            None => {
                let kept = self.shows_regions_of(set);
                self.drop_ends(vt, set);
                if !kept {
                    self.drop_regions(vt);
                }
            }
        }
        self.rect = set.rect;
        self.len = set.sels.len();
        self.synced = Some(state);
        let new_primary = primary(self);
        let moved = new_primary.map(|(head, _)| head) != old_primary.map(|(head, _)| head);
        self.moved |= moved;
        if moved || self.region.is_active() {
            self.by_entry = false;
        }
        !self.by_entry && (new_primary != old_primary || shape(self) != old_shape)
    }

    /// Keep pins for unchanged positions, which may only approximate their cells.
    fn adopt_ends(&mut self, vt: &mut Backend, text: &Text, anchor: &Anchored<'_>, set: &SelSnapshot) {
        let mut old: Vec<Option<End>> = self.ends.drain(..).map(Some).collect();
        let entries = std::mem::take(&mut self.entries);
        let by_head: HashMap<Pos, usize> = entries.iter().enumerate().map(|(i, e)| (e.head, i)).collect();
        let mut taken = vec![false; entries.len()];
        let mut sources: Vec<Option<usize>> = Vec::with_capacity(set.sels.len());
        for s in set.sels.iter() {
            let source = by_head.get(&s.head).copied();
            if let Some(i) = source {
                taken[i] = true;
            }
            sources.push(source);
        }
        if entries.len() == set.sels.len() {
            for (i, source) in sources.iter_mut().enumerate() {
                if source.is_none() && !std::mem::replace(&mut taken[i], true) {
                    *source = Some(i);
                }
            }
        }
        for (i, (s, source)) in set.sels.iter().zip(sources).enumerate() {
            // The writer only saw the first end at this position.
            let was = source
                .and_then(|e| entries[e].ends.first())
                .and_then(|&end| old[end].take());
            let head = pinned(vt, text, anchor, was.map(|e| e.head), s.head);
            let mark = match (s.mark, was.and_then(|e| e.mark)) {
                (Some(pos), was) => Some(pinned(vt, text, anchor, was, pos)),
                (None, was) => {
                    if let Some(was) = was {
                        was.untrack(vt);
                    }
                    None
                }
            };
            self.ends.push(End {
                head,
                mark,
                goal: s.goal,
            });
            self.entries.push(Entry {
                ends: smallvec![i],
                head: s.head,
            });
        }
        for end in old.into_iter().flatten() {
            end.untrack(vt);
        }
        self.primary = set.primary;
    }

    fn shows_regions_of(&self, set: &SelSnapshot) -> bool {
        let mut shown: Vec<_> = self.ends.iter().filter_map(End::region).collect();
        shown.sort_by_key(|(mark, head)| (head.pos, mark.pos));
        let mut written: Vec<_> = set.sels.iter().filter_map(|s| Some((s.head, s.mark?))).collect();
        written.sort_unstable();
        self.regions_exact() && shown.iter().map(|(mark, head)| (head.pos, mark.pos)).eq(written)
    }

    fn drop_regions(&mut self, vt: &mut Backend) {
        for mark in self.ends.iter_mut().filter_map(|end| end.mark.take()) {
            mark.untrack(vt);
        }
        self.region = RegionState::Inactive;
    }

    fn drop_ends(&mut self, vt: &mut Backend, set: &SelSnapshot) {
        // The next projection must rebuild all entries.
        self.entries.clear();
        let keep = set.sels.len();
        if keep == self.ends.len() {
            self.primary = set.primary;
        }
        if keep >= self.len || keep >= self.ends.len() {
            return;
        }
        let primary = self.primary;
        let first = if keep == 1 {
            0
        } else {
            keep - usize::from(primary >= keep)
        };
        let mut kept = Vec::with_capacity(keep);
        for (i, end) in self.ends.drain(..).enumerate() {
            let stays = i == primary || (keep > 1 && i < first);
            if i == primary {
                self.primary = kept.len();
            }
            if stays {
                kept.push(end);
            } else {
                end.untrack(vt);
            }
        }
        self.ends = kept;
    }

    pub(crate) fn place(
        &mut self,
        vt: &mut Backend,
        text: &Text,
        anchor: &Anchored<'_>,
        mapped: impl Fn(Pos) -> Option<Pos>,
    ) {
        for end in &mut self.ends {
            end.head.place(vt, text, anchor, mapped(end.head.shown.pos));
            if let Some(mark) = &mut end.mark {
                mark.place(vt, text, anchor, mapped(mark.shown.pos));
            }
        }
    }

    pub(crate) fn write(&mut self, set: &mut SelectionSet, version: Version) {
        let sels: Vec<Selection> = self
            .ends
            .iter()
            .map(|end| Selection {
                head: end.head.shown.pos,
                mark: end.mark.map(|mark| mark.shown.pos),
                goal: end.goal,
            })
            .collect();
        let places = set.assign(&sels, self.primary, self.region, self.rect);
        self.entries.clear();
        self.entries.extend(set.as_slice().iter().map(|s| Entry {
            ends: SmallVec::new(),
            head: s.head,
        }));
        for (end, place) in places.into_iter().enumerate() {
            let ends = &mut self.entries[place].ends;
            let at = if end == self.primary { 0 } else { ends.len() };
            ends.insert(at, end);
        }
        self.synced_as(set, version);
    }

    /// Edits to unplaced text must not look like an explicit selection write.
    pub(crate) fn synced_unplaced(&mut self, set: &SelectionSet, version: Version) {
        if version != self.version {
            for end in &mut self.ends {
                end.head.shown.approx = true;
                if let Some(mark) = &mut end.mark {
                    mark.shown.approx = true;
                }
            }
        }
        self.synced_as(set, version);
    }

    fn synced_as(&mut self, set: &SelectionSet, version: Version) {
        self.synced = Some(state_of(set));
        self.len = set.len();
        self.version = version;
    }
}

fn pinned(vt: &mut Backend, text: &Text, anchor: &Anchored<'_>, was: Option<Pin>, pos: Pos) -> Pin {
    if let Some(was) = was {
        if was.shown.pos == pos {
            return was;
        }
        was.untrack(vt);
    }
    match anchor.cell_now(text, pos) {
        Some(at) => Pin::new(vt, at, pos),
        None => Pin {
            id: None,
            past: false,
            line_break: false,
            shown: Shown {
                pos,
                ..Shown::default()
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{Look, Run, Source};

    struct Bench {
        vt: Backend,
        text: Text,
        runs: Vec<Run>,
        set: SelectionSet,
        model: Model,
    }

    impl Bench {
        fn new(text: &str) -> Bench {
            let mut vt = Backend::new(&ned_vt::TermConfig::default()).expect("an engine");
            let set = SelectionSet::new(0);
            let model = Model::at_cursor(&mut vt, Some(state_of(&set)), Version::default());
            let mut bench = Bench {
                vt,
                text: Text::from(""),
                runs: Vec::new(),
                set,
                model,
            };
            bench.show(text, &[]);
            bench
        }

        fn show(&mut self, text: &str, unread: &[u64]) {
            self.text = Text::from(text);
            self.runs = (0..text.matches('\n').count() as u64)
                .map(|row| Run {
                    rows: row..row + 1,
                    source: if unread.contains(&row) {
                        Source::Blank
                    } else {
                        Source::Carried
                    },
                })
                .collect();
            let anchor = anchored(&self.runs, &self.vt);
            // Each text is unrelated to the previous one.
            self.model.place(&mut self.vt, &self.text, &anchor, |_| None);
            self.model.write(&mut self.set, Version::default());
        }

        fn write(&mut self, f: impl FnOnce(&mut SelectionSet)) {
            f(&mut self.set);
            let (set, state) = (self.set.snapshot(), state_of(&self.set));
            assert!(self.model.written(state));
            let anchor = anchored(&self.runs, &self.vt);
            self.model
                .adopt(&mut self.vt, &self.text, Some(&anchor), &set, state);
        }

        fn write_unplaced(&mut self, f: impl FnOnce(&mut SelectionSet)) {
            f(&mut self.set);
            let (set, state) = (self.set.snapshot(), state_of(&self.set));
            self.model.adopt(&mut self.vt, &self.text, None, &set, state);
        }

        fn heads(&self) -> Vec<Pos> {
            self.set.as_slice().iter().map(|s| s.head).collect()
        }
    }

    fn anchored<'a>(runs: &'a [Run], vt: &Backend) -> Anchored<'a> {
        let size = vt.size();
        Anchored {
            first: 0,
            runs,
            chain: &[],
            cols: size.cols,
            look: Look::at_top(u64::from(size.rows)),
        }
    }

    const TEXT: &str = "alpha beta\ngamma\ndelta\n";

    #[test]
    fn ends_on_an_unread_row_share_a_position_until_it_is_read_or_someone_writes() {
        let mut b = Bench::new(TEXT);
        b.write(|set| {
            set.set(0, Selection::at(12));
            let i = set.add(Selection::at(15));
            set.set_primary(i);
        });
        b.show("alpha beta\n\ndelta\n", &[1]);
        assert_eq!(b.heads(), [11]);
        assert_eq!(b.model.unread_rows(&b.vt, true), [1]);
        b.show(TEXT, &[]);
        assert_eq!(b.heads(), [12, 15], "apart again once the row is read");
        assert_eq!(b.set.primary_index(), 1);
        b.show("alpha beta\n\ndelta\n", &[1]);
        b.write(|set| *set = SelectionSet::new(11));
        b.show(TEXT, &[]);
        assert_eq!(b.heads(), [15], "the primary one, on the cell it was on");
    }

    #[test]
    fn without_a_place_a_region_written_is_not_the_one_before() {
        let region = |mark, head| Selection {
            head,
            mark: Some(mark),
            goal: None,
        };
        // Selections written, whether the text changed, whether the region survives.
        let writes: [(&[Selection], bool, bool); 5] = [
            (&[region(0, 5)], false, true),
            (&[region(11, 16)], false, false),
            (&[region(0, 5), region(11, 16)], false, false),
            (&[Selection::at(5)], false, false),
            (&[region(0, 5)], true, false),
        ];
        for (written, changed, left) in writes {
            let mut b = Bench::new(TEXT);
            b.write(|set| {
                set.set(0, region(0, 5));
                set.set_region(RegionState::Active);
            });
            let (before, _) = b.model.regions(&mut b.vt);
            if changed {
                b.model.synced_unplaced(&b.set, Version(7));
            }
            b.write_unplaced(|set| {
                *set = SelectionSet::new(0);
                set.set(0, written[0]);
                for s in &written[1..] {
                    set.add(*s);
                }
                set.set_region(RegionState::Active);
            });
            let what = format!("{written:?}, another text: {changed}");
            assert_eq!(b.model.region_active(), left, "{what}");
            assert_eq!(b.model.regions(&mut b.vt).0 == before, left, "{what}");
            b.show(TEXT, &[]);
            assert_eq!(b.set.region.is_active(), left, "{what}");
            assert_eq!(b.set.primary().mark.is_some(), left, "{what}");
        }
    }
}
