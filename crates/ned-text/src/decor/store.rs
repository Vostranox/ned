// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Decorations stay out of undo and are never copied with text. Each namespace has a layer
//! per scope so queries can skip other views. Layout and paint track separate epochs.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Range;
use std::vec;

use ned_base::{DecorId, FaceId, NamespaceId, Payload, Pos, ViewId};
use slotmap::SlotMap;

use super::kind::DecorKind;
use crate::anchor::Gravity;
use crate::change::ChangeSet;
use crate::interval::bulk::{REBUILD_SHARE, merge};
use crate::interval::node::{Fate, Hooks, NodeId, Tree};
use crate::interval::{self, IKey, IntervalTree, Keep, Owner, Sides};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DecorScope {
    #[default]
    Buffer,
    View(ViewId),
}

#[derive(Clone)]
pub struct Decoration {
    /// Use the range returned by the query after edits. This field holds the original range
    /// or `0..0` for a packed highlight shared by multiple ranges.
    pub range: Range<Pos>,
    pub kind: DecorKind,
    /// Higher priorities draw over lower ones.
    pub priority: i32,
    pub scope: DecorScope,
    pub gravity: (Gravity, Gravity),
    /// Whether it disappears when an edit empties its range.
    pub evaporate: bool,
    pub data: Option<Payload>,
}

impl Decoration {
    /// Edge insertions stay outside the highlight. It disappears when emptied.
    pub fn highlight(range: Range<Pos>, face: FaceId) -> Decoration {
        Decoration {
            range,
            kind: DecorKind::Highlight { face },
            priority: 0,
            scope: DecorScope::Buffer,
            gravity: (Gravity::Right, Gravity::Left),
            evaporate: true,
            data: None,
        }
    }
}

impl fmt::Debug for Decoration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoration")
            .field("range", &self.range)
            .field("kind", &self.kind)
            .field("priority", &self.priority)
            .field("scope", &self.scope)
            .field("gravity", &self.gravity)
            .field("evaporate", &self.evaporate)
            .field("data", &self.data.is_some())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DecorLayer {
    Doc,
    Paint,
    #[default]
    All,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DecorFilter {
    /// `None` excludes all view-scoped decorations.
    pub view: Option<ViewId>,
    pub layer: DecorLayer,
    pub namespaces: Option<Vec<NamespaceId>>,
}

/// Higher ranks win priority ties. Unlisted namespaces rank by id.
pub type NamespaceRanks = std::sync::Arc<[i32]>;

/// Positions and lengths saturate at 32 bits.
#[derive(Clone, Default)]
pub struct DecorStore {
    namespaces: BTreeMap<NamespaceId, Namespace>,
    ranks: Option<NamespaceRanks>,
    ids: SlotMap<DecorId, Located>,
    packed: usize,
    doc_epoch: u64,
    paint_epoch: u64,
    next_seq: u64,
}

pub struct PreparedHighlights(Packed);

impl PreparedHighlights {
    pub fn new(ranges: Vec<Range<Pos>>, face: FaceId) -> Self {
        let mut packed = Packed::default();
        let template = Decoration::highlight(0..0, face);
        let id = packed.template(&template).unwrap_or_default();
        packed.place(
            ranges
                .into_iter()
                .enumerate()
                .map(|(i, range)| {
                    let side = interval::side(&range, template.gravity);
                    (range, Word::new(i as u64, id), side)
                })
                .collect(),
        );
        Self(packed)
    }
}

#[derive(Clone, Copy, Debug)]
struct Located {
    ns: NamespaceId,
    scope: DecorScope,
    key: IKey,
}

#[derive(Clone, Default)]
struct Namespace {
    hidden: bool,
    layers: Vec<Layer>,
}

impl Namespace {
    fn drop_empty_layers(&mut self) -> bool {
        self.layers
            .retain(|layer| !layer.full.is_empty() || layer.packed.len() > 0);
        !self.layers.is_empty()
    }

    fn layer_index(&mut self, scope: DecorScope) -> usize {
        match self.layers.iter().position(|layer| layer.scope == scope) {
            Some(i) => i,
            None => {
                self.layers.push(Layer {
                    scope,
                    full: IntervalTree::new(),
                    packed: Packed::default(),
                });
                self.layers.len() - 1
            }
        }
    }
}

struct Swap {
    doomed: Vec<IKey>,
    full: Vec<(Range<Pos>, (Gravity, Gravity), Stored)>,
    packed: Vec<(Range<Pos>, Word, Gravity)>,
}

impl Swap {
    fn new(doomed: Vec<IKey>) -> Self {
        Self {
            doomed,
            full: Vec::new(),
            packed: Vec::new(),
        }
    }
}

#[derive(Clone)]
struct Layer {
    scope: DecorScope,
    full: IntervalTree<Stored>,
    packed: Packed,
}

#[derive(Clone)]
struct Stored {
    id: DecorId,
    seq: u64,
    deco: Decoration,
}

#[derive(Clone, Copy, Debug, Default)]
struct Touched {
    doc: bool,
    paint: bool,
}

impl Touched {
    fn kind(&mut self, kind: &DecorKind) {
        if kind.moves_rows() {
            self.doc = true;
        } else {
            self.paint = true;
        }
    }
}

impl fmt::Debug for DecorStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecorStore")
            .field("namespaces", &self.namespaces.len())
            .field("decorations", &self.len())
            .field("doc_epoch", &self.doc_epoch)
            .field("paint_epoch", &self.paint_epoch)
            .finish()
    }
}

