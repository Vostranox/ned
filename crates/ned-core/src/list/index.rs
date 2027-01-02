// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Track item ranges through edits and keep a separate position order for navigation.
//! Edits map positions monotonically, so only items at the edits can change order.

use std::cmp::Reverse;
use std::fmt;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ColumnUnit, ItemKey, Payload, Pos, defer_drop};
pub use ned_display::MouseButton;
use ned_text::{ChangeSet, Gravity, IKey, IntervalTree, Keep};
use slotmap::{SecondaryMap, SlotMap};

use super::editable::EditTarget;
use crate::command::def::{CmdError, CmdResult};
use crate::cx::AsyncCx;
use crate::diagnostics::store::Severity;
use crate::editor::Editor;
use crate::help::HelpTarget;
use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ItemKind {
    Message {
        severity: Severity,
    },
    Match,
    File,
    Section {
        depth: u8,
    },
    Entry,
    Button,
    /// A prompt in terminal output.
    Prompt,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FileRef {
    /// A path, resolved against the list's directory.
    Path(PathBuf),
    Buffer(BufferId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LocPos {
    Byte(Pos),
    /// A 1-based line and a 0-based column in a unit (compiler columns differ per tool).
    LineCol {
        line: u32,
        col: u32,
        unit: ColumnUnit,
    },
    /// Like LineCol, but a lone carriage return also ends a line.
    Server {
        line: u32,
        col: u32,
        unit: ColumnUnit,
    },
}

#[derive(Clone)]
pub enum Target {
    Location {
        file: FileRef,
        at: LocPos,
        end: Option<LocPos>,
    },
    Buffer(BufferId),
    Dir(PathBuf),
    Commit {
        repo: PathBuf,
        oid: Arc<str>,
    },
    Url(Arc<str>),
    Help(HelpTarget),
    Custom(Payload),
}

impl fmt::Debug for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Target::Location { file, at, end } => write!(f, "Location({file:?}, {at:?}, {end:?})"),
            Target::Buffer(b) => write!(f, "Buffer({b:?})"),
            Target::Dir(d) => write!(f, "Dir({d:?})"),
            Target::Commit { repo, oid } => write!(f, "Commit({repo:?}, {oid})"),
            Target::Url(u) => write!(f, "Url({u})"),
            Target::Help(h) => write!(f, "Help({:?}, {})", h.kind, h.name),
            Target::Custom(_) => f.write_str("Custom(..)"),
        }
    }
}

bitflags::bitflags! {
    /// Item states.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ItemFlags: u8 {
        /// Visited by the locus service.
        const VISITED = 1;
        /// Skipped by `list.next`.
        const SKIP = 1 << 1;
        /// An editable field (`\[list.edit_toggle]`).
        const EDITABLE = 1 << 2;
        /// Folded away.
        const HIDDEN = 1 << 3;
        /// Show the target's column beside the line in a result list.
        const SHOW_COLUMN = 1 << 4;
    }
}

#[derive(Clone)]
pub struct Item {
    pub kind: ItemKind,
    pub target: Option<Target>,
    pub payload: Option<Payload>,
    pub flags: ItemFlags,
    pub parent: Option<ItemKey>,
    /// Byte offsets from the item's start. `None` covers the whole item.
    /// An empty range disables mouse handling.
    pub mouse: Option<Range<Pos>>,
}

impl Item {
    pub fn new(kind: ItemKind) -> Item {
        Item {
            kind,
            target: None,
            payload: None,
            flags: ItemFlags::empty(),
            parent: None,
            mouse: None,
        }
    }

    #[must_use]
    pub fn with_mouse(mut self, range: Range<Pos>) -> Self {
        self.mouse = Some(range);
        self
    }

    #[must_use]
    pub fn with_target(mut self, target: Target) -> Self {
        self.target = Some(target);
        self
    }

    #[must_use]
    pub fn with_payload(mut self, payload: Payload) -> Self {
        self.payload = Some(payload);
        self
    }

    #[must_use]
    pub fn with_flags(mut self, flags: ItemFlags) -> Self {
        self.flags |= flags;
        self
    }

    /// Rank non-message items as errors so the locus threshold never excludes them.
    pub fn level(&self) -> u8 {
        match self.kind {
            ItemKind::Message {
                severity: Severity::Error,
            } => 2,
            ItemKind::Message {
                severity: Severity::Warning,
            } => 1,
            ItemKind::Message { .. } => 0,
            _ => 2,
        }
    }
}

impl fmt::Debug for Item {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Item")
            .field("kind", &self.kind)
            .field("target", &self.target)
            .field("flags", &self.flags)
            .field("parent", &self.parent)
            .field("mouse", &self.mouse)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Visit {
    Here,
    /// Move focus to the other window.
    Other,
    /// Keep focus in the selected window.
    Preview,
}

impl Visit {
    pub fn name(self) -> &'static str {
        match self {
            Visit::Here => "here",
            Visit::Other => "other",
            Visit::Preview => "preview",
        }
    }
}

