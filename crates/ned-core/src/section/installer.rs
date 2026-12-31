// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Remove replaced items before changing the text, or a long deletion maps them all
//! to one position. Resume installation after [`Install::written`] with the new ranges.

use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, FaceId, ItemKey, NamespaceId, Payload, Pos, Version, defer_drop};
use ned_text::{
    CursorRel, DecorKind, DecorScope, Decoration, FoldPlaceholder, FringeBitmap, FringeItem, FringeSide,
    Gravity, Reveal, Side,
};
use slotmap::SecondaryMap;

use super::apply::{FOLD_NAMESPACE, FRINGE_FACE, NAMESPACE, SectionEntry, SectionState};
use super::doc::{IdentityTable, Node, Washer};
use super::plan::{RenderPlan, Run, has_mark, sections_at};
use super::visibility::HeadingMarks;
use crate::buffer::Buffer;
use crate::editor::Editor;
use crate::list::editable;
use crate::list::index::{Item, ItemFlags, ItemKind};

/// Work budget per step in item and mark operations. The last slice can exceed the budget.
pub(crate) const STEP_WORK: usize = 1_024;

/// Check the deadline between slices so even an overdue step makes progress.
const STEP_TIME: Duration = Duration::from_micros(500);

/// Target number of operations between clock checks for stages that process a list in slices.
const SLICE: usize = 128;

/// Splicing the index's slots, tree and order costs about eight operations per item.
/// A batch shares the cost of copying the order.
pub(crate) const ITEM_WORK: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Budget {
    All,
    Step,
}

/// Target number of sections per fringe mark replacement. Small parts avoid rebuilding the
/// interval tree when the marks removed and added together amount to less than an eighth of it.
const PART_MARKS: usize = 128;

/// Bytes of text per operation when clearing section marks. A status heading takes about 15 bytes,
/// so a step covers roughly as many marks as a stream chunk removes.
const CLEAR_BYTES: usize = 16;

#[derive(Clone)]
pub(crate) struct Document {
    pub(crate) items: Vec<(Range<Pos>, Item)>,
    pub(crate) parents: Vec<Option<u32>>,
    pub(crate) table: IdentityTable,
    pub(crate) washers: Vec<(u32, Washer)>,
    pub(crate) data: Option<Payload>,
    pub(crate) plan: RenderPlan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Begin,
    Clear,
    Doomed,
    Text,
    Fresh,
    Keys,
    Parents,
    Dirty,
    Renewed,
    /// Placing the empty kept items where replaced text ends.
    Edges,
    Windows,
    Points,
    Folds,
    Overrides,
    Refold,
    Done,
}

pub(crate) struct Install {
    buf: BufferId,
    base: Version,
    version: Option<Version>,
    items: Vec<(Range<Pos>, Item)>,
    parents: Vec<Option<u32>>,
    table: Arc<IdentityTable>,
    washers: Vec<(u32, Washer)>,
    data: Option<Payload>,
    plan: RenderPlan,
    /// The buffer's state before the render, out of the buffer until the install ends.
    old: Option<SectionState>,
    full: bool,
    sections: SecondaryMap<ItemKey, SectionEntry>,
    fresh: Vec<ItemKey>,
    keys: Vec<ItemKey>,
    refold: Vec<u32>,
    pub(super) marks: Marks,
    stage: Stage,
    at: usize,
    /// How many sections of the current window are drawn.
    part: u32,
    /// Fold overrides since the previous render, as (old node, folded) pairs.
    overrides: Vec<(u32, bool)>,
    /// Displaced items to drop off the core when the install ends.
    displaced: Vec<Item>,
}

#[derive(Clone, Debug)]
pub(crate) struct Marks {
    pub(crate) fringe: Option<NamespaceId>,
    pub(crate) fold: Option<NamespaceId>,
    pub(crate) face: FaceId,
    /// The marks the buffer draws before its top-level headings in place of fringe marks, if any.
    pub(crate) heading: Option<Arc<HeadingMarks>>,
}

