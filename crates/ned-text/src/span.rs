// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Spans carry semantic properties through edits and undo. Syntax colours stay separate.
//! Deleting inside a `read_only` run, or inserting where stickiness would make new text
//! read-only, fails unless the transaction is writable.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{FaceId, KeymapId, Payload, Pos};

use crate::anchor::Gravity;
use crate::change::{Assoc, ChangeSet};
use crate::interval::node::{self, Fate, Hooks, Tree};

/// An sRGB colour with alpha.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Parses `#rrggbb` or `#rrggbbaa`.
    pub fn from_hex(s: &str) -> Option<Self> {
        let hex = s.strip_prefix('#')?;
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let byte = |i: usize| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok();
        match hex.len() {
            6 => Some(Self::rgb(byte(0)?, byte(2)?, byte(4)?)),
            8 => Some(Self {
                r: byte(0)?,
                g: byte(2)?,
                b: byte(4)?,
                a: byte(6)?,
            }),
            _ => None,
        }
    }
}

impl fmt::Display for Rgba {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)?;
        if self.a != 255 {
            write!(f, "{:02x}", self.a)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LiteralColors {
    pub fg: Option<Rgba>,
    pub bg: Option<Rgba>,
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct SpanKeys: u16 {
        const READ_ONLY = 1;
        const INTANGIBLE = 1 << 1;
        const FACE = 1 << 2;
        const COLOR = 1 << 3;
        const KEYMAP = 1 << 4;
        const LOCAL_MAP = 1 << 5;
        const FIELD = 1 << 6;
        const DATA = 1 << 7;
    }
}

/// By default, inserted text inherits every property at the rear and none at the front.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Sticky {
    pub front: SpanKeys,
    pub rear_nonsticky: SpanKeys,
}

#[derive(Clone, Default)]
pub struct SpanProps {
    pub read_only: Option<bool>,
    /// Heads never rest inside the run.
    pub intangible: Option<bool>,
    pub face: Option<FaceId>,
    pub color: Option<LiteralColors>,
    /// A keymap at layer 750 while the primary head is in the run (section maps, buttons). While a
    /// list is being edited, its overwrite fields use layer 850 and other span keymaps are hidden.
    pub keymap: Option<KeymapId>,
    /// A local map that replaces the major chain at layer 500.
    pub local_map: Option<KeymapId>,
    pub field: Option<Arc<str>>,
    pub data: Option<Payload>,
    pub sticky: Sticky,
}

impl fmt::Debug for SpanProps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpanProps")
            .field("read_only", &self.read_only)
            .field("intangible", &self.intangible)
            .field("face", &self.face)
            .field("color", &self.color)
            .field("keymap", &self.keymap)
            .field("local_map", &self.local_map)
            .field("field", &self.field)
            .field("data", &self.data.is_some())
            .field("sticky", &self.sticky)
            .finish()
    }
}

/// Only properties in `keys` change, including their stickiness. `None` clears a property.
#[derive(Clone, Debug, Default)]
pub struct SpanPatch {
    pub keys: SpanKeys,
    pub props: SpanProps,
}

/// Patches apply in order. `set` records the inverse and `capture` records properties for redo.
#[derive(Clone, Debug, Default)]
pub struct SpanOp {
    pub(crate) patches: Vec<(Range<Pos>, SpanPatch)>,
}

impl SpanOp {
    pub fn new(r: Range<Pos>, patch: SpanPatch) -> Self {
        Self {
            patches: vec![(r, patch)],
        }
    }

    pub fn is_empty(&self) -> bool {
        self.patches.is_empty()
    }

    pub fn ranges(&self) -> impl Iterator<Item = Range<Pos>> + '_ {
        self.patches.iter().map(|(range, _)| range.clone())
    }

    pub fn append(&mut self, other: SpanOp) {
        self.patches.extend(other.patches);
    }

    /// Undo maps patches onto surviving text only. Insertions split patches and never inherit them.
    #[must_use]
    pub fn map(&self, cs: &ChangeSet) -> SpanOp {
        if cs.is_empty() {
            return self.clone();
        }
        let mut patches = Vec::with_capacity(self.patches.len());
        for (range, patch) in &self.patches {
            surviving(cs, range.clone(), |piece| patches.push((piece, patch.clone())));
        }
        SpanOp { patches }
    }
}