/// Only async actions may call Lua. Synchronous queries run with the editor borrowed.
pub trait ListBehavior {
    fn visit(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult>;

    fn up(&self, cx: AsyncCx, buf: BufferId) -> LocalBoxFuture<'static, CmdResult> {
        let _ = (cx, buf);
        Box::pin(async { Err(CmdError::user("Nothing above this list")) })
    }

    fn refine(&self, cx: AsyncCx, buf: BufferId, item: ItemKey) -> LocalBoxFuture<'static, CmdResult> {
        let _ = (cx, buf, item);
        Box::pin(async { Err(CmdError::user("This list cannot be narrowed")) })
    }

    fn skip(&self, item: &Item) -> bool {
        let _ = item;
        false
    }

    /// `None` lands at the item's start.
    fn landing(&self, ed: &Editor, buf: BufferId, item: ItemKey) -> Option<Pos> {
        let _ = (ed, buf, item);
        None
    }

    /// In special state, opt into moving by items and landing on items after page motions.
    fn line_moves(&self) -> bool {
        false
    }

    /// Return `false` for default handling. A left press can move point before this task runs.
    fn click(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        button: MouseButton,
        clicks: u8,
    ) -> LocalBoxFuture<'static, Result<bool, CmdError>> {
        let _ = (cx, buf, item, button, clicks);
        Box::pin(async { Ok(false) })
    }

    /// Extend clicks and item lookup to the entire line where an item starts.
    /// Wait for release within `CLICK_FUZZ` so dragging from the line still selects text.
    fn whole_lines(&self) -> bool {
        false
    }

    /// Follow on release so dragging still selects text. A double click visits only once.
    fn click_follows_link(&self) -> bool {
        false
    }

    fn hover_face(&self) -> &'static str {
        super::mouse::HOVER_FACE
    }

    fn editable(&self) -> Option<Rc<dyn EditTarget>> {
        None
    }

    /// `None` keeps generic walk messages and silent visits from the list.
    fn locus_words(&self, ed: &Editor, buf: BufferId) -> Option<LocusWords> {
        let _ = (ed, buf);
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocusWords {
    pub noun: &'static str,
    pub growing: bool,
    /// Extra context when a walk runs out of items in either direction.
    pub boundary_note: Option<&'static str>,
}

#[derive(Default)]
pub struct ItemIndex {
    pub(crate) data: Arc<ItemData>,
    locus: bool,
    pub behavior: Option<Rc<dyn ListBehavior>>,
}

/// A worker can prepare replacement items while the buffer retains its behaviour and old items.
#[derive(Clone, Default)]
pub struct ItemData {
    ranges: IntervalTree<ItemKey>,
    items: SlotMap<ItemKey, Item>,
    at: SecondaryMap<ItemKey, IKey>,
    /// The items by start, then by end descending (an enclosing item before the items inside it).
    order: Vec<ItemKey>,
    /// Caches track insertions, removals and replacements here. Mapping ranges leaves this unchanged.
    generation: u64,
}

impl std::ops::Deref for ItemIndex {
    type Target = ItemData;

    fn deref(&self) -> &ItemData {
        &self.data
    }
}

impl std::ops::DerefMut for ItemIndex {
    fn deref_mut(&mut self) -> &mut ItemData {
        Arc::make_mut(&mut self.data)
    }
}

/// The empty slots for the next whole-list render. Cloning this handle on
/// the core leaves the published list intact if preparation is cancelled.
#[derive(Clone, Default)]
pub struct ItemSlots(Arc<SlotMap<ItemKey, Item>>);

pub struct PreparedItems(ItemData);

impl From<ItemData> for PreparedItems {
    fn from(items: ItemData) -> Self {
        Self(items)
    }
}

impl PreparedItems {
    /// Builds the index in position order on a worker. The returned vacant slots have advanced
    /// generations so a saved locus cannot point into a subsequent render.
    pub fn build(slots: ItemSlots, rows: Vec<(Range<Pos>, Item)>) -> (Self, ItemSlots) {
        let mut index = ItemData {
            items: Arc::unwrap_or_clone(slots.0),
            ..ItemData::default()
        };
        index.extend(rows);
        let mut next = index.items.clone();
        next.clear();
        (Self(index), ItemSlots(Arc::new(next)))
    }
}

impl fmt::Debug for ItemIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ItemIndex")
            .field("items", &self.items.len())
            .field("locus", &self.locus)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
pub struct ItemRanges<'a>(&'a IntervalTree<ItemKey>);

impl ItemRanges<'_> {
    pub fn hold(&self, p: Pos) -> bool {
        self.0
            .overlapping(p..p)
            .any(|(_, range, _)| range.start <= p && p < range.end)
    }

    pub fn lie_on(&self, range: Range<Pos>) -> bool {
        if range.is_empty() {
            return self.hold(range.start);
        }
        self.0
            .overlapping(range.clone())
            .any(|(_, item, _)| item.start < range.end && range.start < item.end)
    }
}