impl DecorStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace fully contained ranges across all scopes, or the whole namespace for `None`.
    pub fn replace(&mut self, ns: NamespaceId, within: Option<Range<Pos>>, d: Vec<Decoration>) {
        self.swap_in(ns, Some(within.as_ref()), d);
    }

    pub fn install_highlights(&mut self, ns: NamespaceId, highlights: PreparedHighlights) {
        self.replace(ns, None, Vec::new());
        let count = highlights.0.len();
        if count != 0 {
            self.packed += count;
            self.next_seq = self.next_seq.max(count as u64);
            self.layer_mut(ns, DecorScope::Buffer).packed = highlights.0;
            self.paint_epoch += 1;
        }
    }

    pub fn extend(&mut self, ns: NamespaceId, d: Vec<Decoration>) {
        self.swap_in(ns, None, d);
    }

    /// `Some(None)` replaces everything. `None` only appends.
    fn swap_in(&mut self, ns: NamespaceId, within: Option<Option<&Range<Pos>>>, d: Vec<Decoration>) {
        let mut touched = Touched::default();
        let namespace = self.namespaces.entry(ns).or_default();
        let mut swaps: Vec<Swap> = Vec::with_capacity(namespace.layers.len());
        for layer in &mut namespace.layers {
            let Some(within) = within else {
                swaps.push(Swap::new(Vec::new()));
                continue;
            };
            swaps.push(Swap::new(layer.full.keys_inside(within)));
            let removed = layer.packed.remove_inside(within);
            self.packed -= removed;
            touched.paint |= removed > 0;
        }
        // Consecutive decorations nearly always share a scope: look its layer up once per run.
        let mut last: Option<(DecorScope, usize)> = None;
        for deco in d {
            touched.kind(&deco.kind);
            let seq = self.next_seq;
            self.next_seq += 1;
            let i = match last {
                Some((scope, i)) if scope == deco.scope => i,
                _ => {
                    let i = namespace.layer_index(deco.scope);
                    if i == swaps.len() {
                        swaps.push(Swap::new(Vec::new()));
                    }
                    last = Some((deco.scope, i));
                    i
                }
            };
            let layer = &mut namespace.layers[i];
            if Packed::fits(&deco, seq)
                && let Some(template) = layer.packed.template(&deco)
            {
                let range = deco.range.start..deco.range.end.max(deco.range.start);
                let side = interval::side(&range, deco.gravity);
                swaps[i].packed.push((range, Word::new(seq, template), side));
                continue;
            }
            let id = self.ids.insert(Located {
                ns,
                scope: deco.scope,
                key: IKey::default(),
            });
            swaps[i]
                .full
                .push((deco.range.clone(), deco.gravity, Stored { id, seq, deco }));
        }
        for (layer, swap) in namespace.layers.iter_mut().zip(swaps) {
            let ids: Vec<DecorId> = swap.full.iter().map(|(_, _, stored)| stored.id).collect();
            let (removed, keys) = layer.full.swap(swap.doomed, swap.full);
            for stored in removed {
                self.ids.remove(stored.id);
                touched.kind(&stored.deco.kind);
            }
            for (id, key) in ids.into_iter().zip(keys) {
                if let Some(at) = self.ids.get_mut(id) {
                    at.key = key;
                }
            }
            self.packed += swap.packed.len();
            layer.packed.place(swap.packed);
        }
        self.drop_empty_layers(ns);
        self.bump(touched);
    }

    pub fn add(&mut self, ns: NamespaceId, d: Decoration) -> DecorId {
        let mut touched = Touched::default();
        touched.kind(&d.kind);
        self.bump(touched);
        let seq = self.next_seq;
        self.next_seq += 1;
        self.insert_full(ns, d, seq)
    }

    pub fn remove(&mut self, ns: NamespaceId, id: DecorId) {
        let Some(&at) = self.ids.get(id) else {
            return;
        };
        if at.ns != ns {
            return;
        }
        self.ids.remove(id);
        let removed = self
            .namespaces
            .get_mut(&ns)
            .and_then(|namespace| namespace.layers.iter_mut().find(|layer| layer.scope == at.scope))
            .and_then(|layer| layer.full.remove(at.key));
        if let Some((_, stored)) = removed {
            let mut touched = Touched::default();
            touched.kind(&stored.deco.kind);
            self.bump(touched);
        }
        self.drop_empty_layers(ns);
    }

    pub fn get(&self, id: DecorId) -> Option<(Range<Pos>, NamespaceId, &Decoration)> {
        let at = self.ids.get(id)?;
        let (range, stored) = self.layer(at.ns, at.scope)?.full.get(at.key)?;
        Some((range, at.ns, &stored.deco))
    }

    /// Changes whether queries include this namespace. Hidden ranges still follow edits.
    /// An empty namespace has no visibility state.
    pub fn set_visible(&mut self, ns: NamespaceId, visible: bool) {
        if let Some(namespace) = self.namespaces.get_mut(&ns)
            && namespace.hidden == visible
        {
            namespace.hidden = !visible;
            // A layer with only packed highlights can skip layout invalidation.
            if namespace.layers.iter().any(|layer| !layer.full.is_empty()) {
                self.doc_epoch += 1;
            }
            self.paint_epoch += 1;
        }
    }

    pub fn set_ranks(&mut self, ranks: NamespaceRanks) {
        if self.ranks.as_deref() != Some(&*ranks) {
            self.ranks = Some(ranks);
            self.doc_epoch += 1;
            self.paint_epoch += 1;
        }
    }

    fn rank(&self, ns: NamespaceId) -> i64 {
        let own = usize::try_from(ns.0)
            .ok()
            .and_then(|i| self.ranks.as_ref()?.get(i).copied());
        own.map_or(i64::from(ns.0), i64::from)
    }

    /// Draw in order of priority, namespace rank, namespace id, range start and insertion sequence.
    pub fn query(&self, r: Range<Pos>, f: &DecorFilter) -> DecorIter<'_> {
        let mut found: Vec<Found<'_>> = Vec::new();
        for (&ns, namespace) in &self.namespaces {
            if namespace.hidden || f.namespaces.as_ref().is_some_and(|wanted| !wanted.contains(&ns)) {
                continue;
            }
            for layer in namespace.layers.iter().filter(|layer| visible(layer.scope, f)) {
                layer.full.for_each_overlapping(&r, |range, stored| {
                    if f.passes(&stored.deco) {
                        found.push(Found {
                            range,
                            ns,
                            id: Some(stored.id),
                            seq: stored.seq,
                            deco: &stored.deco,
                        });
                    }
                });
                if f.layer != DecorLayer::Doc {
                    layer.packed.overlapping(&r, |range, seq, deco| {
                        found.push(Found {
                            range,
                            ns,
                            id: None,
                            seq,
                            deco,
                        });
                    });
                }
            }
        }
        found.sort_unstable_by_key(|found| {
            (
                found.deco.priority,
                self.rank(found.ns),
                found.ns,
                found.range.start,
                found.seq,
            )
        });
        DecorIter {
            items: found.into_iter(),
        }
    }

    /// Whether deleting this range would remove any decoration. Edits also affect hidden
    /// namespaces and layers belonging to other views.
    pub fn evaporates_within(&self, r: &Range<Pos>) -> bool {
        self.namespaces.values().flat_map(|ns| &ns.layers).any(|layer| {
            let mut found = false;
            let mut check = |range: Range<Pos>, d: &Decoration| {
                found |= d.evaporate && !range.is_empty() && r.start <= range.start && range.end <= r.end;
            };
            layer
                .full
                .for_each_overlapping(r, |range, stored| check(range, &stored.deco));
            layer.packed.overlapping(r, |range, _, deco| check(range, deco));
            found
        })
    }

    /// Check the old text while a final LF is still distinguishable from plain EOF.
    /// Removing whole rows can leave the preceding line break at the same boundary.
    pub fn joined_folds(&self, text: &crate::Text, cs: &ChangeSet) -> Vec<(NamespaceId, DecorId)> {
        let mut gone = Vec::new();
        let after_lf = |at: Pos| at > 0 && text.rope().byte(at - 1) == b'\n';
        for edit in cs.edits().iter().filter(|e| !e.at.is_empty()) {
            if edit.text.ends_with('\n') || (edit.text.is_empty() && after_lf(edit.at.start)) {
                continue;
            }
            for (&ns, namespace) in &self.namespaces {
                for layer in &namespace.layers {
                    layer.full.for_each_overlapping(&edit.at, |range, stored| {
                        if stored.deco.evaporate
                            && matches!(stored.deco.kind, DecorKind::Fold { .. })
                            && range.end <= edit.at.end
                            && after_lf(range.end)
                        {
                            gone.push((ns, stored.id));
                        }
                    });
                }
            }
        }
        gone
    }

    /// Only removals bump epochs here. Shifting a decoration with its text does not.
    pub fn apply(&mut self, cs: &ChangeSet) {
        if cs.is_empty() {
            return;
        }
        let mut touched = Touched::default();
        let mut gone = Vec::new();
        for namespace in self.namespaces.values_mut() {
            for layer in &mut namespace.layers {
                // A fold starts just past its heading's break. Remove it with the break before
                // the editor settles cursors against the surviving hidden ranges.
                if !layer.full.is_empty() {
                    let first = gone.len();
                    for edit in cs.edits().iter().filter(|e| !e.at.is_empty()) {
                        let starts = edit.at.start + 1..edit.at.end + 1;
                        layer.full.for_each_overlapping(&starts, |range, stored| {
                            if starts.contains(&range.start)
                                && stored.deco.evaporate
                                && matches!(stored.deco.kind, DecorKind::Fold { .. })
                            {
                                gone.push(stored.id);
                                touched.kind(&stored.deco.kind);
                            }
                        });
                    }
                    for id in &gone[first..] {
                        if let Some(at) = self.ids.get(*id) {
                            layer.full.remove(at.key);
                        }
                    }
                }
                layer.full.apply(cs, |_, stored| {
                    if stored.deco.evaporate {
                        gone.push(stored.id);
                        touched.kind(&stored.deco.kind);
                        Keep::Remove
                    } else {
                        Keep::Keep
                    }
                });
                let evaporated = layer.packed.apply(cs);
                self.packed -= evaporated;
                touched.paint |= evaporated > 0;
            }
        }
        for id in gone {
            self.ids.remove(id);
        }
        if touched.doc || touched.paint {
            self.namespaces
                .retain(|_, namespace| namespace.drop_empty_layers());
        }
        self.bump(touched);
    }

    pub fn forget_view(&mut self, view: ViewId) {
        let scope = DecorScope::View(view);
        let mut touched = Touched::default();
        self.namespaces.retain(|_, namespace| {
            let Some(i) = namespace.layers.iter().position(|layer| layer.scope == scope) else {
                return true;
            };
            let layer = namespace.layers.swap_remove(i);
            for stored in layer.full.overlapping(0..Pos::MAX).map(|(_, _, stored)| stored) {
                self.ids.remove(stored.id);
                touched.kind(&stored.deco.kind);
            }
            let packed = layer.packed.len();
            self.packed -= packed;
            touched.paint |= packed > 0;
            ned_base::reaper::defer_drop(layer);
            !namespace.layers.is_empty()
        });
        self.bump(touched);
    }

    pub fn len(&self) -> usize {
        self.ids.len() + self.packed
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn doc_epoch(&self) -> u64 {
        self.doc_epoch
    }

    pub fn paint_epoch(&self) -> u64 {
        self.paint_epoch
    }

    fn insert_full(&mut self, ns: NamespaceId, d: Decoration, seq: u64) -> DecorId {
        let scope = d.scope;
        let id = self.ids.insert(Located {
            ns,
            scope,
            key: IKey::default(),
        });
        let key =
            self.layer_mut(ns, scope)
                .full
                .insert(d.range.clone(), d.gravity, Stored { id, seq, deco: d });
        if let Some(at) = self.ids.get_mut(id) {
            at.key = key;
        }
        id
    }

    fn layer(&self, ns: NamespaceId, scope: DecorScope) -> Option<&Layer> {
        self.namespaces
            .get(&ns)?
            .layers
            .iter()
            .find(|layer| layer.scope == scope)
    }

    fn layer_mut(&mut self, ns: NamespaceId, scope: DecorScope) -> &mut Layer {
        let namespace = self.namespaces.entry(ns).or_default();
        let i = namespace.layer_index(scope);
        &mut namespace.layers[i]
    }

    fn drop_empty_layers(&mut self, ns: NamespaceId) {
        if let Some(namespace) = self.namespaces.get_mut(&ns)
            && !namespace.drop_empty_layers()
        {
            self.namespaces.remove(&ns);
        }
    }

    fn bump(&mut self, touched: Touched) {
        if touched.doc {
            self.doc_epoch += 1;
        }
        if touched.paint {
            self.paint_epoch += 1;
        }
    }
}

