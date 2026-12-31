// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compare each tree with its naive model. Large sessions exercise splits, merges and compaction.

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{AnchorId, DecorId, FaceId, NamespaceId, Payload, Pos, ViewId};
use ned_text::naive::anchor::Anchors;
use ned_text::naive::decor::Decorations;
use ned_text::naive::interval::Intervals;
use ned_text::naive::span::Spans;
use ned_text::{
    Anchor, AnchorTree, ChangeSet, DecorFilter, DecorKind, DecorLayer, DecorScope, DecorStore, Decoration,
    Gravity, Inherit, IntervalTree, Keep, SpanKeys, SpanOp, SpanPatch, SpanProps, SpanTree, Sticky,
    StyledText, Text,
};
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

#[derive(Clone, Copy, Debug)]
struct Scale {
    text: usize,
    span: usize,
    ops: usize,
    batch: usize,
    edits: usize,
}

const SMALL: Scale = Scale {
    text: 30,
    span: 8,
    ops: 40,
    batch: 2,
    edits: 5,
};

const LARGE: Scale = Scale {
    text: 3000,
    span: 90,
    ops: 90,
    batch: 160,
    edits: 5,
};

/// Straddle the 4,096-byte cutoff between the short and long interval trees.
const LONG: Scale = Scale {
    text: 20_000,
    span: 9_000,
    ops: 60,
    batch: 40,
    edits: 5,
};

/// Exercise mapping by entry when edits outnumber entries.
const MANY_EDITS: Scale = Scale {
    text: 3000,
    span: 90,
    ops: 40,
    batch: 6,
    edits: 400,
};

fn gravity(right: bool) -> Gravity {
    if right { Gravity::Right } else { Gravity::Left }
}

fn range(s: Scale) -> impl Strategy<Value = Range<Pos>> {
    (0..s.text + 6, 0..s.span).prop_map(|(start, len)| start..start + len)
}

const ALPHABET: &[char] = &['a', 'b', ' ', '\n', '\r', 'é', '日', '👍'];

/// Seeds use character offsets and lengths so edits cannot split a UTF-8 character.
fn seeds(s: Scale) -> impl Strategy<Value = Vec<(usize, usize, String)>> {
    let inserted =
        prop::collection::vec(prop::sample::select(ALPHABET), 0..4).prop_map(|cs| cs.into_iter().collect());
    prop::collection::vec((0..s.text + 8, 0..6 + s.span / 8, inserted), 0..s.edits)
}

struct Edited {
    text: Text,
}

impl Edited {
    fn new(s: Scale) -> Self {
        Self {
            text: Text::from("a".repeat(s.text).as_str()),
        }
    }

    fn edit(&mut self, seeds: &[(usize, usize, String)]) -> ChangeSet {
        let text = self.text.rope().to_string();
        let boundaries: Vec<usize> = text.char_indices().map(|(i, _)| i).chain([text.len()]).collect();
        let mut spans: Vec<(usize, usize, &str)> = seeds
            .iter()
            .map(|(start, len, s)| {
                let first = start % boundaries.len();
                let last = (first + len).min(boundaries.len() - 1);
                (boundaries[first], boundaries[last], s.as_str())
            })
            .collect();
        spans.sort_by_key(|(start, _, _)| *start);
        let mut builder = ChangeSet::builder(text.len());
        let mut end = 0;
        for (start, stop, s) in spans {
            let start = start.max(end);
            let stop = stop.max(start);
            builder.replace(start..stop, s);
            end = stop;
        }
        let cs = builder.build();
        cs.apply(&mut self.text);
        cs
    }

    fn len(&self) -> usize {
        self.text.len()
    }
}

#[derive(Clone, Debug)]
enum AnchorOp {
    Create(Vec<(Pos, bool)>),
    Hold(Pos, bool),
    Set(usize, Pos),
    Release(usize),
    Drop(usize),
    Edit(Vec<(usize, usize, String)>),
}