impl fmt::Debug for ItemRanges<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ItemRanges").finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
pub struct ItemPayloads<'a> {
    ranges: &'a IntervalTree<ItemKey>,
    items: &'a SlotMap<ItemKey, Item>,
}

impl<'a> ItemPayloads<'a> {
    /// The one-based column to show for the item at `p`, if its source supplied one.
    pub(crate) fn column_at_start(&self, p: Pos) -> Option<u32> {
        self.ranges
            .overlapping(p..p)
            .filter(|(_, range, _)| range.start == p)
            .find_map(|(_, _, &key)| {
                let item = self.items.get(key)?;
                let Target::Location {
                    at: LocPos::LineCol { col, .. } | LocPos::Server { col, .. },
                    ..
                } = item.target.as_ref()?
                else {
                    return None;
                };
                item.flags
                    .contains(ItemFlags::SHOW_COLUMN)
                    .then(|| col.saturating_add(1))
            })
    }

    /// The range and payload of the first item with a payload starting at `p`, by end then insertion.
    pub fn starting_at(&self, p: Pos) -> Option<(Range<Pos>, &'a Payload)> {
        self.ranges
            .overlapping(p..p)
            .filter(|(_, range, _)| range.start == p)
            .find_map(|(_, range, &key)| Some((range, self.items.get(key)?.payload.as_ref()?)))
    }

    /// Editing the first column can move the item's start past the beginning of the line.
    pub fn starting_in(&self, line: Range<Pos>) -> Option<(Range<Pos>, &'a Payload)> {
        self.ranges
            .overlapping(line.clone())
            .filter(|(_, range, _)| line.contains(&range.start))
            .find_map(|(_, range, &key)| Some((range, self.items.get(key)?.payload.as_ref()?)))
    }
}

impl fmt::Debug for ItemPayloads<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ItemPayloads").finish_non_exhaustive()
    }
}

impl ItemIndex {
    pub fn is_locus(&self) -> bool {
        self.locus
    }

    pub fn set_locus(&mut self, on: bool) {
        self.locus = on;
    }

    /// Retires a whole list before a prepared text swap so the edit need not remap its ranges.
    /// The prepared replacement is installed after flushing.
    pub fn retire(&mut self) {
        let empty = ItemData {
            generation: self.generation + 1,
            ..ItemData::default()
        };
        defer_drop(std::mem::replace(&mut self.data, Arc::new(empty)));
    }

    pub fn install(&mut self, PreparedItems(mut rows): PreparedItems) {
        debug_assert!(self.is_empty());
        rows.generation = self.generation + 1;
        self.data = Arc::new(rows);
    }
}