impl Marks {
    pub(crate) fn of(ed: &Editor, buf: BufferId) -> Self {
        Marks {
            fringe: ed.reg.namespaces.id(NAMESPACE),
            fold: ed.reg.namespaces.id(FOLD_NAMESPACE),
            face: ed.reg.faces.id(FRINGE_FACE).unwrap_or(FaceId(0)),
            heading: ed
                .buffers
                .get(buf)
                .and_then(|b| b.ext.get::<Arc<HeadingMarks>>())
                .cloned(),
        }
    }

    pub(crate) fn mark(&self, node: &Node, hidden: bool, at: Pos) -> Option<Decoration> {
        if !has_mark(node) {
            return None;
        }
        if let Some(heading) = self.heading.as_ref().filter(|h| h.covers(node)) {
            let text = if hidden { &heading.folded } else { &heading.open };
            return Some(decoration(
                at..at,
                DecorKind::Inline {
                    text: text.clone(),
                    side: Side::Before,
                    cursor: CursorRel::AfterText,
                },
            ));
        }
        let bitmap = if hidden {
            FringeBitmap::FoldCollapsed
        } else {
            FringeBitmap::FoldExpanded
        };
        Some(decoration(
            at..at,
            DecorKind::Fringe {
                side: FringeSide::Left,
                item: FringeItem {
                    bitmap,
                    face: self.face,
                    priority: 0,
                },
            },
        ))
    }
}

impl Install {
    pub(crate) fn new(buf: BufferId, base: Version, doc: Document) -> Self {
        let Document {
            items,
            parents,
            table,
            washers,
            data,
            plan,
        } = doc;
        Install {
            buf,
            base,
            version: None,
            items,
            parents,
            table: Arc::new(table),
            washers,
            data,
            plan,
            old: None,
            full: false,
            sections: SecondaryMap::new(),
            fresh: Vec::new(),
            keys: Vec::new(),
            refold: Vec::new(),
            marks: Marks {
                fringe: None,
                fold: None,
                face: FaceId(0),
                heading: None,
            },
            stage: Stage::Begin,
            at: 0,
            part: 0,
            overrides: Vec::new(),
            displaced: Vec::new(),
        }
    }

    pub(crate) fn written(&mut self, version: Version) {
        self.version = Some(version);
        if self.stage == Stage::Text {
            self.enter(Stage::Fresh);
        }
    }