fn anchor_ops(s: Scale) -> impl Strategy<Value = Vec<AnchorOp>> {
    let at = 0..s.text + 4;
    let op = prop_oneof![
        3 => prop::collection::vec((at.clone(), any::<bool>()), 1..s.batch + 1).prop_map(AnchorOp::Create),
        2 => (at.clone(), any::<bool>()).prop_map(|(p, g)| AnchorOp::Hold(p, g)),
        1 => (any::<usize>(), at).prop_map(|(i, p)| AnchorOp::Set(i, p)),
        1 => any::<usize>().prop_map(AnchorOp::Release),
        1 => any::<usize>().prop_map(AnchorOp::Drop),
        3 => seeds(s).prop_map(AnchorOp::Edit),
    ];
    prop::collection::vec(op, 1..s.ops)
}

struct Pair {
    tree: AnchorId,
    model: AnchorId,
    handle: Option<Anchor>,
}

fn anchor_session(ops: Vec<AnchorOp>, s: Scale) -> Result<(), TestCaseError> {
    let mut tree = AnchorTree::new();
    let mut model = Anchors::new();
    let mut pairs: Vec<Pair> = Vec::new();
    let mut text = Edited::new(s);
    for op in ops {
        let pick = |i: usize| i % pairs.len().max(1);
        match op {
            AnchorOp::Create(at) => {
                for (p, g) in at {
                    pairs.push(Pair {
                        tree: tree.create(p, gravity(g)),
                        model: model.create(p, gravity(g)),
                        handle: None,
                    });
                }
            }
            AnchorOp::Hold(p, g) => {
                let handle = tree.hold(p, gravity(g));
                pairs.push(Pair {
                    tree: handle.id(),
                    model: model.create(p, gravity(g)),
                    handle: Some(handle),
                });
            }
            AnchorOp::Set(i, p) => {
                if let Some(pair) = pairs.get(pick(i)) {
                    tree.set(pair.tree, p);
                    model.set(pair.model, p);
                }
            }
            AnchorOp::Release(i) => {
                let i = pick(i);
                if let Some(pair) = pairs.get_mut(i) {
                    tree.release(pair.tree);
                    model.release(pair.model);
                    pair.handle.take().map(Anchor::into_id);
                }
            }
            AnchorOp::Drop(i) => {
                let i = pick(i);
                if let Some(handle) = pairs.get_mut(i).and_then(|pair| pair.handle.take()) {
                    drop(handle);
                    model.release(pairs[i].model);
                }
            }
            AnchorOp::Edit(seeds) => {
                let cs = text.edit(&seeds);
                tree.apply(&cs);
                model.apply(&cs);
            }
        }
        // Even an empty change drains the releases queued by dropped handles.
        tree.apply(&ChangeSet::empty(text.len()));
        prop_assert_eq!(tree.len(), model.len());
        for pair in &pairs {
            prop_assert_eq!(tree.pos(pair.tree), model.pos(pair.model));
            prop_assert_eq!(tree.collapsed(pair.tree), model.collapsed(pair.model));
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
enum IntervalOp {
    Insert(Vec<(Range<Pos>, (bool, bool))>),
    Remove(Vec<usize>),
    Bulk(Option<Range<Pos>>, Vec<Range<Pos>>),
    Edit(Vec<(usize, usize, String)>),
    Query(Range<Pos>),
    Next(Pos),
}

fn interval_ops(s: Scale) -> impl Strategy<Value = Vec<IntervalOp>> {
    let op = prop_oneof![
        4 => prop::collection::vec((range(s), any::<(bool, bool)>()), 1..s.batch + 1).prop_map(IntervalOp::Insert),
        1 => prop::collection::vec(any::<usize>(), 1..s.batch / 2 + 2).prop_map(IntervalOp::Remove),
        1 => (prop::option::of(range(s)), prop::collection::vec(range(s), 0..s.batch + 4))
            .prop_map(|(w, items)| IntervalOp::Bulk(w, items)),
        3 => seeds(s).prop_map(IntervalOp::Edit),
        2 => range(s).prop_map(IntervalOp::Query),
        1 => (0..s.text + 4).prop_map(IntervalOp::Next),
    ];
    prop::collection::vec(op, 1..s.ops)
}

fn interval_session(ops: Vec<IntervalOp>, s: Scale) -> Result<(), TestCaseError> {
    let mut tree: IntervalTree<u64> = IntervalTree::new();
    let mut model: Intervals<u64> = Intervals::new();
    let mut keys = Vec::new();
    let mut next_value = 0u64;
    let mut text = Edited::new(s);
    for op in ops {
        match op {
            IntervalOp::Insert(items) => {
                for (r, (start, end)) in items {
                    let g = (gravity(start), gravity(end));
                    keys.push((
                        tree.insert(r.clone(), g, next_value),
                        model.insert(r, g, next_value),
                    ));
                    next_value += 1;
                }
            }
            IntervalOp::Remove(picks) => {
                for i in picks {
                    if let Some(&(k, m)) = keys.get(i % keys.len().max(1)) {
                        prop_assert_eq!(tree.remove(k), model.remove(m));
                    }
                }
            }
            IntervalOp::Bulk(within, items) => {
                let items: Vec<(Range<Pos>, u64)> = items
                    .into_iter()
                    .map(|r| {
                        next_value += 1;
                        (r, next_value)
                    })
                    .collect();
                prop_assert_eq!(
                    tree.bulk_replace(within.clone(), items.clone()),
                    model.bulk_replace(within, items)
                );
            }
            IntervalOp::Edit(seeds) => {
                let cs = text.edit(&seeds);
                let doomed = |v: &u64| {
                    if v.is_multiple_of(3) {
                        Keep::Keep
                    } else {
                        Keep::Remove
                    }
                };
                let mut seen = BTreeSet::new();
                let mut expected = BTreeSet::new();
                tree.apply(&cs, |_, v| {
                    seen.insert(*v);
                    doomed(v)
                });
                model.apply(&cs, |_, v| {
                    expected.insert(*v);
                    doomed(v)
                });
                prop_assert_eq!(seen, expected, "the same intervals emptied");
            }
            IntervalOp::Query(r) => {
                let found: Vec<(Range<Pos>, u64)> =
                    tree.overlapping(r.clone()).map(|(_, r, v)| (r, *v)).collect();
                let expected: Vec<(Range<Pos>, u64)> = model
                    .overlapping(r)
                    .into_iter()
                    .filter_map(|k| model.get(k).map(|(r, v)| (r, *v)))
                    .collect();
                prop_assert_eq!(found, expected);
            }
            IntervalOp::Next(p) => {
                let found = tree.next_start_after(p).map(|(_, r, v)| (r, *v));
                let expected = model
                    .next_start_after(p)
                    .and_then(|k| model.get(k))
                    .map(|(r, v)| (r, *v));
                prop_assert_eq!(found, expected);
            }
        }
        prop_assert_eq!(tree.len(), model.len());
        for &(k, m) in &keys {
            prop_assert_eq!(
                tree.get(k).map(|(r, v)| (r, *v)),
                model.get(m).map(|(r, v)| (r, *v))
            );
        }
    }
    Ok(())
}

/// Payloads compared by identity: both structures get clones of the same ones.
fn payloads() -> [Payload; 2] {
    [Arc::new(1u8), Arc::new(2u8)]
}

#[derive(Clone, Debug)]
struct PatchSeed {
    keys: u8,
    face: Option<u32>,
    flag: bool,
    field: bool,
    data: Option<usize>,
    front: u8,
    rear: u8,
}

fn patch_seed() -> impl Strategy<Value = PatchSeed> {
    (
        any::<u8>(),
        prop::option::of(0..3u32),
        any::<bool>(),
        any::<bool>(),
        prop::option::of(0..2usize),
        any::<u8>(),
        any::<u8>(),
    )
        .prop_map(|(keys, face, flag, field, data, front, rear)| PatchSeed {
            keys,
            face,
            flag,
            field,
            data,
            front,
            rear,
        })
}

fn keys(bits: u8) -> SpanKeys {
    let all = [
        SpanKeys::READ_ONLY,
        SpanKeys::INTANGIBLE,
        SpanKeys::FACE,
        SpanKeys::FIELD,
        SpanKeys::DATA,
    ];
    all.into_iter()
        .enumerate()
        .filter(|(i, _)| bits >> i & 1 == 1)
        .fold(SpanKeys::empty(), |acc, (_, k)| acc | k)
}

impl PatchSeed {
    fn build(&self, data: &[Payload; 2]) -> SpanPatch {
        SpanPatch {
            keys: keys(self.keys),
            props: SpanProps {
                read_only: Some(self.flag),
                intangible: self.flag.then_some(true),
                face: self.face.map(FaceId),
                field: self.field.then(|| Arc::from("input")),
                data: self.data.map(|i| Arc::clone(&data[i])),
                sticky: Sticky {
                    front: keys(self.front),
                    rear_nonsticky: keys(self.rear),
                },
                ..SpanProps::default()
            },
        }
    }
}

#[derive(Clone, Debug)]
enum SpanAction {
    Set(Vec<(Range<Pos>, PatchSeed)>),
    Restore(usize),
    Edit(Vec<(usize, usize, String)>, bool),
    At(Pos),
    Extract(Range<Pos>, u8),
}

fn span_ops(s: Scale) -> impl Strategy<Value = Vec<SpanAction>> {
    let op = prop_oneof![
        4 => prop::collection::vec((range(s), patch_seed()), 1..s.batch / 4 + 2).prop_map(SpanAction::Set),
        1 => any::<usize>().prop_map(SpanAction::Restore),
        3 => (seeds(s), any::<bool>()).prop_map(|(e, sticky)| SpanAction::Edit(e, sticky)),
        1 => (0..s.text + 4).prop_map(SpanAction::At),
        1 => (range(s), any::<u8>()).prop_map(|(r, k)| SpanAction::Extract(r, k)),
    ];
    prop::collection::vec(op, 1..s.ops)
}

type Shape = (
    Option<bool>,
    Option<bool>,
    Option<u32>,
    Option<Arc<str>>,
    Option<usize>,
    Sticky,
);

fn shape(p: &SpanProps) -> Shape {
    (
        p.read_only,
        p.intangible,
        p.face.map(|f| f.0),
        p.field.clone(),
        p.data.as_ref().map(|d| Arc::as_ptr(d).cast::<u8>() as usize),
        p.sticky,
    )
}

fn runs<'a>(it: impl Iterator<Item = (Range<Pos>, &'a SpanProps)>) -> Vec<(Range<Pos>, Shape)> {
    it.map(|(r, p)| (r, shape(p))).collect()
}

fn span_session(ops: Vec<SpanAction>, s: Scale) -> Result<(), TestCaseError> {
    let data = payloads();
    let mut tree = SpanTree::new();
    let mut model = Spans::new();
    let mut inverses: Vec<(SpanOp, SpanOp)> = Vec::new();
    let mut text = Edited::new(s);
    for op in ops {
        match op {
            SpanAction::Set(patches) => {
                for (r, seed) in patches {
                    let patch = seed.build(&data);
                    inverses.push((tree.set(r.clone(), &patch), model.set(r, &patch)));
                }
            }
            SpanAction::Restore(i) => {
                if let Some((t, m)) = inverses.get(i % inverses.len().max(1)).cloned() {
                    inverses.push((tree.restore(&t), model.restore(&m)));
                }
            }
            SpanAction::Edit(seeds, sticky) => {
                let cs = text.edit(&seeds);
                let inherit = if sticky { Inherit::Sticky } else { Inherit::None };
                tree.apply(&cs, inherit);
                model.apply(&cs, inherit);
            }
            SpanAction::At(p) => {
                prop_assert_eq!(tree.at(p).map(shape), model.at(p).map(shape));
                prop_assert_eq!(runs(tree.runs(p..p)), runs(model.runs(p..p)));
            }
            SpanAction::Extract(r, k) => {
                let found: Vec<_> = tree
                    .extract(r.clone(), keys(k))
                    .iter()
                    .map(|(r, p)| (r.clone(), shape(p)))
                    .collect();
                let expected: Vec<_> = model
                    .extract(r, keys(k))
                    .iter()
                    .map(|(r, p)| (r.clone(), shape(p)))
                    .collect();
                prop_assert_eq!(found, expected);
            }
        }
        let everything = 0..text.len() + 8;
        prop_assert_eq!(runs(tree.runs(everything.clone())), runs(model.runs(everything)));
        prop_assert_eq!(tree.has_guards(), model.has_guards());
    }
    Ok(())
}

#[derive(Clone, Debug)]
enum DecorOp {
    Add(u32, Deco),
    Replace(u32, Option<Range<Pos>>, Vec<Deco>),
    Remove(usize),
    Edit(Vec<(usize, usize, String)>),
    Query(Range<Pos>, Option<bool>, u8),
    Forget,
}

#[derive(Clone, Debug)]
struct Deco {
    range: Range<Pos>,
    doc: bool,
    priority: i32,
    viewed: Option<bool>,
    gravity: (bool, bool),
    evaporate: bool,
    face: u32,
}

impl Deco {
    fn build(&self) -> Decoration {
        let kind = if self.doc {
            DecorKind::Conceal {
                replacement: Some(StyledText::plain("…", None)),
            }
        } else {
            DecorKind::Highlight {
                face: FaceId(self.face),
            }
        };
        Decoration {
            range: self.range.clone(),
            kind,
            priority: self.priority,
            scope: match self.viewed {
                None => DecorScope::Buffer,
                Some(other) => DecorScope::View(view(other)),
            },
            gravity: (gravity(self.gravity.0), gravity(self.gravity.1)),
            evaporate: self.evaporate,
            data: None,
        }
    }
}

fn view(other: bool) -> ViewId {
    use slotmap::KeyData;
    let index: u64 = if other { 2 } else { 1 };
    ViewId::from(KeyData::from_ffi(1 << 32 | index))
}

fn deco(s: Scale) -> impl Strategy<Value = Deco> {
    (
        range(s),
        prop::bool::weighted(0.2),
        0..3i32,
        prop::option::of(any::<bool>()),
        any::<(bool, bool)>(),
        any::<bool>(),
        0..2u32,
    )
        .prop_map(|(range, doc, priority, viewed, gravity, evaporate, face)| Deco {
            range,
            doc,
            priority,
            viewed,
            gravity,
            evaporate,
            face,
        })
}

fn decor_ops(s: Scale) -> impl Strategy<Value = Vec<DecorOp>> {
    let op = prop_oneof![
        2 => (0..3u32, deco(s)).prop_map(|(ns, d)| DecorOp::Add(ns, d)),
        2 => (0..3u32, prop::option::of(range(s)), prop::collection::vec(deco(s), 0..s.batch * 2 + 10))
            .prop_map(|(ns, within, ds)| DecorOp::Replace(ns, within, ds)),
        1 => any::<usize>().prop_map(DecorOp::Remove),
        2 => seeds(s).prop_map(DecorOp::Edit),
        2 => (range(s), prop::option::of(any::<bool>()), 0..4u8).prop_map(|(r, layer, ns)| DecorOp::Query(r, layer, ns)),
        1 => Just(DecorOp::Forget),
    ];
    prop::collection::vec(op, 1..s.ops / 2 + 2)
}

fn filter(layer: Option<bool>, ns: u8) -> DecorFilter {
    DecorFilter {
        view: ns.is_multiple_of(2).then(|| view(false)),
        layer: match layer {
            None => DecorLayer::All,
            Some(true) => DecorLayer::Doc,
            Some(false) => DecorLayer::Paint,
        },
        namespaces: (ns == 3).then(|| vec![NamespaceId(1)]),
    }
}

type Found = Vec<(Range<Pos>, u32, i32, bool, Option<u32>)>;

fn found<'a>(items: impl IntoIterator<Item = (Range<Pos>, NamespaceId, &'a Decoration)>) -> Found {
    items
        .into_iter()
        .map(|(r, ns, d)| {
            let face = match d.kind {
                DecorKind::Highlight { face } => Some(face.0),
                _ => None,
            };
            (r, ns.0, d.priority, d.kind.moves_rows(), face)
        })
        .collect()
}