pub(crate) fn surviving(cs: &ChangeSet, r: Range<Pos>, mut piece: impl FnMut(Range<Pos>)) {
    let mut push = |kept: Range<Pos>| {
        let start = cs.map(kept.start, Assoc::After);
        let end = cs.map(kept.end, Assoc::Before);
        if start < end {
            piece(start..end);
        }
    };
    let edits = cs.edits();
    let mut start = r.start;
    let first = edits.partition_point(|e| e.at.end < r.start);
    for edit in &edits[first..] {
        if edit.at.start >= r.end {
            break;
        }
        // An insertion cuts the range only strictly inside it; a replacement wherever it overlaps.
        let cuts = if edit.at.is_empty() {
            r.start < edit.at.start
        } else {
            edit.at.end > r.start
        };
        if cuts {
            if edit.at.start > start {
                push(start..edit.at.start);
            }
            start = start.max(edit.at.end);
        }
    }
    if start < r.end {
        push(start..r.end);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Inherit {
    #[default]
    None,
    Sticky,
}

/// Runs are disjoint and nonempty. Touching runs with equal properties merge.
/// Start distances and lengths saturate at `u32::MAX`.
#[derive(Clone, Debug)]
pub struct SpanTree {
    /// Both edges exclude insertions. Only sticky inheritance can extend a run over new text.
    runs: Tree<Arc<SpanProps>>,
    guards: usize,
}

impl Default for SpanTree {
    fn default() -> Self {
        Self {
            runs: Tree::new(Gravity::Right, false),
            guards: 0,
        }
    }
}

impl SpanTree {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn at(&self, p: Pos) -> Option<&SpanProps> {
        let (range, loc) = self.runs.last_at_or_before(p)?;
        (p < range.end).then(|| &**self.runs.payload(loc))
    }

    /// An empty range finds the run containing its position.
    pub fn runs(&self, r: Range<Pos>) -> Runs<'_> {
        let first = match self.runs.last_at_or_before(r.start) {
            Some((range, _)) if range.end > r.start => range.start,
            _ => r.start,
        };
        Runs {
            iter: self.runs.iter_from(first),
            stop: if r.is_empty() {
                r.start.saturating_add(1)
            } else {
                r.end
            },
        }
    }

    /// Returns the inverse patch operation.
    pub fn set(&mut self, r: Range<Pos>, patch: &SpanPatch) -> SpanOp {
        if r.is_empty() || patch.keys.is_empty() {
            return SpanOp::default();
        }
        self.split_at(r.start);
        self.split_at(r.end);
        let mut inverse = Vec::new();
        let mut patched: Vec<(Range<Pos>, SpanProps)> = Vec::new();
        let mut at = r.start;
        for (run, props) in self.take_runs(r.start, r.end - 1) {
            if at < run.start {
                inverse.push((at..run.start, unpatch(None, patch.keys)));
                patched.push((at..run.start, apply_patch(None, patch)));
            }
            inverse.push((run.clone(), unpatch(Some(&props), patch.keys)));
            at = run.end;
            patched.push((run, apply_patch(Some(&props), patch)));
        }
        if at < r.end {
            inverse.push((at..r.end, unpatch(None, patch.keys)));
            patched.push((at..r.end, apply_patch(None, patch)));
        }
        for (range, props) in coalesce(patched) {
            if !is_bare(&props) {
                self.put(range, Arc::new(props));
            }
        }
        self.merge_at(r.start);
        self.merge_at(r.end);
        SpanOp { patches: inverse }
    }

    /// Redo must restore gaps as well as runs, including properties on inserted text.
    pub fn capture(&self, r: Range<Pos>) -> SpanOp {
        let mut patches = Vec::new();
        if r.is_empty() {
            return SpanOp { patches };
        }
        let mut at = r.start;
        for (run, props) in self.runs(r.clone()) {
            let run = run.start.max(r.start)..run.end.min(r.end);
            if run.is_empty() {
                continue;
            }
            if at < run.start {
                patches.push((at..run.start, unpatch(None, SpanKeys::all())));
            }
            at = run.end;
            patches.push((run, unpatch(Some(props), SpanKeys::all())));
        }
        if at < r.end {
            patches.push((at..r.end, unpatch(None, SpanKeys::all())));
        }
        SpanOp { patches }
    }

    /// Applies a recorded operation (an inverse) and returns its inverse.
    pub fn restore(&mut self, op: &SpanOp) -> SpanOp {
        let inverses: Vec<SpanOp> = op
            .patches
            .iter()
            .map(|(range, patch)| self.set(range.clone(), patch))
            .collect();
        SpanOp {
            patches: inverses.into_iter().rev().flat_map(|op| op.patches).collect(),
        }
    }

    /// The runs of `r` without the properties in `exclude`, clipped to `r` and relative to `r.start`.
    pub fn extract(&self, r: Range<Pos>, exclude: SpanKeys) -> Vec<(Range<Pos>, SpanProps)> {
        if r.is_empty() {
            return Vec::new();
        }
        self.runs(r.clone())
            .filter_map(|(run, props)| {
                let kept = select(props, keys_of(props) - exclude);
                let start = run.start.max(r.start) - r.start;
                let end = run.end.min(r.end) - r.start;
                (start < end && !is_bare(&kept)).then_some((start..end, kept))
            })
            .collect()
    }

    /// Read-only or intangible text and fields require guard checks.
    pub fn has_guards(&self) -> bool {
        self.guards > 0
    }

    /// With sticky inheritance, front-sticky properties on the right override rear-sticky ones on the left.
    pub fn apply(&mut self, cs: &ChangeSet, inherit: Inherit) {
        node::for_each_edit(cs, |(s, e, ins)| {
            if inherit == Inherit::Sticky
                && ins > 0
                && let Some(at_end) = self.grows_by_inheriting(s, e)
            {
                for taken in self.runs.edit((s, e, ins), &mut Shrink) {
                    self.forget(&taken.payload);
                }
                if at_end && let Some((run, loc)) = self.runs.last_at_or_before(s) {
                    self.runs.set_len(loc, run.len() + ins);
                }
                return;
            }
            // Split before mapping so inserted text only gets properties through inheritance.
            if self
                .runs
                .last_at_or_before(s)
                .is_some_and(|(run, _)| run.start < s && e < run.end)
            {
                self.split_at(s);
            }
            for taken in self.runs.edit((s, e, ins), &mut Shrink) {
                self.forget(&taken.payload);
            }
            if inherit == Inherit::Sticky && ins > 0 {
                self.inherit(s..s + ins);
            } else if ins == 0 {
                self.merge_at(s);
            }
        });
    }

    /// If inheritance leaves the run unchanged, skip splitting and remerging it.
    /// `Some(true)` means insertion at its end, `Some(false)` an edit inside it.
    fn grows_by_inheriting(&self, s: Pos, e: Pos) -> Option<bool> {
        let (run, loc) = self.runs.last_at_or_before(s)?;
        let props = &**self.runs.payload(loc);
        // The run found is the last starting at or before `s`: when it ends at `s`, no run follows there.
        let (after, at_end) = if run.start < s && e < run.end {
            (Some(props), false)
        } else if run.start < s && run.end == s && s == e {
            (None, true)
        } else {
            return None;
        };
        let mut inherited = select(props, keys_of(props) - props.sticky.rear_nonsticky);
        if let Some(after) = after {
            inherited = overlay(inherited, after, keys_of(after) & after.sticky.front);
        }
        same(&inherited, props).then_some(at_end)
    }

    fn inherit(&mut self, inserted: Range<Pos>) {
        let props = {
            let before = inserted.start.checked_sub(1).and_then(|p| self.at(p));
            let after = self.at(inserted.end);
            let mut props = match (before, after) {
                (Some(before), _) => select(before, keys_of(before) - before.sticky.rear_nonsticky),
                (None, Some(after)) => select(after, SpanKeys::empty()),
                (None, None) => return,
            };
            if let Some(after) = after {
                props = overlay(props, after, keys_of(after) & after.sticky.front);
            }
            props
        };
        if !is_bare(&props) {
            self.put(inserted.clone(), Arc::new(props));
            self.merge_at(inserted.start);
            self.merge_at(inserted.end);
        }
    }

    fn split_at(&mut self, p: Pos) {
        let Some((run, loc)) = self.runs.last_at_or_before(p) else {
            return;
        };
        if run.start < p && p < run.end {
            let props = Arc::clone(self.runs.payload(loc));
            self.runs.set_len(loc, p - run.start);
            self.put(p..run.end, props);
        }
    }

    fn merge_at(&mut self, p: Pos) {
        let Some((left, left_loc)) = p.checked_sub(1).and_then(|q| self.runs.last_at_or_before(q)) else {
            return;
        };
        let right = self
            .runs
            .iter_from(p)
            .next()
            .filter(|(run, _, props)| {
                left.end == p && run.start == p && same(self.runs.payload(left_loc), props)
            })
            .map(|(run, loc, _)| (run.end, loc));
        if let Some((end, right_loc)) = right {
            self.runs.set_len(left_loc, end - left.start);
            let (_, props) = self.runs.remove(right_loc);
            self.forget(&props);
        }
    }

    fn put(&mut self, r: Range<Pos>, props: Arc<SpanProps>) {
        if guarded(&props) {
            self.guards += 1;
        }
        self.runs.insert(r.start, r.len(), props);
    }

    fn take_runs(&mut self, from: Pos, to: Pos) -> Vec<(Range<Pos>, Arc<SpanProps>)> {
        let taken = self.runs.remove_starting_in(from, to, |_, _| true);
        for (_, props) in &taken {
            self.forget(props);
        }
        taken
    }

    fn forget(&mut self, props: &SpanProps) {
        if guarded(props) {
            self.guards -= 1;
        }
    }
}

struct Shrink;

impl Hooks<Arc<SpanProps>> for Shrink {
    fn end_gravity(&self, _: &Arc<SpanProps>, _: Gravity) -> Gravity {
        Gravity::Left
    }

    fn fate(&mut self, _: &Arc<SpanProps>, _: Range<Pos>, new: Range<Pos>, _: &Range<Pos>) -> Fate {
        if new.is_empty() { Fate::Remove } else { Fate::Keep }
    }

    /// Runs are never empty.
    fn shift_at_end(&self) -> bool {
        true
    }
}

fn coalesce(pieces: Vec<(Range<Pos>, SpanProps)>) -> Vec<(Range<Pos>, SpanProps)> {
    let mut merged: Vec<(Range<Pos>, SpanProps)> = Vec::with_capacity(pieces.len());
    for (range, props) in pieces {
        match merged.last_mut() {
            Some(last) if last.0.end == range.start && same(&last.1, &props) => last.0.end = range.end,
            _ => merged.push((range, props)),
        }
    }
    merged
}

#[derive(Debug)]
pub struct Runs<'a> {
    iter: node::Iter<'a, Arc<SpanProps>>,
    stop: Pos,
}