fn visible(scope: DecorScope, f: &DecorFilter) -> bool {
    match scope {
        DecorScope::Buffer => true,
        DecorScope::View(view) => f.view == Some(view),
    }
}

struct Found<'a> {
    range: Range<Pos>,
    ns: NamespaceId,
    id: Option<DecorId>,
    seq: u64,
    deco: &'a Decoration,
}

impl DecorFilter {
    /// Whether `d` passes the filter's view and layer (namespaces are checked per tree).
    pub fn passes(&self, d: &Decoration) -> bool {
        let layer = match self.layer {
            DecorLayer::All => true,
            DecorLayer::Doc => d.kind.moves_rows(),
            DecorLayer::Paint => !d.kind.moves_rows(),
        };
        visible(d.scope, self) && layer
    }
}

pub struct DecorIter<'a> {
    items: vec::IntoIter<Found<'a>>,
}

impl fmt::Debug for DecorIter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecorIter")
            .field("remaining", &self.items.len())
            .finish()
    }
}

impl<'a> DecorIter<'a> {
    /// Packed highlights have no id.
    pub fn with_ids(
        self,
    ) -> impl Iterator<Item = (Range<Pos>, NamespaceId, Option<DecorId>, &'a Decoration)> {
        self.items
            .map(|found| (found.range, found.ns, found.id, found.deco))
    }
}