    /// The incoming document is intact until the first step takes the old section state.
    pub(super) fn paint_source(&self) -> Option<super::stream::Paint<'_>> {
        (self.stage == Stage::Begin).then_some(super::stream::Paint::Begin {
            table: &self.table,
            items: &self.items,
            data: self.data.as_ref(),
        })
    }

    pub(crate) fn cleared(&self) -> bool {
        !matches!(self.stage, Stage::Begin | Stage::Clear | Stage::Doomed)
    }

    pub(crate) fn table(&self) -> &Arc<IdentityTable> {
        &self.table
    }

    pub(crate) fn items(&self) -> usize {
        self.table.items.len()
    }

    /// Advances the install within `budget`, waiting for [`Install::written`] between removal and
    /// insertion. Returns true when the state is installed or the buffer is gone.
    pub(crate) fn step(&mut self, ed: &mut Editor, budget: Budget) -> bool {
        if self.stage == Stage::Begin {
            ed.flush(self.buf);
            editable::clear_marks(ed, self.buf);
            self.marks = Marks::of(ed, self.buf);
        }
        let Some(buffer) = ed.buffers.get_mut(self.buf) else {
            return true;
        };
        self.step_buffer(buffer, budget)
    }

    pub(super) fn step_buffer(&mut self, buffer: &mut Buffer, budget: Budget) -> bool {
        let (cap, slice, until) = match budget {
            Budget::All => (usize::MAX, usize::MAX, None),
            Budget::Step => (STEP_WORK, SLICE, Some(Instant::now() + STEP_TIME)),
        };
        let mut work = 0;
        while work < cap && !matches!(self.stage, Stage::Text | Stage::Done) {
            if work > 0 && until.is_some_and(|t| Instant::now() >= t) {
                break;
            }
            let left = (cap - work).min(slice);
            let items = match budget {
                Budget::All => usize::MAX,
                Budget::Step => ((cap - work) / ITEM_WORK).max(1),
            };
            work += match self.stage {
                Stage::Begin => self.begin(buffer),
                Stage::Clear => self.clear(buffer, items, left),
                Stage::Doomed => self.doomed(buffer, items),
                Stage::Fresh => self.add_fresh(buffer, items),
                Stage::Keys => self.name_keys(),
                Stage::Parents => self.give_parents(buffer, left),
                Stage::Dirty => self.move_dirty(buffer, left),
                Stage::Renewed => self.renew(buffer, left),
                Stage::Edges => self.place_edges(buffer, left),
                Stage::Windows => self.draw_windows(buffer, left),
                Stage::Points => self.draw_points(buffer, left),
                Stage::Folds => self.draw_folds(buffer, left),
                Stage::Overrides => self.find_overrides(left),
                Stage::Refold => self.refold_next(buffer),
                Stage::Text | Stage::Done => 0,
            };
        }
        if self.stage == Stage::Done && !self.displaced.is_empty() {
            defer_drop(std::mem::take(&mut self.displaced));
        }
        self.stage == Stage::Done
    }

    fn enter(&mut self, stage: Stage) {
        self.stage = stage;
        self.at = 0;
    }

    fn after_clearing(&self) -> Stage {
        if self.version.is_some() {
            Stage::Fresh
        } else {
            Stage::Text
        }
    }

    /// A limit of zero still allows one entry so the stage can make progress.
    fn take(&mut self, len: usize, limit: usize, next: Stage) -> Range<usize> {
        let range = self.at..(self.at + limit.max(1)).min(len);
        self.at = range.end;
        if range.end >= len {
            self.enter(next);
        }
        range
    }

    fn begin(&mut self, buffer: &mut Buffer) -> usize {
        self.old = buffer.ext.remove::<SectionState>();
        let described = self
            .old
            .as_ref()
            .is_some_and(|s| s.version == self.base && s.table.serial == self.plan.prev);
        if self.plan.keyed && described {
            if let Some(old) = self.old.as_mut() {
                self.sections = Arc::unwrap_or_clone(std::mem::take(&mut old.sections));
            }
            self.enter(Stage::Doomed);
            return 1;
        }
        self.full = true;
        if self.plan.keyed {
            let len = self.table.get(0).map_or(0, |root| root.range.end);
            self.plan = RenderPlan::full(&self.table, len);
        }
        self.enter(Stage::Clear);
        1
    }

    fn clear(&mut self, buffer: &mut Buffer, items: usize, work: usize) -> usize {
        let count = buffer.items.len();
        if count > 0 {
            let taken = if items >= count {
                buffer.items.take_all()
            } else {
                let keys: Vec<ItemKey> = buffer.items.iter().take(items).map(|(key, ..)| key).collect();
                buffer.items.remove_many(&keys)
            };
            let work = ITEM_WORK * taken.len().max(1);
            self.displaced.extend(taken);
            return work;
        }
        let len = buffer.text().len();
        let from = self.at.min(len);
        let to = from.saturating_add(work.saturating_mul(CLEAR_BYTES)).min(len);
        let whole = from == 0 && to == len;
        let decor = buffer.derived().decor;
        for ns in [self.marks.fringe, self.marks.fold].into_iter().flatten() {
            decor.replace(ns, (!whole).then_some(from..to), Vec::new());
        }
        if to < len {
            self.at = to;
        } else {
            if let Some(ns) = self.marks.fold.filter(|_| !whole) {
                // A fold crossing a cut lies inside neither part. At most one fold crosses each cut.
                decor.replace(ns, None, Vec::new());
            }
            self.enter(self.after_clearing());
        }
        ((to - from) / CLEAR_BYTES).max(1)
    }

    /// Remove marks at their old headings so a long deletion doesn't leave them all for one window.
    fn doomed(&mut self, buffer: &mut Buffer, limit: usize) -> usize {
        let range = self.take(self.plan.doomed.len(), limit, self.after_clearing());
        let Some(old) = self.old.as_ref() else {
            return 1;
        };
        let doomed = &self.plan.doomed[range];
        let keys: Vec<ItemKey> = doomed
            .iter()
            .filter_map(|&i| old.keys.get(i as usize).copied())
            .collect();
        let mut marked: Vec<Pos> = doomed
            .iter()
            .filter_map(|&i| {
                let meta = old.table.items.get(i as usize).filter(|m| m.section)?;
                let node = old.table.get(meta.node).filter(|node| has_mark(node))?;
                Some(node.heading.start)
            })
            .collect();
        marked.dedup();
        let decor = buffer.derived().decor;
        for &key in &keys {
            if let (Some(entry), Some(ns)) = (self.sections.remove(key), self.marks.fold)
                && let Some(fold) = entry.fold
            {
                decor.remove(ns, fold);
            }
        }
        if let Some(ns) = self.marks.fringe {
            for &at in &marked {
                decor.replace(ns, Some(at..at), Vec::new());
            }
        }
        self.displaced.extend(buffer.items.remove_many(&keys));
        ITEM_WORK * keys.len().max(1) + 4 * marked.len()
    }

    fn add_fresh(&mut self, buffer: &mut Buffer, limit: usize) -> usize {
        let first = self.at == 0;
        let range = self.take(self.plan.fresh.len(), limit, Stage::Keys);
        if first {
            buffer.items.reserve(self.plan.fresh.len());
        }
        let indices = &self.plan.fresh[range];
        let items = indices.iter().map(|&i| take_item(&mut self.items, i)).collect();
        let keys = buffer.items.insert_many(items);
        for (&i, &key) in indices.iter().zip(&keys) {
            let Some(meta) = self.table.items.get(i as usize).filter(|m| m.section) else {
                continue;
            };
            if let Some(node) = self.table.get(meta.node) {
                self.sections.insert(
                    key,
                    SectionEntry {
                        key: node.key,
                        fold: None,
                    },
                );
            }
        }
        self.fresh.extend_from_slice(&keys);
        ITEM_WORK * keys.len().max(1)
    }

    /// Reuse keys so visits, the locus and script references survive a refresh.
    fn name_keys(&mut self) -> usize {
        let old: &[ItemKey] = self.old.as_ref().map_or(&[], |s| &s.keys);
        let mut keys = Vec::with_capacity(self.table.items.len());
        let mut fresh = self.fresh.iter();
        for run in &self.plan.runs {
            match *run {
                Run::Kept { old: from, len } => {
                    let from = from as usize;
                    keys.extend_from_slice(old.get(from..from + len as usize).unwrap_or_default());
                }
                Run::Fresh(len) => keys.extend(fresh.by_ref().take(len as usize)),
            }
        }
        debug_assert_eq!(keys.len(), self.table.items.len(), "every item is named");
        self.keys = keys;
        self.enter(Stage::Parents);
        1 + self.keys.len() / 64
    }

    fn give_parents(&mut self, buffer: &mut Buffer, limit: usize) -> usize {
        let range = self.take(self.plan.fresh.len(), limit, Stage::Dirty);
        let work = range.len();
        for j in range {
            let i = self.plan.fresh[j] as usize;
            let parent = self
                .parents
                .get(i)
                .copied()
                .flatten()
                .and_then(|p| self.keys.get(p as usize).copied());
            if let (Some(parent), Some(item)) = (parent, buffer.items.get_mut(self.fresh[j])) {
                item.parent = Some(parent);
            }
        }
        work.max(1)
    }

    /// A change in fold state waits for `Refold` to set the subtree's flags, folds and mark.
    /// Fringe marks follow kept headings. Windows and points cover any that move.
    fn move_dirty(&mut self, buffer: &mut Buffer, limit: usize) -> usize {
        let range = self.take(self.plan.dirty.len(), limit / 4, Stage::Renewed);
        let work = range.len();
        for j in range {
            let dirty = self.plan.dirty[j];
            let Some((item, key)) = self.node_item(dirty.new) else {
                continue;
            };
            let moved = self
                .table
                .items
                .get(item as usize)
                .map(|meta| meta.range.clone())
                .filter(|range| buffer.items.range(key).as_ref() != Some(range));
            if let Some(range) = moved {
                buffer.items.set_range(key, range);
            }
            if dirty.renew {
                let (_, data) = take_item(&mut self.items, item);
                self.displaced.extend(buffer.items.renew(key, data));
            }
            let was = self.old.as_ref().is_some_and(|s| s.hidden(dirty.old));
            if self.table.get(dirty.new).is_some_and(|n| n.hidden != was) {
                self.refold.push(dirty.new);
            } else {
                self.redraw_fold(buffer, key, dirty.new);
            }
        }
        4 * work.max(1)
    }

    fn renew(&mut self, buffer: &mut Buffer, limit: usize) -> usize {
        let range = self.take(self.plan.renewed.len(), limit, Stage::Edges);
        let work = range.len();
        for j in range {
            let (old, new) = self.plan.renewed[j];
            let Some(key) = self.keys.get(new as usize).copied() else {
                continue;
            };
            debug_assert_eq!(
                self.old.as_ref().and_then(|s| s.keys.get(old as usize)),
                Some(&key),
                "a kept item keeps its key"
            );
            let (_, item) = take_item(&mut self.items, new);
            self.displaced.extend(buffer.items.renew(key, item));
        }
        work.max(1)
    }

    fn place_edges(&mut self, buffer: &mut Buffer, limit: usize) -> usize {
        let range = self.take(self.plan.edges.len(), limit, Stage::Windows);
        let work = range.len();
        for j in range {
            let (_, new) = self.plan.edges[j];
            let (Some(&key), Some(meta)) = (self.keys.get(new as usize), self.table.items.get(new as usize))
            else {
                continue;
            };
            buffer.items.set_range(key, meta.range.clone());
        }
        work.max(1)
    }

    fn draw_windows(&mut self, buffer: &mut Buffer, limit: usize) -> usize {
        let mut work = 0;
        while work < limit && self.at < self.plan.windows.len() {
            let (range, part) = self.next_part((limit - work).min(PART_MARKS));
            let marks: Vec<Decoration> = part
                .filter_map(|n| {
                    let node = self.table.get(n)?;
                    self.marks.mark(node, node.hidden, node.heading.start)
                })
                .collect();
            work += marks.len() + 4;
            let Some(ns) = self.marks.fringe else {
                continue;
            };
            let decor = buffer.derived().decor;
            if self.full {
                decor.extend(ns, marks);
            } else {
                decor.replace(ns, Some(range), marks);
            }
        }
        if self.at >= self.plan.windows.len() {
            self.enter(Stage::Points);
        }
        work.max(1)
    }

    fn draw_points(&mut self, buffer: &mut Buffer, limit: usize) -> usize {
        let range = self.take(self.plan.points.len(), limit / 4, Stage::Folds);
        let work = range.len();
        for j in range {
            self.draw_point(buffer, self.plan.points[j]);
        }
        4 * work.max(1)
    }

    /// Group windows to reduce replacements. Count intervening kept sections against the limit.
    /// The returned text range includes its end.
    fn next_part(&mut self, limit: usize) -> (Range<Pos>, Range<u32>) {
        let windows = &self.plan.windows;
        let first = &windows[self.at];
        if self.part == 0 && first.nodes.len() <= limit {
            let mut last = self.at;
            while windows
                .get(last + 1)
                .is_some_and(|next| (next.nodes.end - first.nodes.start) as usize <= limit)
            {
                last += 1;
            }
            let group = (
                first.range.start..windows[last].range.end,
                first.nodes.start..windows[last].nodes.end,
            );
            self.at = last + 1;
            return group;
        }
        let (range, nodes, part) = self.window_part(limit);
        if part.end >= nodes.end {
            self.at += 1;
            self.part = 0;
        } else {
            self.part = part.end - nodes.start;
        }
        (range, part)
    }

    /// Keep coincident headings together and end just before the next distinct heading
    /// so each mark is covered once.
    fn window_part(&self, limit: usize) -> (Range<Pos>, Range<u32>, Range<u32>) {
        let window = &self.plan.windows[self.at];
        let nodes = window.nodes.clone();
        let from = nodes.start + self.part;
        let start = |n: u32| {
            self.table
                .get(n)
                .map_or(window.range.end, |node| node.range.start)
        };
        let mut to = from
            .saturating_add(u32::try_from(limit.max(1)).unwrap_or(u32::MAX))
            .min(nodes.end);
        while to < nodes.end && to > from && start(to) <= start(to - 1) {
            to += 1;
        }
        let begin = if self.part == 0 {
            window.range.start
        } else {
            start(from)
        };
        let end = if to >= nodes.end {
            window.range.end
        } else {
            start(to).saturating_sub(1).max(begin)
        };
        (begin..end, nodes, from..to)
    }

    fn draw_folds(&mut self, buffer: &mut Buffer, limit: usize) -> usize {
        let range = self.take(self.plan.fresh.len(), limit, Stage::Overrides);
        let work = range.len();
        for j in range {
            let i = self.plan.fresh[j] as usize;
            if let Some(meta) = self.table.items.get(i).filter(|m| m.section) {
                let node = meta.node;
                self.draw_fold(buffer, self.fresh[j], node);
            }
        }
        work.max(1)
    }

    /// Dirty sections were checked when they moved. The render's fold state wins.
    fn find_overrides(&mut self, limit: usize) -> usize {
        let Some(old) = self.old.as_ref().filter(|_| !self.full) else {
            self.enter(Stage::Refold);
            return 1;
        };
        if self.at == 0 {
            // Only the dirty list needs to be sorted for the binary search below.
            self.overrides = old.hidden.iter().map(|(&n, &hidden)| (n, hidden)).collect();
        }
        let range = self.at..(self.at + limit.max(1)).min(self.overrides.len());
        self.at = range.end;
        let work = range.len();
        for &(node, hidden) in &self.overrides[range] {
            let Some(n) = old.table.get(node).and_then(|n| self.table.find_same(n)) else {
                continue;
            };
            let dirty = self.plan.dirty.binary_search_by_key(&n, |d| d.new).is_ok();
            if !dirty && self.table.get(n).is_some_and(|n| n.hidden != hidden) {
                self.refold.push(n);
            }
        }
        if self.at >= self.overrides.len() {
            self.enter(Stage::Refold);
        }
        work.max(1)
    }

    fn refold_next(&mut self, buffer: &mut Buffer) -> usize {
        let Some(&root) = self.refold.get(self.at) else {
            self.finish(buffer);
            return 1;
        };
        self.at += 1;
        let table = Arc::clone(&self.table);
        let Some(node) = table.get(root) else {
            return 1;
        };
        let nodes = table.subtree(root);
        let start = nodes.start;
        // Only an ancestor's fold hides the section's own heading.
        let mut inside = Vec::with_capacity(nodes.len());
        inside.push(hidden_above(&table, root));
        for n in nodes.start + 1..nodes.end {
            let parent = table.get(n).and_then(|n| n.parent).unwrap_or(root);
            let hides = inside.get((parent - start) as usize).copied().unwrap_or(false)
                || table.get(parent).is_some_and(|p| p.hidden);
            inside.push(hides);
        }
        let first = node.item.unwrap_or(node.items_end);
        for i in first..node.items_end {
            let (Some(meta), Some(&key)) = (table.items.get(i as usize), self.keys.get(i as usize)) else {
                continue;
            };
            let local = meta.node.saturating_sub(start) as usize;
            let hidden = inside.get(local).copied().unwrap_or(false)
                || (!meta.section && table.get(meta.node).is_some_and(|n| n.hidden));
            if let Some(item) = buffer.items.get_mut(key) {
                item.flags.set(ItemFlags::HIDDEN, hidden);
            }
        }
        for n in nodes.clone() {
            if let Some((_, key)) = self.node_item(n) {
                self.draw_fold(buffer, key, n);
            }
        }
        self.draw_point(buffer, node.heading.start);
        (node.items_end - first) as usize + 2 * nodes.len()
    }

    fn finish(&mut self, buffer: &mut Buffer) {
        self.enter(Stage::Done);
        let state = SectionState {
            table: Arc::clone(&self.table),
            // Only a written install gets here. A version mismatch forces a full render next time.
            version: self.version.unwrap_or(self.base),
            keys: Arc::new(std::mem::take(&mut self.keys)),
            sections: Arc::new(std::mem::take(&mut self.sections)),
            washers: Arc::new(std::mem::take(&mut self.washers)),
            hidden: Arc::default(),
            data: self.data.take(),
        };
        buffer.ext.insert(state);
        defer_drop((
            self.old.take(),
            std::mem::take(&mut self.items),
            std::mem::take(&mut self.parents),
        ));
    }

    fn node_item(&self, n: u32) -> Option<(u32, ItemKey)> {
        let item = self.table.get(n)?.item?;
        Some((item, *self.keys.get(item as usize)?))
    }

    /// Replaces the marks of all sections starting at `at` together because a section can share
    /// its first child's heading.
    fn draw_point(&self, buffer: &mut Buffer, at: Pos) {
        let Some(ns) = self.marks.fringe else {
            return;
        };
        let marks = sections_at(&self.table, at)
            .filter_map(|n| {
                let node = self.table.get(n)?;
                self.marks.mark(node, node.hidden, node.heading.start)
            })
            .collect();
        buffer.derived().decor.replace(ns, Some(at..at), marks);
    }

    fn redraw_fold(&mut self, buffer: &mut Buffer, key: ItemKey, n: u32) {
        let Some(node) = self.table.get(n) else {
            return;
        };
        let body = node.body();
        let wanted = (node.hidden && !body.is_empty() && !hidden_above(&self.table, n)).then_some(body);
        let drawn = self
            .sections
            .get(key)
            .and_then(|entry| entry.fold)
            .and_then(|fold| buffer.decor().get(fold))
            .map(|(range, ..)| range);
        if drawn != wanted {
            self.draw_fold(buffer, key, n);
        }
    }

    fn draw_fold(&mut self, buffer: &mut Buffer, key: ItemKey, n: u32) {
        let (Some(node), Some(ns)) = (self.table.get(n), self.marks.fold) else {
            return;
        };
        let Some(entry) = self.sections.get_mut(key) else {
            return;
        };
        let decor = buffer.derived().decor;
        if let Some(fold) = entry.fold.take() {
            decor.remove(ns, fold);
        }
        let body = node.body();
        if node.hidden && !body.is_empty() && !hidden_above(&self.table, n) {
            entry.fold = Some(decor.add(ns, fold(body)));
        }
    }
}

fn take_item(items: &mut [(Range<Pos>, Item)], i: u32) -> (Range<Pos>, Item) {
    items.get_mut(i as usize).map_or_else(
        || (0..0, Item::new(ItemKind::Entry)),
        |(range, item)| (range.clone(), std::mem::replace(item, Item::new(ItemKind::Entry))),
    )
}

pub(crate) fn hidden_above(table: &IdentityTable, n: u32) -> bool {
    let mut at = table.get(n).and_then(|n| n.parent);
    while let Some(p) = at.filter(|&p| p != 0) {
        let Some(node) = table.get(p) else {
            return false;
        };
        if node.hidden {
            return true;
        }
        at = node.parent;
    }
    false
}

pub(crate) fn fold(body: Range<Pos>) -> Decoration {
    decoration(
        body,
        DecorKind::Fold {
            placeholder: FoldPlaceholder::None,
            reveal: Reveal::Never,
        },
    )
}

fn decoration(range: Range<Pos>, kind: DecorKind) -> Decoration {
    Decoration {
        range,
        kind,
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: false,
        data: None,
    }
}