impl<'a> Iterator for Runs<'a> {
    type Item = (Range<Pos>, &'a SpanProps);

    fn next(&mut self) -> Option<Self::Item> {
        let (range, _, props) = self.iter.next()?;
        (range.start < self.stop).then(|| (range, &**props))
    }
}

pub(crate) fn keys_of(p: &SpanProps) -> SpanKeys {
    let mut keys = SpanKeys::empty();
    keys.set(SpanKeys::READ_ONLY, p.read_only.is_some());
    keys.set(SpanKeys::INTANGIBLE, p.intangible.is_some());
    keys.set(SpanKeys::FACE, p.face.is_some());
    keys.set(SpanKeys::COLOR, p.color.is_some());
    keys.set(SpanKeys::KEYMAP, p.keymap.is_some());
    keys.set(SpanKeys::LOCAL_MAP, p.local_map.is_some());
    keys.set(SpanKeys::FIELD, p.field.is_some());
    keys.set(SpanKeys::DATA, p.data.is_some());
    keys
}

/// The properties of `p` in `keys`, with all of `p`'s stickiness.
pub(crate) fn select(p: &SpanProps, keys: SpanKeys) -> SpanProps {
    overlay(
        SpanProps {
            sticky: p.sticky,
            ..SpanProps::default()
        },
        p,
        keys,
    )
}

pub(crate) fn overlay(mut base: SpanProps, top: &SpanProps, keys: SpanKeys) -> SpanProps {
    let sticky = &mut base.sticky;
    sticky.front = (sticky.front - keys) | (top.sticky.front & keys);
    sticky.rear_nonsticky = (sticky.rear_nonsticky - keys) | (top.sticky.rear_nonsticky & keys);
    if keys.contains(SpanKeys::READ_ONLY) {
        base.read_only = top.read_only;
    }
    if keys.contains(SpanKeys::INTANGIBLE) {
        base.intangible = top.intangible;
    }
    if keys.contains(SpanKeys::FACE) {
        base.face = top.face;
    }
    if keys.contains(SpanKeys::COLOR) {
        base.color = top.color;
    }
    if keys.contains(SpanKeys::KEYMAP) {
        base.keymap = top.keymap;
    }
    if keys.contains(SpanKeys::LOCAL_MAP) {
        base.local_map = top.local_map;
    }
    if keys.contains(SpanKeys::FIELD) {
        base.field.clone_from(&top.field);
    }
    if keys.contains(SpanKeys::DATA) {
        base.data.clone_from(&top.data);
    }
    base
}

pub(crate) fn apply_patch(old: Option<&SpanProps>, patch: &SpanPatch) -> SpanProps {
    overlay(old.cloned().unwrap_or_default(), &patch.props, patch.keys)
}

pub(crate) fn unpatch(old: Option<&SpanProps>, keys: SpanKeys) -> SpanPatch {
    let old = old.cloned().unwrap_or_default();
    SpanPatch {
        keys,
        props: select(&old, keys),
    }
}

/// Stickiness alone has no effect.
pub(crate) fn is_bare(p: &SpanProps) -> bool {
    keys_of(p).is_empty()
}

pub(crate) fn guarded(p: &SpanProps) -> bool {
    p.read_only == Some(true) || p.intangible == Some(true) || p.field.is_some()
}

/// Whether two property sets are the same (payloads by identity).
pub(crate) fn same(a: &SpanProps, b: &SpanProps) -> bool {
    let data = match (&a.data, &b.data) {
        (None, None) => true,
        (Some(x), Some(y)) => Arc::ptr_eq(x, y),
        _ => false,
    };
    data && a.read_only == b.read_only
        && a.intangible == b.intangible
        && a.face == b.face
        && a.color == b.color
        && a.keymap == b.keymap
        && a.local_map == b.local_map
        && a.field == b.field
        && a.sticky == b.sticky
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face(id: u32) -> SpanPatch {
        SpanPatch {
            keys: SpanKeys::FACE,
            props: SpanProps {
                face: Some(FaceId(id)),
                ..SpanProps::default()
            },
        }
    }

    fn faces(tree: &SpanTree, r: Range<Pos>) -> Vec<(Range<Pos>, Option<u32>)> {
        tree.runs(r)
            .map(|(range, p)| (range, p.face.map(|f| f.0)))
            .collect()
    }

    fn insert(len: usize, at: Pos, text: &str) -> ChangeSet {
        let mut b = ChangeSet::builder(len);
        b.insert(at, text);
        b.build()
    }

    #[test]
    fn a_change_that_grows_late_and_shrinks_early_keeps_the_last_run_near_4_gib() {
        let max = u32::MAX as usize;
        if usize::BITS <= u32::BITS {
            return;
        }
        let mut tree = SpanTree::new();
        tree.set(4..5, &face(1));
        tree.set(max - 1..max, &face(2));
        let mut b = ChangeSet::builder(max);
        b.delete(0..2);
        b.replace(4..5, "abc");
        tree.apply(&b.build(), Inherit::None);
        assert_eq!(faces(&tree, max - 4..max), [(max - 1..max, Some(2))]);
    }

    #[test]
    fn extracting_an_empty_or_reversed_range_takes_no_properties() {
        let mut tree = SpanTree::new();
        let mut model = crate::naive::span::Spans::new();
        tree.set(2..6, &face(1));
        model.set(2..6, &face(1));
        for end in [4, 2] {
            assert!(tree.extract(4..end, SpanKeys::empty()).is_empty());
            assert!(model.extract(4..end, SpanKeys::empty()).is_empty());
        }
    }

    #[test]
    fn a_capture_sets_its_range_back_to_what_it_holds() {
        let mut tree = SpanTree::new();
        tree.set(2..6, &face(1));
        tree.set(8..9, &face(2));
        let kept = tree.capture(4..10);
        assert_eq!(kept.ranges().collect::<Vec<_>>(), [4..6, 6..8, 8..9, 9..10]);
        tree.set(0..12, &face(3));
        tree.restore(&kept);
        assert_eq!(
            faces(&tree, 0..12),
            [
                (0..4, Some(3)),
                (4..6, Some(1)),
                (8..9, Some(2)),
                (10..12, Some(3))
            ],
            "the captured range is as it was, the gaps bare, the rest untouched"
        );
        assert!(tree.capture(5..5).is_empty());
        let mut both = tree.capture(0..1);
        both.append(tree.capture(11..12));
        assert_eq!(both.ranges().collect::<Vec<_>>(), [0..1, 11..12]);
    }

    #[test]
    fn deletions_shrink_runs_and_guards_are_reported() {
        let mut tree = SpanTree::new();
        tree.set(
            2..6,
            &SpanPatch {
                keys: SpanKeys::READ_ONLY,
                props: SpanProps {
                    read_only: Some(true),
                    ..SpanProps::default()
                },
            },
        );
        assert!(tree.has_guards());
        assert_eq!(tree.at(2).and_then(|p| p.read_only), Some(true));
        assert!(tree.at(6).is_none());
        let mut b = ChangeSet::builder(10);
        b.delete(1..4);
        tree.apply(&b.build(), Inherit::None);
        assert_eq!(
            tree.runs(0..7).map(|(r, _)| (r.start, r.end)).collect::<Vec<_>>(),
            [(1, 3)]
        );
        let killed = tree.extract(0..2, SpanKeys::empty());
        assert_eq!(
            killed.iter().map(|(r, _)| (r.start, r.end)).collect::<Vec<_>>(),
            [(1, 2)]
        );
        assert!(
            tree.extract(0..7, SpanKeys::READ_ONLY).is_empty(),
            "excluded properties stay behind"
        );
    }

    #[test]
    fn a_patch_changes_the_stickiness_of_its_own_properties_only() {
        let mut tree = SpanTree::new();
        let guarded = Sticky {
            front: SpanKeys::READ_ONLY,
            rear_nonsticky: SpanKeys::READ_ONLY,
        };
        let prompt = SpanPatch {
            keys: SpanKeys::READ_ONLY,
            props: SpanProps {
                read_only: Some(true),
                sticky: guarded,
                ..SpanProps::default()
            },
        };
        tree.set(0..5, &prompt);
        let undo_face = tree.set(0..5, &face(1));
        assert_eq!(
            tree.at(0).map(|p| p.sticky),
            Some(guarded),
            "a face over a read-only prompt"
        );
        tree.apply(&insert(5, 5, "typed"), Inherit::Sticky);
        assert_eq!(
            tree.at(5).and_then(|p| p.read_only),
            None,
            "text typed after the prompt is not read-only"
        );
        assert_eq!(tree.at(5).and_then(|p| p.face), Some(FaceId(1)));
        tree.restore(&undo_face);
        assert_eq!(tree.at(0).map(|p| (p.face, p.sticky)), Some((None, guarded)));
    }

    #[test]
    fn mapped_ops_cover_the_text_they_covered() {
        let mut tree = SpanTree::new();
        let clear = tree.set(5..8, &face(1));
        let mut b = ChangeSet::builder(10);
        b.delete(0..3);
        b.insert(6, "xy");
        let moved = clear.map(&b.build());
        let ranges: Vec<_> = moved.patches.iter().map(|(r, _)| r.clone()).collect();
        assert_eq!(
            ranges,
            [2..3, 5..7],
            "shifted by the deletion, cut around the insertion"
        );
        let mut b = ChangeSet::builder(10);
        b.delete(4..9);
        assert!(clear.map(&b.build()).is_empty(), "the text is gone");
        assert_eq!(clear.map(&ChangeSet::empty(10)).patches.len(), 1);
    }
}