impl<'a> Iterator for DecorIter<'a> {
    type Item = (Range<Pos>, NamespaceId, &'a Decoration);

    fn next(&mut self) -> Option<Self::Item> {
        self.items.next().map(|found| (found.range, found.ns, found.deco))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.items.size_hint()
    }
}

/// Plain highlights share templates until the layer empties. A sequence or template index
/// that overflows [`Word`] forces the highlight into the tree with ids.
#[derive(Clone, Default)]
struct Packed {
    sides: Option<Sides<Word>>,
    templates: Vec<Decoration>,
    index: HashMap<TemplateKey, u16, BuildHasherDefault<KeyHasher>>,
}

/// Bulk replacement hashes one small integer tuple per highlight.
#[derive(Clone, Copy, Debug, Default)]
struct KeyHasher(u64);

impl KeyHasher {
    fn add(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.add(u64::from(b));
        }
    }

    fn write_u8(&mut self, n: u8) {
        self.add(u64::from(n));
    }

    fn write_u32(&mut self, n: u32) {
        self.add(u64::from(n));
    }

    fn write_i32(&mut self, n: i32) {
        self.add(u64::from(n.cast_unsigned()));
    }

    fn write_usize(&mut self, n: usize) {
        self.add(n as u64);
    }

    fn write_isize(&mut self, n: isize) {
        self.add(n.cast_unsigned() as u64);
    }
}