impl ItemData {
    /// Layout threads can read ranges and payloads while the behaviour stays on the core.
    pub fn ranges(&self) -> ItemRanges<'_> {
        ItemRanges(&self.ranges)
    }

    pub fn payloads(&self) -> ItemPayloads<'_> {
        ItemPayloads {
            ranges: &self.ranges,
            items: &self.items,
        }
    }

    pub fn get(&self, key: ItemKey) -> Option<&Item> {
        self.items.get(key)
    }

    pub fn get_mut(&mut self, key: ItemKey) -> Option<&mut Item> {
        self.items.get_mut(key)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Use coordinates after `Editor::flush`. Insertions at either edge stay outside the item.
    pub fn insert(&mut self, range: Range<Pos>, item: Item) -> ItemKey {
        let key = self.items.insert(item);
        self.place(key, range);
        self.generation += 1;
        key
    }

    /// Ordered appends avoid searching. Out-of-order items fall back to regular insertion.
    pub fn push(&mut self, range: Range<Pos>, item: Item) -> ItemKey {
        let key = self.items.insert(item);
        let last = self.order.last().map(|&k| self.order_key(k));
        if last.is_none_or(|last| last <= order_key(&range)) {
            self.place_unordered(key, range);
            self.order.push(key);
        } else {
            self.place(key, range);
        }
        self.generation += 1;
        key
    }

    pub fn extend(&mut self, items: Vec<(Range<Pos>, Item)>) -> Vec<ItemKey> {
        self.reserve(items.len());
        items
            .into_iter()
            .map(|(range, item)| self.push(range, item))
            .collect()
    }

    /// Growing a large index during a single append can cost milliseconds.
    pub fn reserve(&mut self, additional: usize) {
        self.order.reserve(additional);
        self.items.reserve(additional);
        self.at.set_capacity(self.items.capacity());
        self.ranges.reserve(additional);
    }

    /// Drain the prefix once to avoid shifting the order for each removal. Drop returned items off the core.
    pub fn remove_before(&mut self, p: Pos) -> Vec<(Range<Pos>, Item)> {
        let cut = self.order.partition_point(|&k| self.start(k) < p);
        if cut == 0 {
            return Vec::new();
        }
        self.generation += 1;
        let keys: Vec<ItemKey> = self.order.drain(..cut).collect();
        let ranges: Vec<Range<Pos>> = keys.iter().map(|&k| self.range(k).unwrap_or_default()).collect();
        let intervals = keys.iter().filter_map(|&k| self.at.remove(k)).collect();
        self.ranges.remove_many(intervals);
        keys.into_iter()
            .zip(ranges)
            .filter_map(|(key, range)| Some((range, self.items.remove(key)?)))
            .collect()
    }

    /// Drain to invalidate keys the locus service may still hold. Drop the removed items off the core.
    pub fn take_all(&mut self) -> Vec<Item> {
        self.generation += 1;
        self.order.clear();
        defer_drop((std::mem::take(&mut self.ranges), std::mem::take(&mut self.at)));
        self.items.drain().map(|(_, item)| item).collect()
    }

    pub fn remove(&mut self, key: ItemKey) -> Option<(Range<Pos>, Item)> {
        let range = self.unplace(key)?;
        self.generation += 1;
        self.items.remove(key).map(|item| (range, item))
    }

    pub fn replace_all(&mut self, items: Vec<(Range<Pos>, Item)>) -> Vec<ItemKey> {
        let (keys, displaced) = self.update_all(items, Vec::new());
        drop(displaced);
        keys
    }

    /// The first claim on a current key preserves its locus, `VISITED` flag and script id.
    /// Return keys in input order and displaced items for disposal off the core.
    pub fn update_all(
        &mut self,
        items: Vec<(Range<Pos>, Item)>,
        mut reuse: Vec<Option<ItemKey>>,
    ) -> (Vec<ItemKey>, Vec<Item>) {
        self.generation += 1;
        reuse.resize(items.len(), None);
        let mut reused: SecondaryMap<ItemKey, ()> = SecondaryMap::new();
        for slot in &mut reuse {
            if let Some(k) = *slot
                && !(self.items.contains_key(k) && reused.insert(k, ()).is_none())
            {
                *slot = None;
            }
        }
        let gone: Vec<ItemKey> = self.items.keys().filter(|k| !reused.contains_key(*k)).collect();
        let budget = self.items.len() / INCREMENTAL_SHARE;
        let mut shifts = items.len() - reused.len() + gone.len();
        let mut ordered = shifts <= budget;
        let mut displaced = Vec::with_capacity(gone.len() + reused.len());
        for key in gone {
            if ordered {
                self.unplace(key);
            } else if let Some(at) = self.at.remove(key) {
                self.ranges.remove(at);
            }
            displaced.extend(self.items.remove(key));
        }
        if !ordered {
            self.order.clear();
        }
        let mut keys = Vec::with_capacity(items.len());
        for ((range, item), slot) in items.into_iter().zip(reuse) {
            let key = match slot {
                Some(key) => {
                    let parent = item.parent;
                    displaced.extend(self.renew(key, item));
                    if let Some(renewed) = self.items.get_mut(key) {
                        renewed.parent = parent;
                    }
                    if self.range(key).as_ref() != Some(&range) {
                        shifts += 1;
                        ordered &= shifts <= budget;
                        self.reposition(key, range, ordered);
                    }
                    key
                }
                None => {
                    let key = self.items.insert(item);
                    if ordered {
                        self.place(key, range);
                    } else {
                        self.place_unordered(key, range);
                    }
                    key
                }
            };
            keys.push(key);
        }
        if !ordered {
            self.order.clone_from(&keys);
            self.sort_order(0..self.order.len());
        }
        (keys, displaced)
    }

    /// Ordered input lets each search start at the previous insertion point. Return keys in input order.
    pub fn insert_many(&mut self, items: Vec<(Range<Pos>, Item)>) -> Vec<ItemKey> {
        if items.is_empty() {
            return Vec::new();
        }
        self.generation += 1;
        self.reserve(items.len());
        let mut places = Vec::with_capacity(items.len());
        let mut keys = Vec::with_capacity(items.len());
        let mut from = 0;
        for (range, item) in items {
            let new = order_key(&range);
            if places.last().is_some_and(|&(_, last)| new < last) {
                from = 0;
            }
            from = gallop(&self.order, from, |&k| self.order_key(k) <= new);
            places.push((from, new));
            let key = self.items.insert(item);
            self.place_unordered(key, range);
            keys.push(key);
        }
        self.merge_order(&places, &keys);
        keys
    }

    /// Skip stale keys and compact the order once. Drop removed items off the core.
    pub fn remove_many(&mut self, keys: &[ItemKey]) -> Vec<Item> {
        let mut doomed: Vec<(ItemKey, (Pos, Reverse<Pos>))> = keys
            .iter()
            .filter_map(|&k| Some((k, order_key(&self.range(k)?))))
            .collect();
        if doomed.is_empty() {
            return Vec::new();
        }
        self.generation += 1;
        doomed.sort_by_key(|&(_, at)| at);
        let mut places = Vec::with_capacity(doomed.len());
        let mut from = 0;
        for &(key, at) in &doomed {
            from = gallop(&self.order, from, |&k| self.order_key(k) < at);
            if let Some(offset) = self.order[from..].iter().position(|&k| k == key) {
                places.push(from + offset);
            }
        }
        places.sort_unstable();
        places.dedup();
        let old = std::mem::take(&mut self.order);
        let mut order = Vec::with_capacity(old.len() - places.len());
        let mut start = 0;
        for &at in &places {
            order.extend_from_slice(&old[start..at]);
            start = at + 1;
        }
        order.extend_from_slice(&old[start..]);
        self.order = order;
        let intervals = doomed.iter().filter_map(|&(k, _)| self.at.remove(k)).collect();
        self.ranges.remove_many(intervals);
        doomed
            .into_iter()
            .filter_map(|(key, _)| self.items.remove(key))
            .collect()
    }

    pub fn set_range(&mut self, key: ItemKey, range: Range<Pos>) -> bool {
        let Some(at) = self.position(key) else {
            return false;
        };
        if let Some(interval) = self.at.remove(key) {
            self.ranges.remove(interval);
        }
        let new = order_key(&range);
        self.place_unordered(key, range);
        self.generation += 1;
        let after_previous = at
            .checked_sub(1)
            .is_none_or(|before| self.order_key(self.order[before]) <= new);
        let before_next = self
            .order
            .get(at + 1)
            .is_none_or(|&next| new <= self.order_key(next));
        if !(after_previous && before_next) {
            self.order.remove(at);
            let place = self.order.partition_point(|&k| self.order_key(k) <= new);
            self.order.insert(place, key);
        }
        true
    }

    /// Preserve the parent and `VISITED` flag.
    pub fn renew(&mut self, key: ItemKey, mut item: Item) -> Option<Item> {
        let slot = self.items.get_mut(key)?;
        item.flags |= slot.flags & ItemFlags::VISITED;
        item.parent = slot.parent;
        self.generation += 1;
        Some(std::mem::replace(slot, item))
    }

    /// Positions refer to the old order. Keep input order for new items with identical ranges.
    fn merge_order(&mut self, places: &[(usize, (Pos, Reverse<Pos>))], keys: &[ItemKey]) {
        let mut ids: Vec<usize> = (0..keys.len()).collect();
        if !places.windows(2).all(|pair| pair[0] <= pair[1]) {
            ids.sort_by_key(|&i| places[i]);
        }
        let old = std::mem::take(&mut self.order);
        let mut order = Vec::with_capacity(old.len() + keys.len());
        let mut start = 0;
        for i in ids {
            let at = places[i].0;
            order.extend_from_slice(&old[start..at]);
            start = at;
            order.push(keys[i]);
        }
        order.extend_from_slice(&old[start..]);
        self.order = order;
    }

    pub fn clear(&mut self) {
        drop(self.take_all());
    }

    pub fn range(&self, key: ItemKey) -> Option<Range<Pos>> {
        let at = *self.at.get(key)?;
        self.ranges.get(at).map(|(range, _)| range)
    }

    /// The items in position order, with their ranges.
    pub fn iter(&self) -> impl Iterator<Item = (ItemKey, Range<Pos>, &Item)> + '_ {
        self.order
            .iter()
            .filter_map(|&k| Some((k, self.range(k)?, self.items.get(k)?)))
    }

    /// Grouping destinations needs no range lookups in the list text.
    pub(super) fn targets(&self) -> impl Iterator<Item = (ItemKey, &Target)> {
        self.targets_in(0..self.order.len())
    }

    pub(super) fn targets_in(&self, rows: Range<usize>) -> impl Iterator<Item = (ItemKey, &Target)> {
        self.order[rows]
            .iter()
            .filter_map(|&key| Some((key, self.items.get(key)?.target.as_ref()?)))
    }

    /// Prefer the innermost item. Fall back to items ending at `p` so the last line
    /// remains reachable at EOF without a trailing newline.
    pub fn at(&self, p: Pos) -> Option<ItemKey> {
        let holding = self.innermost(
            self.ranges
                .overlapping(p..p)
                .filter(|(_, range, _)| range.start <= p && p < range.end)
                .map(|(_, range, &key)| (range, key)),
        );
        holding.or_else(|| {
            let before = p.checked_sub(1)?;
            self.innermost(
                self.ranges
                    .overlapping(before..p)
                    .filter(|(_, range, _)| range.end == p)
                    .map(|(_, range, &key)| (range, key)),
            )
        })
    }

    /// A section without a heading can share its only child's range. Use ancestry to break
    /// ties so adding a parent later gives the same result as a full render.
    fn innermost(&self, found: impl Iterator<Item = (Range<Pos>, ItemKey)>) -> Option<ItemKey> {
        let mut best: Option<(Range<Pos>, ItemKey)> = None;
        for (range, key) in found {
            best = match best {
                Some((at, inner)) if order_key(&at) > order_key(&range) => Some((at, inner)),
                Some((at, inner)) if at == range && self.encloses(key, inner) => Some((at, inner)),
                _ => Some((range, key)),
            };
        }
        best.map(|(_, key)| key)
    }

    /// Section depth is a `u8`, which bounds the parent walk even if the links cycle.
    fn encloses(&self, outer: ItemKey, inner: ItemKey) -> bool {
        let mut at = self.items.get(inner).and_then(|i| i.parent);
        for _ in 0..=u8::MAX {
            match at {
                Some(parent) if parent == outer => return true,
                Some(parent) => at = self.items.get(parent).and_then(|i| i.parent),
                None => return false,
            }
        }
        false
    }

    pub fn next_after(&self, p: Pos, keep: impl FnMut(ItemKey, &Item) -> bool) -> Option<ItemKey> {
        let from = self.order.partition_point(|&k| self.start(k) <= p);
        self.find(self.order[from..].iter().copied(), keep)
    }

    pub fn prev_before(&self, p: Pos, keep: impl FnMut(ItemKey, &Item) -> bool) -> Option<ItemKey> {
        let to = self.order.partition_point(|&k| self.start(k) < p);
        self.find(self.order[..to].iter().rev().copied(), keep)
    }

    pub fn following(&self, key: ItemKey, keep: impl FnMut(ItemKey, &Item) -> bool) -> Option<ItemKey> {
        let index = self.position(key)?;
        self.find(self.order[index + 1..].iter().copied(), keep)
    }

    pub fn preceding(&self, key: ItemKey, keep: impl FnMut(ItemKey, &Item) -> bool) -> Option<ItemKey> {
        let index = self.position(key)?;
        self.find(self.order[..index].iter().rev().copied(), keep)
    }

    pub fn iter_after(&self, key: ItemKey) -> impl Iterator<Item = (ItemKey, Range<Pos>, &Item)> + '_ {
        let from = self.position(key).map_or(self.order.len(), |i| i + 1);
        self.order[from..]
            .iter()
            .filter_map(|&k| Some((k, self.range(k)?, self.items.get(k)?)))
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn first(&self, keep: impl FnMut(ItemKey, &Item) -> bool) -> Option<ItemKey> {
        self.find(self.order.iter().copied(), keep)
    }

    pub fn last(&self, keep: impl FnMut(ItemKey, &Item) -> bool) -> Option<ItemKey> {
        self.find(self.order.iter().rev().copied(), keep)
    }

    /// Keep items whose text was deleted. Their ranges collapse to a point.
    pub fn apply(&mut self, cs: &ChangeSet) {
        if self.items.is_empty() || cs.is_empty() {
            return;
        }
        self.ranges.apply(cs, |_, _| Keep::Keep);
        // The runs ascend, so each one's items are searched for from where the last one's ended.
        let mut cursor = 0;
        let mut landed: Option<Range<Pos>> = None;
        for i in 0..cs.edits().len() {
            let post = cs.post_range(i);
            match &mut landed {
                Some(run) if post.start <= run.end => run.end = post.end,
                _ => {
                    if let Some(run) = landed.replace(post) {
                        cursor = self.sort_landed(&run, cursor);
                    }
                }
            }
        }
        if let Some(run) = landed {
            self.sort_landed(&run, cursor);
        }
    }

    /// Gallop from the last run to avoid searching the whole list for each field during an abort.
    /// Include both ends of `run` because an edit can collapse items onto either boundary.
    fn sort_landed(&mut self, run: &Range<Pos>, from: usize) -> usize {
        let from = gallop(&self.order, from, |&k| self.start(k) < run.start);
        let to = gallop(&self.order, from, |&k| self.start(k) <= run.end);
        if to - from > 1 {
            self.sort_order(from..to);
        }
        to
    }

    /// Sorts `order[within]` by position (stable, so equal ranges keep their relative order).
    fn sort_order(&mut self, within: Range<usize>) {
        let mut order = std::mem::take(&mut self.order);
        order[within].sort_by_key(|&k| self.order_key(k));
        self.order = order;
    }

    fn place(&mut self, key: ItemKey, range: Range<Pos>) {
        let new = order_key(&range);
        let place = self.order.partition_point(|&k| self.order_key(k) <= new);
        self.place_unordered(key, range);
        self.order.insert(place, key);
    }

    fn place_unordered(&mut self, key: ItemKey, range: Range<Pos>) {
        let at = self.ranges.insert(range, (Gravity::Right, Gravity::Left), key);
        self.at.insert(key, at);
    }

    /// With `ordered` false the caller must rebuild the order before the next search.
    fn reposition(&mut self, key: ItemKey, range: Range<Pos>, ordered: bool) {
        if ordered {
            self.unplace(key);
            self.place(key, range);
        } else {
            if let Some(at) = self.at.remove(key) {
                self.ranges.remove(at);
            }
            self.place_unordered(key, range);
        }
    }

    fn unplace(&mut self, key: ItemKey) -> Option<Range<Pos>> {
        let index = self.position(key)?;
        self.order.remove(index);
        let at = self.at.remove(key)?;
        self.ranges.remove(at).map(|(range, _)| range)
    }

    fn find(
        &self,
        mut keys: impl Iterator<Item = ItemKey>,
        mut keep: impl FnMut(ItemKey, &Item) -> bool,
    ) -> Option<ItemKey> {
        keys.find(|&k| self.items.get(k).is_some_and(|item| keep(k, item)))
    }

    fn position(&self, key: ItemKey) -> Option<usize> {
        let ordered = order_key(&self.range(key)?);
        let from = self.order.partition_point(|&k| self.order_key(k) < ordered);
        let offset = self.order[from..].iter().position(|&k| k == key)?;
        Some(from + offset)
    }

    fn start(&self, key: ItemKey) -> Pos {
        self.range(key).map_or(0, |r| r.start)
    }

    fn order_key(&self, key: ItemKey) -> (Pos, Reverse<Pos>) {
        self.range(key).map_or((0, Reverse(0)), |r| order_key(&r))
    }
}