fn decor_session(ops: Vec<DecorOp>, s: Scale) -> Result<(), TestCaseError> {
    let mut store = DecorStore::new();
    let mut model = Decorations::new();
    let mut added: Vec<(u32, DecorId, u64)> = Vec::new();
    let mut text = Edited::new(s);
    for op in ops {
        match op {
            DecorOp::Add(ns, d) => {
                let id = store.add(NamespaceId(ns), d.build());
                let handle = model.add(NamespaceId(ns), d.build());
                added.push((ns, id, handle));
            }
            DecorOp::Replace(ns, within, ds) => {
                store.replace(
                    NamespaceId(ns),
                    within.clone(),
                    ds.iter().map(Deco::build).collect(),
                );
                model.replace(NamespaceId(ns), within, ds.iter().map(Deco::build).collect());
            }
            DecorOp::Remove(i) => {
                if let Some(&(ns, id, handle)) = added.get(i % added.len().max(1)) {
                    store.remove(NamespaceId(ns), id);
                    model.remove(handle);
                }
            }
            DecorOp::Edit(seeds) => {
                let cs = text.edit(&seeds);
                store.apply(&cs);
                model.apply(&cs);
            }
            DecorOp::Query(r, layer, ns) => {
                let f = filter(layer, ns);
                prop_assert_eq!(found(store.query(r.clone(), &f)), found(model.query(r, &f)));
            }
            DecorOp::Forget => {
                store.forget_view(view(true));
                model.forget_view(view(true));
            }
        }
        prop_assert_eq!(store.len(), model.len());
    }
    let everything = 0..text.len() + 8;
    for asking in [false, true] {
        let all = DecorFilter {
            view: Some(view(asking)),
            ..DecorFilter::default()
        };
        prop_assert_eq!(
            found(store.query(everything.clone(), &all)),
            found(model.query(everything.clone(), &all))
        );
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn the_anchor_tree_answers_like_its_model(ops in anchor_ops(SMALL)) {
        anchor_session(ops, SMALL)?;
    }

    #[test]
    fn the_interval_tree_answers_like_its_model(ops in interval_ops(SMALL)) {
        interval_session(ops, SMALL)?;
    }

    #[test]
    fn the_span_tree_answers_like_its_model(ops in span_ops(SMALL)) {
        span_session(ops, SMALL)?;
    }

    #[test]
    fn the_decoration_store_answers_like_its_model(ops in decor_ops(SMALL)) {
        decor_session(ops, SMALL)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn thousands_of_anchors_answer_like_their_model(ops in anchor_ops(LARGE)) {
        anchor_session(ops, LARGE)?;
    }

    #[test]
    fn thousands_of_intervals_answer_like_their_model(ops in interval_ops(LARGE)) {
        interval_session(ops, LARGE)?;
    }

    #[test]
    fn long_and_short_intervals_answer_like_their_model(ops in interval_ops(LONG)) {
        interval_session(ops, LONG)?;
    }

    #[test]
    fn a_change_of_many_edits_maps_anchors_like_their_model(ops in anchor_ops(MANY_EDITS)) {
        anchor_session(ops, MANY_EDITS)?;
    }

    #[test]
    fn a_change_of_many_edits_maps_intervals_like_their_model(ops in interval_ops(MANY_EDITS)) {
        interval_session(ops, MANY_EDITS)?;
    }

    #[test]
    fn a_change_of_many_edits_maps_decorations_like_their_model(ops in decor_ops(MANY_EDITS)) {
        decor_session(ops, MANY_EDITS)?;
    }

    #[test]
    fn hundreds_of_span_runs_answer_like_their_model(ops in span_ops(LARGE)) {
        span_session(ops, LARGE)?;
    }

    #[test]
    fn thousands_of_decorations_answer_like_their_model(ops in decor_ops(LARGE)) {
        decor_session(ops, LARGE)?;
    }
}