/// The insertion sequence (the high 48 bits) and the template index (the low 16 bits) of a highlight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Word(u64);

type TemplateKey = (FaceId, i32, (Gravity, Gravity), bool);

const SEQ_LIMIT: u64 = 1 << 48;

impl Word {
    fn new(seq: u64, template: u16) -> Self {
        Self(seq << 16 | u64::from(template))
    }

    fn seq(self) -> u64 {
        self.0 >> 16
    }

    fn template(self) -> usize {
        usize::from(self.0 as u16)
    }
}

impl Packed {
    fn fits(d: &Decoration, seq: u64) -> bool {
        matches!(d.kind, DecorKind::Highlight { .. }) && d.data.is_none() && seq < SEQ_LIMIT
    }

    fn len(&self) -> usize {
        self.sides.as_ref().map_or(0, Sides::len)
    }

    fn template(&mut self, d: &Decoration) -> Option<u16> {
        let DecorKind::Highlight { face } = d.kind else {
            return None;
        };
        let key = (face, d.priority, d.gravity, d.evaporate);
        if let Some(&i) = self.index.get(&key) {
            return Some(i);
        }
        let i = u16::try_from(self.templates.len()).ok()?;
        self.templates.push(Decoration {
            range: 0..0,
            ..d.clone()
        });
        self.index.insert(key, i);
        Some(i)
    }