/// Beyond this fraction of changes, rebuilding the order costs less than shifting it.
const INCREMENTAL_SHARE: usize = 16;

/// Matching keys must form a prefix of `keys[from..]`. Return the first mismatch or the slice length.
pub(crate) fn gallop<T>(keys: &[T], from: usize, holds: impl Fn(&T) -> bool) -> usize {
    let (mut lo, mut step) = (from, 1);
    while let Some(k) = keys.get(lo) {
        if !holds(k) {
            return lo;
        }
        let next = lo.saturating_add(step);
        if keys.get(next).is_none_or(|k| !holds(k)) {
            let end = next.min(keys.len());
            return lo + 1 + keys[lo + 1..end].partition_point(&holds);
        }
        lo = next;
        step *= 2;
    }
    lo.min(keys.len())
}

fn order_key(r: &Range<Pos>) -> (Pos, Reverse<Pos>) {
    (r.start, Reverse(r.end))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(ranges: &[Range<Pos>]) -> (ItemIndex, Vec<ItemKey>) {
        let mut index = ItemIndex::default();
        let keys = ranges
            .iter()
            .map(|r| index.insert(r.clone(), Item::new(ItemKind::Match)))
            .collect();
        (index, keys)
    }

    fn any(_: ItemKey, _: &Item) -> bool {
        true
    }

    #[test]
    fn taking_every_item_leaves_the_old_keys_stale() {
        let (mut index, keys) = index(&[0..5, 5..10, 10..20]);
        let generation = index.generation();
        let taken = index.take_all();
        assert_eq!(taken.len(), 3);
        assert!(index.is_empty() && index.generation() > generation);
        let new = index.push(0..5, Item::new(ItemKind::Match));
        assert!(
            keys.iter().all(|&k| k != new && index.get(k).is_none()),
            "no old key names an item"
        );
        assert_eq!(index.at(2), Some(new));
        assert_eq!(index.iter().count(), 1);
    }

    fn listed(index: &ItemIndex) -> Vec<(ItemKey, Range<Pos>)> {
        index.iter().map(|(k, r, _)| (k, r)).collect()
    }

    fn consistent(index: &mut ItemIndex) {
        let order = listed(index);
        for pair in order.windows(2) {
            assert!(
                order_key(&pair[0].1) <= order_key(&pair[1].1),
                "the order is by position: {order:?}"
            );
            assert_eq!(index.following(pair[0].0, any), Some(pair[1].0));
            assert_eq!(index.preceding(pair[1].0, any), Some(pair[0].0));
        }
        for (key, range) in order {
            assert_eq!(
                index.remove(key).map(|(r, _)| r),
                Some(range),
                "every item can be removed"
            );
        }
        assert!(index.is_empty());
    }

    #[test]
    fn a_deletion_that_collapses_items_onto_one_start_keeps_the_order() {
        let (mut index, keys) = index(&[2..4, 3..10, 20..25]);
        let mut b = ChangeSet::builder(30);
        b.delete(0..5);
        index.apply(&b.build());
        assert_eq!(index.range(keys[0]), Some(0..0));
        assert_eq!(index.range(keys[1]), Some(0..5));
        assert_eq!(
            index.following(keys[1], any),
            Some(keys[0]),
            "the longer item comes first"
        );
        consistent(&mut index);

        let (mut index, _) = index_of(1000);
        let mut b = ChangeSet::builder(10_000);
        b.delete(5005..5025);
        index.apply(&b.build());
        consistent(&mut index);
    }

    #[test]
    fn an_insertion_at_an_empty_item_keeps_the_order() {
        let (mut index, keys) = index(&[5..10, 5..5, 0..5]);
        let mut b = ChangeSet::builder(10);
        b.insert(5, "abc");
        index.apply(&b.build());
        assert_eq!(
            index.range(keys[1]),
            Some(5..5),
            "the empty item stays before the insertion"
        );
        assert_eq!(index.range(keys[0]), Some(8..13));
        assert_eq!(index.following(keys[1], any), Some(keys[0]));
        consistent(&mut index);
    }

    fn index_of(n: usize) -> (ItemIndex, Vec<ItemKey>) {
        let ranges: Vec<Range<Pos>> = (0..n).map(|i| i * 10..i * 10 + 10).collect();
        index(&ranges)
    }

    #[test]
    fn an_update_keeps_the_keys_it_reuses_and_their_visits() {
        let (mut index, keys) = index(&[0..5, 5..10, 10..15]);
        if let Some(item) = index.get_mut(keys[1]) {
            item.flags |= ItemFlags::VISITED;
        }
        let (new, displaced) = index.update_all(
            vec![
                (0..5, Item::new(ItemKind::Entry)),
                (5..12, Item::new(ItemKind::Entry)),
                (12..20, Item::new(ItemKind::Entry)),
            ],
            vec![Some(keys[0]), Some(keys[1]), None],
        );
        assert_eq!(&new[..2], &keys[..2], "named keys are kept");
        assert_eq!(
            displaced.len(),
            3,
            "the old data of the two kept items and the removed one"
        );
        assert!(index.get(keys[2]).is_none(), "the unnamed item went");
        assert_eq!(
            index.range(keys[1]),
            Some(5..12),
            "a kept item takes its new range"
        );
        assert!(
            index
                .get(keys[1])
                .is_some_and(|i| i.flags.contains(ItemFlags::VISITED))
        );
        assert_eq!(index.get(keys[0]).map(|i| i.kind), Some(ItemKind::Entry));
        consistent(&mut index);

        let (mut index, keys) = index_of(40);
        let items = (0..40)
            .rev()
            .map(|i| (i * 20..i * 20 + 10, Item::new(ItemKind::Match)))
            .collect();
        let (new, _) = index.update_all(items, keys.iter().rev().map(|&k| Some(k)).collect());
        assert_eq!(
            new.len(),
            40,
            "every range moved: the bulk path keeps the keys too"
        );
        assert_eq!(index.first(any), Some(keys[0]));
        consistent(&mut index);

        let (mut index, keys) = index_of(40);
        let items = (0..40)
            .map(|i| {
                let range = if i == 7 { 70..75 } else { i * 10..i * 10 + 10 };
                (range, Item::new(ItemKind::Match))
            })
            .collect();
        let (new, _) = index.update_all(items, keys.iter().map(|&k| Some(k)).collect());
        assert_eq!(new, keys, "one range moved: the incremental path");
        assert_eq!(index.range(keys[7]), Some(70..75));
        consistent(&mut index);
    }

    #[test]
    fn a_splice_keeps_the_order_and_the_keys_it_does_not_touch() {
        let (mut index, keys) = index_of(100);
        let generation = index.generation();
        assert_eq!(index.remove_many(&keys[10..20]).len(), 10);
        assert!(
            index.remove_many(&keys[10..12]).is_empty(),
            "stale keys are skipped"
        );
        let entry = |r: Range<Pos>| (r, Item::new(ItemKind::Entry));
        let added = index.insert_many(vec![
            entry(100..150),
            entry(100..120),
            entry(150..200),
            entry(5_000..5_010),
        ]);
        assert_eq!(added.len(), 4);
        assert!(index.generation() > generation);
        assert_eq!(
            index.following(keys[9], any),
            Some(added[0]),
            "the enclosing new item comes first"
        );
        assert_eq!(index.following(added[0], any), Some(added[1]));
        assert_eq!(index.following(added[2], any), Some(keys[20]));
        assert_eq!(index.last(any), Some(added[3]));
        assert!(index.set_range(keys[50], 500..507), "in place");
        assert!(index.set_range(keys[60], 25..28), "past its neighbours");
        assert_eq!(index.following(keys[2], any), Some(keys[60]));
        assert!(!index.set_range(keys[10], 0..1), "a stale key");
        assert_eq!(index.len(), 94);
        consistent(&mut index);

        let (mut index, _) = index_of(10);
        let added = index.insert_many(vec![entry(95..96), entry(5..6), entry(5..6)]);
        assert_eq!(
            listed(&index)
                .iter()
                .filter(|(k, _)| added.contains(k))
                .map(|(k, _)| *k)
                .collect::<Vec<_>>(),
            vec![added[1], added[2], added[0]],
            "items out of position order are placed too, equal ones as given"
        );
        consistent(&mut index);
    }
}