    fn place(&mut self, mut placed: Vec<(Range<Pos>, Word, Gravity)>) {
        if placed.is_empty() {
            return;
        }
        let sides = self.sides.get_or_insert_with(|| Sides::new(false));
        if placed.len() * REBUILD_SHARE < sides.len() {
            for (range, word, side) in placed {
                sides.tree_mut(side).insert(range.start, range.len(), word);
            }
            return;
        }
        placed.sort_by_key(|(range, _, _)| range.start);
        for side in [Gravity::Left, Gravity::Right] {
            let kept = sides.tree_mut(side).drain();
            let new = placed
                .iter()
                .filter(|(_, _, s)| *s == side)
                .map(|(range, word, _)| (range.clone(), *word));
            let merged = merge(kept, new).map(|(range, word)| (range.start, range.len(), word));
            *sides.tree_mut(side) = Tree::from_sorted(side, false, merged);
        }
    }

    fn remove_inside(&mut self, within: Option<&Range<Pos>>) -> usize {
        let Some(sides) = self.sides.as_mut() else {
            return 0;
        };
        let removed = match within {
            None => sides.len(),
            Some(w) => [Gravity::Left, Gravity::Right]
                .into_iter()
                .map(|side| {
                    sides
                        .tree_mut(side)
                        .remove_starting_in(w.start, w.end, |range, _| range.end <= w.end)
                        .len()
                })
                .sum(),
        };
        if within.is_none() || sides.len() == 0 {
            self.clear();
        }
        removed
    }

    fn overlapping<'a>(&'a self, r: &Range<Pos>, mut f: impl FnMut(Range<Pos>, u64, &'a Decoration)) {
        let Some(sides) = self.sides.as_ref() else {
            return;
        };
        for tree in sides.trees() {
            tree.overlapping(r, |range, _, word| {
                if let Some(template) = self.templates.get(word.template()) {
                    f(range, word.seq(), template);
                }
            });
        }
    }

    fn apply(&mut self, cs: &ChangeSet) -> usize {
        let Some(sides) = self.sides.as_mut() else {
            return 0;
        };
        let mut owner = Templates {
            templates: &self.templates,
            evaporated: 0,
        };
        sides.apply(cs, &mut owner);
        let evaporated = owner.evaporated;
        if sides.len() == 0 {
            self.clear();
        }
        evaporated
    }

    fn clear(&mut self) {
        if let Some(sides) = self.sides.take() {
            ned_base::reaper::defer_drop(sides);
        }
        self.templates.clear();
        self.index.clear();
    }
}

struct Templates<'a> {
    templates: &'a [Decoration],
    evaporated: usize,
}

impl Templates<'_> {
    fn of(&self, word: Word) -> Option<&Decoration> {
        self.templates.get(word.template())
    }
}

impl Hooks<Word> for Templates<'_> {
    fn end_gravity(&self, &word: &Word, _: Gravity) -> Gravity {
        self.of(word).map_or(Gravity::Left, |d| d.gravity.1)
    }

    /// A shift alone cannot empty a highlight, so it needs no evaporation check.
    fn shift_at_end(&self) -> bool {
        true
    }

    fn fate(&mut self, &word: &Word, old: Range<Pos>, new: Range<Pos>, _: &Range<Pos>) -> Fate {
        let evaporates = self.of(word).is_some_and(|d| d.evaporate);
        if evaporates && !old.is_empty() && new.is_empty() {
            Fate::Remove
        } else {
            Fate::Keep
        }
    }
}

impl Owner<Word> for Templates<'_> {
    fn side(&self, &word: &Word, range: &Range<Pos>) -> Gravity {
        self.of(word)
            .map_or(Gravity::Left, |d| interval::side(range, d.gravity))
    }

    fn moved(&mut self, _: &Word, _: Gravity, _: NodeId) {}

    fn removed(&mut self, _: Word) {
        self.evaporated += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn highlight(range: Range<Pos>, priority: i32) -> Decoration {
        Decoration {
            range,
            kind: DecorKind::Highlight { face: FaceId(1) },
            priority,
            scope: DecorScope::Buffer,
            gravity: (Gravity::Left, Gravity::Left),
            evaporate: true,
            data: None,
        }
    }

    fn query(store: &DecorStore, r: Range<Pos>, f: &DecorFilter) -> Vec<(Range<Pos>, u32, i32)> {
        store
            .query(r, f)
            .map(|(range, ns, d)| (range, ns.0, d.priority))
            .collect()
    }

    #[test]
    fn deleting_the_break_before_a_fold_opens_it() {
        use crate::decor::{FoldPlaceholder, Reveal};

        for (range, survives) in [(2..3, false), (1..4, false), (3..4, true), (4..5, true)] {
            let mut store = DecorStore::new();
            let fold = Decoration {
                kind: DecorKind::Fold {
                    placeholder: FoldPlaceholder::None,
                    reveal: Reveal::OnSearch,
                },
                ..highlight(3..8, 0)
            };
            let id = store.add(NamespaceId(1), fold);
            let mut edits = ChangeSet::builder(10);
            edits.delete(range.clone());
            store.apply(&edits.build());
            assert_eq!(store.get(id).is_some(), survives, "{range:?}");
        }
    }

    #[test]
    fn only_joining_a_hidden_line_opens_its_trailing_edge() {
        use crate::decor::{FoldPlaceholder, Reveal};

        for (source, removed, opens) in [
            ("a\nb\nc\n", 5..6, true),
            ("a\nb\nc\r\n", 5..7, true),
            ("a\nb\nc", 4..5, false),
            ("a\nb\nc\n}", 5..6, true),
            ("a\nb\nc\n}", 4..6, false),
            ("a\nb\nc\n}", 3..4, false),
            ("a\nb\nc\n}", 6..7, false),
        ] {
            let mut store = DecorStore::new();
            let end = source.trim_end_matches('}').len();
            store.add(
                NamespaceId(1),
                Decoration {
                    kind: DecorKind::Fold {
                        placeholder: FoldPlaceholder::None,
                        reveal: Reveal::OnSearch,
                    },
                    ..highlight(2..end, 0)
                },
            );
            let mut edits = ChangeSet::builder(source.len());
            edits.delete(removed.clone());
            let gone = store.joined_folds(&crate::Text::from(source), &edits.build());
            assert_eq!(!gone.is_empty(), opens, "{source:?} {removed:?}");
        }
    }

    #[test]
    fn hidden_highlights_follow_edits_and_new_reports() {
        let mut store = DecorStore::new();
        let ns = NamespaceId(1);
        let all = DecorFilter::default();
        store.replace(ns, None, vec![highlight(4..8, 1)]);
        let epoch = store.paint_epoch();
        store.set_visible(ns, false);
        assert!(store.paint_epoch() > epoch);
        store.replace(ns, None, vec![highlight(5..7, 1)]);
        let mut changes = ChangeSet::builder(10);
        changes.delete(0..3);
        store.apply(&changes.build());
        assert!(query(&store, 0..10, &all).is_empty());
        store.set_visible(ns, true);
        assert_eq!(query(&store, 0..10, &all), [(2..4, 1, 1)]);
        assert_eq!(store.doc_epoch(), 0);
    }

    #[test]
    fn bulk_highlights_share_templates_and_evaporate() {
        let mut store = DecorStore::new();
        let ns = NamespaceId(4);
        let items: Vec<Decoration> = (0..100).map(|i| highlight(i * 3..i * 3 + 2, 1)).collect();
        store.replace(ns, None, items);
        assert_eq!(store.len(), 100);
        let layer = store.layer(ns, DecorScope::Buffer).expect("a buffer layer");
        assert_eq!((layer.packed.len(), layer.packed.templates.len()), (100, 1));
        assert_eq!(std::mem::size_of::<(u32, u32, Word)>(), 16);
        let epoch = store.paint_epoch();
        let mut b = ChangeSet::builder(300);
        b.delete(0..30);
        store.apply(&b.build());
        assert_eq!(
            store.len(),
            90,
            "the ten highlights inside the deletion evaporate"
        );
        assert!(store.paint_epoch() > epoch);
        store.replace(ns, Some(0..9), Vec::new());
        assert_eq!(store.len(), 87);
        store.replace(ns, None, Vec::new());
        assert!(store.is_empty() && store.namespaces.is_empty());
    }

    #[test]
    fn a_layer_out_of_templates_stores_the_other_highlights_in_full() {
        let mut store = DecorStore::new();
        let faces = usize::from(u16::MAX) + 2;
        let items: Vec<Decoration> = (0..faces)
            .map(|i| Decoration {
                kind: DecorKind::Highlight {
                    face: FaceId(u32::try_from(i).unwrap()),
                },
                ..highlight(i..i + 1, 0)
            })
            .collect();
        store.replace(NamespaceId(0), None, items);
        assert_eq!(store.len(), faces);
        let last = store
            .query(faces - 1..faces, &DecorFilter::default())
            .map(|(_, _, d)| d.kind.clone())
            .collect::<Vec<_>>();
        assert!(
            matches!(last.as_slice(), [DecorKind::Highlight { face }] if face.0 as usize == faces - 1),
            "{last:?}"
        );
    }
}
