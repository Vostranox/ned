// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Expanded snippets track fields and mirrors with buffer anchors.
//! Update mirrors inside the editing command so undo restores both together.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{AnchorId, BufferId, InvocationId, Pos, Version, ViewId};
use ned_core::buffer::Buffer;
use ned_core::command::{CmdResult, CommandDef, DelSel, Invocation, InvocationObserver};
use ned_core::decor::namespace;
use ned_core::files::save::FinalNewline;
use ned_core::{CmdError, Cx, Editor};
use ned_text::decor::{DecorKind, DecorScope, Decoration};
use ned_text::{Assoc, ChangeSet, Gravity, NodeIx, RegionState, Selection};
use rustc_hash::{FxHashMap, FxHashSet};

use super::syntax::Template;

pub const NAMESPACE: &str = "snippet";
pub const FIELD_FACE: &str = "snippet-field";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bounds {
    start: AnchorId,
    end: AnchorId,
}

#[derive(Clone, Debug)]
struct Part {
    bounds: Bounds,
    /// Its place in the source, even when several parts start empty at the same point.
    order: usize,
    /// Index in `Expanded::fields` of the field whose default contains this part.
    parent: Option<usize>,
    /// Dropped with its parent's default or edited independently.
    dead: bool,
    /// A direct edit consumes a field's default or detaches a mirror.
    /// Its selective undo is a new history node on the same branch.
    edits: Vec<(NodeIx, bool)>,
    pending: bool,
}

impl Part {
    fn restore_edit(&mut self, b: &Buffer, at: NodeIx) -> bool {
        let history = b.history();
        let Some(&(since, true)) = self.edits.iter().rev().find(|(n, _)| history.is_ancestor(*n, at)) else {
            return false;
        };
        if history.region_undid(since) {
            self.edits.push((history.current(), false));
            return false;
        }
        true
    }
}

#[derive(Clone, Debug)]
struct Field {
    part: Part,
    mirrors: Vec<Part>,
    /// Fields that contain this field or a copy of it are updated later.
    level: usize,
    choices: Arc<[Arc<str>]>,
    /// Continuation lines in choices use the indentation of the expansion.
    choice_origin: Option<AnchorId>,
    /// Its default, including changes made through its nested fields.
    default: Arc<str>,
    /// Only copies that still contain the last synchronized text belong to this field.
    last_copy: Arc<str>,
    /// Typing the default itself still consumes the placeholder.
    used: bool,
}

/// A field waits for every field and mirror in its default. Cycles never enter the queue.
fn order_fields(fields: &mut [Field]) {
    fn parents(f: &Field) -> impl Iterator<Item = usize> {
        std::iter::once(&f.part)
            .chain(&f.mirrors)
            .filter_map(|p| p.parent)
    }
    let mut parents_of_parts = fields.iter().flat_map(parents).peekable();
    if parents_of_parts.peek().is_none() {
        return;
    }
    let mut pending = vec![0usize; fields.len()];
    for parent in parents_of_parts {
        pending[parent] += 1;
    }
    let mut ready: Vec<_> = (0..fields.len()).filter(|&i| pending[i] == 0).collect();
    let mut levels = vec![0; fields.len()];
    while let Some(i) = ready.pop() {
        for parent in parents(&fields[i]) {
            levels[parent] = levels[parent].max(levels[i] + 1);
            pending[parent] -= 1;
            if pending[parent] == 0 {
                ready.push(parent);
            }
        }
    }
    for (field, level) in fields.iter_mut().zip(levels) {
        field.level = level;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Which {
    Field(usize),
    Mirror(usize, usize),
}

#[derive(Clone, Debug)]
struct Literal {
    from: AnchorId,
    to: AnchorId,
    text: Arc<str>,
}

/// History can restore both sides of a shared edge in a single replacement.
/// Gravity alone then puts the end after the start of the next part.
#[derive(Clone, Debug, Default)]
struct Edges {
    pairs: Vec<(AnchorId, AnchorId)>,
    nested: bool,
    // A neighbour can finish before this snippet. Only keep our own anchors.
    borders: Vec<AnchorId>,
    // Late imports can introduce new edges. Older nodes predate those anchors' offsets.
    imports: Vec<AnchorId>,
    positions: BTreeMap<NodeIx, SavedEdges>,
}

#[derive(Clone, Debug, Default)]
struct SavedEdges {
    positions: Vec<Pos>,
    // Replacing a parent loses both ends of each child and removes its tab stop.
    nested: Vec<(Pos, Pos, bool)>,
}

fn nested_parts(fields: &mut [Field]) -> impl Iterator<Item = &mut Part> {
    fields
        .iter_mut()
        .flat_map(|field| std::iter::once(&mut field.part).chain(&mut field.mirrors))
        .filter(|part| part.parent.is_some())
}

impl Edges {
    fn update(&mut self, b: &mut Buffer, fields: &mut [Field], undo: bool) -> bool {
        if undo && !self.restore(b, fields) {
            return false;
        }
        let node = b.history().current();
        let saved = self.positions.entry(node).or_default();
        let positions = &mut saved.positions;
        positions.clear();
        let borders = self.borders.iter().chain(&self.imports);
        for &end in self.pairs.iter().map(|(end, _)| end).chain(borders) {
            let Some(at) = b.anchors().pos(end) else {
                return false;
            };
            positions.push(at);
        }
        if self.nested {
            saved.nested.clear();
            let anchors = b.anchors();
            for part in nested_parts(fields) {
                let (Some(start), Some(end)) = (anchors.pos(part.bounds.start), anchors.pos(part.bounds.end))
                else {
                    return false;
                };
                saved.nested.push((start, end, part.dead));
            }
        }
        if self.positions.len() > ned_text::changelog::MAX_COMMITS {
            self.positions.pop_first();
        }
        true
    }

    /// A selective undo can leave us at a new node. Keep only unambiguous edges there.
    fn restore(&self, b: &mut Buffer, fields: &mut [Field]) -> bool {
        let history = b.history();
        let node = history.region_restored().unwrap_or_else(|| history.current());
        let Some(saved) = self.positions.get(&node) else {
            let anchors = b.anchors();
            return !self.nested
                && self.borders.is_empty()
                && self.pairs.iter().all(|&(l, r)| anchors.pos(l) == anchors.pos(r));
        };
        let positions = &saved.positions;
        let anchors = b.derived().anchors;
        for (&(l, r), &at) in self.pairs.iter().zip(positions) {
            anchors.set(l, at);
            anchors.set(r, at);
        }
        let borders = self.borders.iter().chain(&self.imports);
        for (&id, &at) in borders.zip(positions.iter().skip(self.pairs.len())) {
            anchors.set(id, at);
        }
        if self.nested {
            for (part, &(start, end, dead)) in nested_parts(fields).zip(&saved.nested) {
                anchors.set(part.bounds.start, start);
                anchors.set(part.bounds.end, end);
                part.dead = dead;
            }
        }
        true
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Expanded {
    /// The expansion's undo node, known once its command commits.
    created: Option<(Version, NodeIx)>,
    edges: Option<Arc<Edges>>,
    span: Bounds,
    fields: Vec<Field>,
    exit: AnchorId,
    exit_before: Option<usize>,
    /// The text outside fields and mirrors must stay unchanged for the snippet to remain active.
    skeleton: Vec<Literal>,
    current: Option<usize>,
}

impl Expanded {
    /// In `$1$0$2`, typing into the second field moves a right-gravity
    /// anchor past the input. Its start still marks the intended exit.
    fn exit_anchor(&self) -> AnchorId {
        self.exit_before
            .and_then(|order| {
                self.parts()
                    .find(|(_, part)| !part.dead && part.order == order)
                    .map(|(_, part)| part.bounds.start)
            })
            .unwrap_or(self.exit)
    }

    fn anchors(&self) -> impl Iterator<Item = AnchorId> {
        self.parts()
            .flat_map(|(_, p)| [p.bounds.start, p.bounds.end])
            .chain([self.span.start, self.span.end, self.exit])
    }

    fn part(&self, which: Which) -> Option<&Part> {
        match which {
            Which::Field(i) => self.fields.get(i).map(|f| &f.part),
            Which::Mirror(i, k) => self.fields.get(i)?.mirrors.get(k),
        }
    }

    fn parts(&self) -> impl Iterator<Item = (Which, &Part)> {
        self.fields.iter().enumerate().flat_map(|(i, f)| {
            std::iter::once((Which::Field(i), &f.part)).chain(
                f.mirrors
                    .iter()
                    .enumerate()
                    .map(move |(k, m)| (Which::Mirror(i, k), m)),
            )
        })
    }

    /// Bound the walk even for a self-reference.
    fn fields_from(&self, first: Option<usize>) -> impl Iterator<Item = usize> {
        std::iter::successors(first, move |&i| self.fields[i].part.parent).take(self.fields.len())
    }

    fn holds(&self, i: usize, part: &Part) -> bool {
        self.fields_from(part.parent).any(|p| p == i)
    }

    fn nested(&self, a: (Which, &Part), b: (Which, &Part)) -> bool {
        let holds = |(outer, _): (Which, &Part), (_, inner): (Which, &Part)| matches!(outer, Which::Field(i) if self.holds(i, inner));
        holds(a, b) || holds(b, a)
    }
}

fn intact(ed: &Editor, buffer: BufferId, e: &Expanded) -> bool {
    let Some(b) = ed.buffers.get(buffer) else {
        return false;
    };
    // Empty fields can absorb the restored key without changing any literal.
    if e.created.is_some_and(|(base, created)| {
        b.history_base() != base || b.history().current() < created || b.history().region_undid(created)
    }) {
        return false;
    }
    let (text, anchors) = (b.text(), b.anchors());
    e.skeleton.iter().all(|l| {
        let (Some(from), Some(to)) = (anchors.pos(l.from), anchors.pos(l.to)) else {
            return false;
        };
        // Two fields typed into at one place may cross: nothing lies between them then.
        let range = from.min(to)..to;
        text.slice(range).to_cow() == *l.text
    })
}

fn skeleton(
    text: &str,
    span: Bounds,
    mut parts: Vec<(Option<u32>, usize, Range<usize>, Bounds)>,
) -> (Vec<Literal>, Option<Arc<Edges>>) {
    parts.sort_unstable_by_key(|(parent, order, _, _)| (*parent, *order));
    let mut edges = Edges {
        nested: parts.iter().any(|(parent, ..)| parent.is_some()),
        ..Edges::default()
    };
    for ((p, _, a, left), (q, _, b, right)) in parts.iter().zip(parts.iter().skip(1)) {
        if p == q && a.end == b.start {
            edges.pairs.push((left.end, right.start));
        }
    }
    let mut out = Vec::with_capacity(parts.len() + 1);
    let (mut from, mut at) = (span.start, 0);
    for (parent, _, r, b) in parts {
        if parent.is_some() {
            break;
        }
        let gap = text.get(at..r.start.max(at)).unwrap_or_default();
        out.push(Literal {
            from,
            to: b.start,
            text: Arc::from(gap),
        });
        (from, at) = (b.end, r.end.max(at));
    }
    out.push(Literal {
        from,
        to: span.end,
        text: Arc::from(text.get(at..).unwrap_or_default()),
    });
    (
        out,
        (edges.nested || !edges.pairs.is_empty()).then(|| Arc::new(edges)),
    )
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Active {
    expansions: Vec<Expanded>,
    version: Version,
    node: Option<NodeIx>,
}

impl Active {
    fn shared_borders(&self, b: &Buffer) -> FxHashSet<Pos> {
        let spans = self.expansions.iter().filter_map(|e| {
            let anchors = b.anchors();
            let (l, r) = (anchors.pos(e.span.start)?, anchors.pos(e.span.end)?);
            (l < r).then_some((l, r))
        });
        let starts: FxHashSet<_> = spans.clone().map(|(l, _)| l).collect();
        spans.map(|(_, r)| r).filter(|r| starts.contains(r)).collect()
    }
}

/// Normal gravity lets typing extend a field at either edge. An import touching
/// the outside of a snippet must stay outside its fields, selections and exit.
/// Correct the mapped selections before committing the import's undo snapshot.
pub fn exclude_import(ed: &mut Editor, req: &crate::inbuffer::CompletionRequest, changes: &ChangeSet) {
    let buffer = req.buffer;
    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let Some(mut active) = b.ext.remove::<Active>() else {
        return;
    };
    let mut opposite = BTreeMap::new();
    for i in 0..changes.edits().len() {
        let r = changes.post_range(i);
        if !r.is_empty() {
            opposite.insert(r.start, r.end);
            opposite.insert(r.end, r.start);
        }
    }
    let mut moved = BTreeMap::new();
    let anchors = b.derived().anchors;
    for e in &mut active.expansions {
        let (Some(start), Some(end)) = (anchors.pos(e.span.start), anchors.pos(e.span.end)) else {
            continue;
        };
        let mut ids = Vec::new();
        for at in [start, end] {
            let Some(&to) = opposite.get(&at).filter(|&&to| start < to && to < end) else {
                continue;
            };
            moved.insert(at, to);
            for id in e.anchors() {
                if anchors.pos(id) == Some(at) {
                    anchors.set(id, to);
                    ids.push(id);
                }
            }
        }
        if !ids.is_empty() {
            let edges = Arc::make_mut(e.edges.get_or_insert_with(Arc::default));
            let known: FxHashSet<_> = edges.imports.iter().copied().collect();
            edges
                .imports
                .extend(ids.into_iter().filter(|id| !known.contains(id)));
        }
    }
    b.ext.insert(active);
    if !moved.is_empty() {
        // Switching buffers parks the selection set on the buffer. It can
        // also return in a different view before the server replies.
        let generation = req.cursors.0;
        let shift = |p, _| moved.get(&p).copied().unwrap_or(p);
        if let Some(sels) = b.last_sels.as_mut().filter(|s| s.generation() == generation) {
            sels.map_with(Assoc::After, shift);
        } else if let Some((_, v)) = ed
            .views
            .iter_mut()
            .find(|(_, v)| v.buffer == buffer && v.sels.generation() == generation)
        {
            v.sels.map_with(v.head_gravity, shift);
        }
        highlight(ed, buffer);
    }
}

/// An asynchronous edit can join the expansion's undo node after its command
/// has finished. Save the mapped boundaries again, including any shared span
/// starts that cannot serve as stable origins for relative offsets.
pub fn refresh_merged_edges(b: &mut Buffer) {
    let Some(mut active) = b.ext.remove::<Active>() else {
        return;
    };
    for e in &mut active.expansions {
        if let Some(edges) = &mut e.edges {
            Arc::make_mut(edges).update(b, &mut e.fields, false);
        }
    }
    // The reply didn't consume any field's default.
    active.version = b.version();
    active.node = Some(b.history().current());
    b.ext.insert(active);
}

fn range_of(ed: &Editor, buffer: BufferId, bounds: Bounds) -> Option<Range<Pos>> {
    let anchors = ed.buffers.get(buffer)?.anchors();
    let (start, end) = (anchors.pos(bounds.start)?, anchors.pos(bounds.end)?);
    Some(start..end.max(start))
}

/// Selections are ordered by head. A cursor on a shared edge is a candidate for both snippets.
fn within<T>(items: &[T], span: Range<Pos>, head: impl Fn(&T) -> Pos) -> Range<usize> {
    let first = items.partition_point(|s| head(s) < span.start);
    let count = items[first..].partition_point(|s| head(s) <= span.end);
    first..first + count
}

pub(crate) fn inside(ed: &Editor, buffer: BufferId, sels: &[Selection]) -> bool {
    let Some(b) = ed.buffers.get(buffer) else {
        return false;
    };
    b.ext.get::<Active>().is_some_and(|active| {
        active.expansions.iter().any(|e| {
            range_of(ed, buffer, e.span).is_some_and(|r| {
                let first = sels.partition_point(|s| s.head < r.start);
                sels.get(first).is_some_and(|s| s.head <= r.end) && intact(ed, buffer, e)
            })
        })
    })
}

/// `template` must already be inserted at `start`.
pub(crate) fn record(ed: &mut Editor, buffer: BufferId, start: Pos, template: &Template) -> Selection {
    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return Selection::at(start);
    };
    let exit_at = start + template.exit;
    if template.stops.is_empty() {
        return Selection::at(exit_at);
    }
    let mut derived = b.derived();
    let anchors = &mut derived.anchors;
    let mut bounds = |r: &Range<usize>| Bounds {
        start: anchors.create(start + r.start, Gravity::Left),
        end: anchors.create(start + r.end, Gravity::Right),
    };
    let span = bounds(&(0..template.text.len()));
    let numbers: Vec<u32> = template.stops.keys().copied().collect();
    let index = |stop: Option<u32>| stop.and_then(|p| numbers.iter().position(|n| *n == p));
    let mut parts = Vec::with_capacity(numbers.len());
    let mut part = |at: &Range<usize>, order: usize, parent: Option<u32>| {
        let bounds = bounds(at);
        parts.push((parent, order, at.clone(), bounds));
        Part {
            bounds,
            order,
            parent: index(parent),
            dead: false,
            edits: Vec::new(),
            pending: false,
        }
    };
    let mut fields: Vec<Field> = template
        .stops
        .values()
        .map(|stop| {
            let default: Arc<str> = Arc::from(&template.text[stop.field.clone()]);
            Field {
                part: part(&stop.field, stop.field_order, stop.parent),
                mirrors: stop
                    .mirrors
                    .iter()
                    .enumerate()
                    .map(|(k, m)| part(m, stop.mirror_order[k], stop.mirror_parents[k]))
                    .collect(),
                level: 0,
                choices: stop.choices.iter().cloned().collect(),
                choice_origin: (!stop.verbatim_choices).then_some(span.start),
                last_copy: Arc::clone(&default),
                default,
                used: false,
            }
        })
        .collect();
    order_fields(&mut fields);
    let exit = derived.anchors.create(exit_at, Gravity::Right);
    let (skeleton, edges) = skeleton(&template.text, span, parts);
    let expanded = Expanded {
        created: None,
        edges,
        skeleton,
        span,
        fields,
        exit,
        exit_before: template.exit_before,
        current: Some(0),
    };
    let first = template.stops.values().next().map(|s| &s.field);
    b.ext.get_or_default::<Active>().expansions.push(expanded);
    match first {
        Some(r) => field_selection(start + r.start..start + r.end),
        None => Selection::at(exit_at),
    }
}

fn choice_fields(ed: &Editor, view: ViewId, buffer: BufferId) -> Vec<Option<&Field>> {
    let Some(active) = ed.buffers.get(buffer).and_then(|b| b.ext.get::<Active>()) else {
        return Vec::new();
    };
    let Some(v) = ed.views.get(view).filter(|v| v.buffer == buffer) else {
        return Vec::new();
    };
    let sels = v.sels.as_slice();
    let owners = innermost(ed, buffer, &active.expansions, sels, v.sels.region);
    sels.iter()
        .zip(owners)
        .map(|(sel, owner)| {
            let e = &active.expansions[owner?];
            let field = e.fields.get(e.current?)?;
            let range = range_of(ed, buffer, field.part.bounds)?;
            (!field.choices.is_empty() && (range.start..=range.end).contains(&sel.head)).then_some(field)
        })
        .collect()
}

/// One prompt per distinct choice list, in cursor order.
pub(crate) fn current_choices(ed: &Editor, view: ViewId, buffer: BufferId) -> Vec<Arc<[Arc<str>]>> {
    let mut groups = Vec::new();
    for field in choice_fields(ed, view, buffer).into_iter().flatten() {
        if !groups.contains(&field.choices) {
            groups.push(Arc::clone(&field.choices));
        }
    }
    groups
}

#[derive(PartialEq)]
struct ChoiceField {
    cursor: usize,
    bounds: Bounds,
    text: Arc<str>,
    origin: Option<AnchorId>,
}

/// An import may shift the fields while the prompt is open. Check the anchors
/// and contents of every choice field, including those awaiting later prompts.
#[derive(PartialEq)]
pub(super) struct ChoiceTargets {
    cursors: (u64, u64),
    fields: Vec<ChoiceField>,
    others: Vec<ChoiceField>,
}

pub(super) fn choice_targets(
    ed: &Editor,
    view: ViewId,
    buffer: BufferId,
    choices: &[Arc<str>],
) -> Result<ChoiceTargets, CmdError> {
    let v = ed
        .views
        .get(view)
        .filter(|v| v.buffer == buffer)
        .ok_or(CmdError::Cancelled)?;
    let mut targets = ChoiceTargets {
        cursors: (v.sels.generation(), v.sels.writes()),
        fields: Vec::new(),
        others: Vec::new(),
    };
    for (i, field) in choice_fields(ed, view, buffer).into_iter().enumerate() {
        let Some(field) = field else { continue };
        let bounds = field.part.bounds;
        let text = text_of(ed, buffer, bounds).ok_or(CmdError::Cancelled)?;
        let group = if &*field.choices == choices {
            &mut targets.fields
        } else {
            &mut targets.others
        };
        group.push(ChoiceField {
            cursor: i,
            bounds,
            text,
            origin: field.choice_origin,
        });
    }
    Ok(targets)
}

/// Anchor gravity can give neighbouring snippets the entire replacement.
/// Remember all anchors at a shared edge, including the snippets' exits.
fn edge_anchors<T: Copy>(b: &Buffer, positions: &BTreeMap<Pos, T>) -> Vec<(AnchorId, T)> {
    let Some(active) = b.ext.get::<Active>() else {
        return Vec::new();
    };
    active
        .expansions
        .iter()
        .flat_map(Expanded::anchors)
        .filter_map(|id| Some((id, *positions.get(&b.anchors().pos(id)?)?)))
        .collect()
}

pub(super) fn choose(
    cx: &mut Cx<'_>,
    view: ViewId,
    buffer: BufferId,
    choices: &[Arc<str>],
    targets: ChoiceTargets,
    value: &str,
) -> Result<(), CmdError> {
    let ed = cx.editor();
    ed.flush(buffer);
    if targets != choice_targets(ed, view, buffer, choices)? {
        return Err(CmdError::user("Snippet fields changed while choosing"));
    }
    let mut ranges: Vec<_> = targets
        .fields
        .iter()
        .filter_map(|field| Some((range_of(ed, buffer, field.bounds)?, field.origin)))
        .collect();
    ranges.sort_by_key(|(r, _)| (r.start, r.end));
    ranges.dedup_by(|a, b| a.0 == b.0);
    ned_core::edit::repeat::fits(value.len(), 1, ranges.len())?;
    let b = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?;
    let mut edits = ChangeSet::builder(b.text().len());
    let mut positions = BTreeMap::new();
    let (mut end, mut written) = (0, 0);
    let multiline = value.contains('\n');
    let mut remaining = ned_core::edit::MAX_REPEATED;
    for (range, origin) in ranges {
        if range.start < end {
            return Err(CmdError::user("Snippet fields overlap"));
        }
        // Keep a single prompt for identical choices. Shape the selected
        // text at each cursor before recording its replacement boundaries.
        let formatted;
        let value = if multiline {
            let at = origin.and_then(|id| b.anchors().pos(id));
            formatted = super::indent_completion(
                Template {
                    text: value.to_owned(),
                    ..Default::default()
                },
                b.text(),
                b.form().text_eol(),
                at.unwrap_or(0),
                at.is_some(),
                &mut remaining,
            )?;
            formatted.text.as_str()
        } else {
            value
        };
        written += range.start - end;
        if !range.is_empty() {
            positions.insert(range.start, written);
            positions.insert(range.end, written + value.len());
        }
        written += value.len();
        end = range.end;
        edits.replace(range, value);
    }
    let edges = edge_anchors(b, &positions);
    let edits = edits.build();
    let v = &ed.views[view];
    let primary = v.sels.primary_index();
    let mut sels = v.sels.as_slice().to_vec();
    for sel in &mut sels {
        sel.head = edits.map(sel.head, v.head_gravity);
        sel.mark = sel.mark.map(|p| edits.map(p, Assoc::Before));
    }
    cx.edit(buffer)
        .and_then(|mut tx| tx.apply_user_changes(&edits))
        .map_err(|e| CmdError::user(e.to_string()))?;
    let ed = cx.editor();
    ed.flush(buffer);
    let anchors = ed
        .buffers
        .get_mut(buffer)
        .ok_or(CmdError::Cancelled)?
        .derived()
        .anchors;
    for (id, at) in edges {
        anchors.set(id, at);
    }
    for field in targets.fields {
        if let Some(range) = range_of(ed, buffer, field.bounds) {
            sels[field.cursor] = field_selection(range);
        }
    }
    separate_fields(&mut sels);
    ed.views[view]
        .sels
        .assign(&sels, primary, RegionState::Inactive, false);
    settle(ed, view, buffer);
    sync(cx, view, buffer)
}

pub(crate) fn untouched(ed: &Editor, buffer: BufferId, range: &Range<Pos>) -> bool {
    let Some(active) = ed.buffers.get(buffer).and_then(|b| b.ext.get::<Active>()) else {
        return false;
    };
    active.expansions.iter().any(|e| {
        e.current.and_then(|i| e.fields.get(i)).is_some_and(|f| {
            !f.used
                && range_of(ed, buffer, f.part.bounds).as_ref() == Some(range)
                && text_of(ed, buffer, f.part.bounds).is_some_and(|t| *t == *f.default)
        })
    })
}

fn text_of(ed: &Editor, buffer: BufferId, bounds: Bounds) -> Option<Arc<str>> {
    let r = range_of(ed, buffer, bounds)?;
    Some(Arc::from(
        ed.buffers.get(buffer)?.text().slice(r).to_cow().as_ref(),
    ))
}

/// The current field wins at shared edges, even over a nested field.
fn field_at(ed: &Editor, buffer: BufferId, e: &Expanded, head: Pos) -> Option<usize> {
    e.fields
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.part.dead)
        .filter_map(|(i, f)| Some((i, range_of(ed, buffer, f.part.bounds)?)))
        .filter(|(_, r)| r.start <= head && head <= r.end)
        .min_by_key(|(i, r)| (Some(*i) != e.current, r.len()))
        .map(|(i, _)| i)
}

/// Anchor gravity gives both neighbours the insertion. Only `owner` and its enclosing fields keep it.
fn keep_apart(ed: &mut Editor, buffer: BufferId, e: &Expanded, owner: Which) {
    let Some(own) = e.part(owner) else {
        return;
    };
    let Some(range) = range_of(ed, buffer, own.bounds) else {
        return;
    };
    let mut moves: Vec<(AnchorId, Pos)> = Vec::new();
    for (which, part) in e.parts() {
        if which == owner || part.dead || e.nested((which, part), (owner, own)) {
            continue;
        }
        let Some(r) = range_of(ed, buffer, part.bounds) else {
            continue;
        };
        if !(r.start < range.end && range.start < r.end) {
            continue;
        }
        if part.order < own.order {
            moves.push((part.bounds.end, range.start));
            moves.push((part.bounds.start, r.start.min(range.start)));
        } else {
            moves.push((part.bounds.start, range.end));
            moves.push((part.bounds.end, r.end.max(range.end)));
        }
    }
    if moves.is_empty() {
        return;
    }
    if let Some(b) = ed.buffers.get_mut(buffer) {
        let anchors = b.derived().anchors;
        for (anchor, at) in moves {
            anchors.set(anchor, at);
        }
    }
}

fn heads_in<'a>(ed: &Editor, buffer: BufferId, e: &Expanded, heads: &'a [Pos]) -> &'a [Pos] {
    let Some(span) = range_of(ed, buffer, e.span) else {
        return &[];
    };
    &heads[within(heads, span, |h| *h)]
}

fn fields_at(ed: &Editor, buffer: BufferId, e: &Expanded, heads: &[Pos]) -> Vec<usize> {
    let mut fields: Vec<usize> = heads.iter().filter_map(|h| field_at(ed, buffer, e, *h)).collect();
    fields.sort_unstable();
    fields.dedup();
    fields
}

/// A head at the boundary of two expansions edits only one of them. Use the same
/// choice as Tab, while still updating every enclosing snippet for nested edits.
#[derive(Default)]
struct FieldHeads {
    positions: Vec<Pos>,
    sides: FxHashMap<Pos, Assoc>,
}

impl FieldHeads {
    fn new(ed: &Editor, view: ViewId, buffer: BufferId, active: &Active) -> Self {
        let Some(v) = ed.views.get(view).filter(|v| v.buffer == buffer) else {
            return Self::default();
        };
        let sels = v.sels.as_slice();
        let positions: Vec<_> = sels.iter().map(|s| s.head).collect();
        let mut sides = FxHashMap::default();
        if active.expansions.len() > 1 {
            let owners = innermost(ed, buffer, &active.expansions, sels, v.sels.region);
            for (&head, owner) in positions.iter().zip(owners) {
                let Some(span) = owner.and_then(|n| range_of(ed, buffer, active.expansions[n].span)) else {
                    continue;
                };
                if !span.is_empty() {
                    if head == span.start {
                        sides.insert(head, Assoc::After);
                    } else if head == span.end {
                        sides.insert(head, Assoc::Before);
                    }
                }
            }
        }
        Self { positions, sides }
    }

    fn in_snippet(&self, ed: &Editor, buffer: BufferId, e: &Expanded) -> &[Pos] {
        let Some(span) = range_of(ed, buffer, e.span) else {
            return &[];
        };
        let mut indices = within(&self.positions, span.clone(), |h| *h);
        if !span.is_empty() {
            if !indices.is_empty() && self.sides.get(&span.start) == Some(&Assoc::Before) {
                indices.start += 1;
            }
            if !indices.is_empty() && self.sides.get(&span.end) == Some(&Assoc::After) {
                indices.end -= 1;
            }
        }
        &self.positions[indices]
    }
}

fn settle_parts(ed: &mut Editor, buffer: BufferId, e: &Expanded, heads: &[Pos]) {
    for i in fields_at(ed, buffer, e, heads) {
        keep_apart(ed, buffer, e, Which::Field(i));
    }
}

pub(crate) fn mirrored(ed: &Editor, view: ViewId, buffer: BufferId) -> bool {
    let Some(active) = ed.buffers.get(buffer).and_then(|b| b.ext.get::<Active>()) else {
        return false;
    };
    let heads = FieldHeads::new(ed, view, buffer, active);
    active.expansions.iter().any(|e| {
        fields_at(ed, buffer, e, heads.in_snippet(ed, buffer, e))
            .into_iter()
            .flat_map(|i| e.fields_from(Some(i)))
            .any(|i| !e.fields[i].part.dead && e.fields[i].mirrors.iter().any(|m| !m.dead))
    })
}

/// A field may touch a neighbouring snippet's mirror or exit as well as its field.
/// Follow the end of the left cursor's input or the start of the right one's.
pub(super) fn typing_edges(ed: &Editor, view: ViewId) -> Vec<(AnchorId, (usize, Assoc))> {
    insertion_edges(ed, view, |r| untouched(ed, ed.views[view].buffer, r))
}

/// At a shared boundary an empty field or a reverse paste (C-u C-y)
/// owns the right side. The paste's mark is still there after deactivation.
fn at_field_start(sel: &Selection, field: &Range<Pos>) -> bool {
    sel.head == field.start && (field.is_empty() || sel.mark.is_some_and(|m| sel.head < m && m <= field.end))
}

fn insertion_edges(
    ed: &Editor,
    view: ViewId,
    replace_inactive: impl Fn(&Range<Pos>) -> bool,
) -> Vec<(AnchorId, (usize, Assoc))> {
    let v = &ed.views[view];
    if v.sels.len() < 2 {
        return Vec::new();
    }
    let Some(b) = ed.buffers.get(v.buffer) else {
        return Vec::new();
    };
    let Some(active) = b.ext.get::<Active>() else {
        return Vec::new();
    };
    let borders = active.shared_borders(b);
    if borders.is_empty() {
        return Vec::new();
    }
    // When typing into an empty first field, its end follows the input,
    // while the preceding snippet and this field's start stay before it.
    let heads = FieldHeads::new(ed, view, v.buffer, active);
    let mut empty_ends = FxHashSet::default();
    for e in &active.expansions {
        if let Some(i) = e.current
            && let Some(field) = e.fields.get(i)
            && let Some(range) = range_of(ed, v.buffer, field.part.bounds)
            && range.is_empty()
            && b.anchors().pos(e.span.start) == Some(range.start)
        {
            empty_ends.insert(field.part.bounds.end);
        }
    }
    let mut positions = BTreeMap::new();
    for (i, s) in v.sels.as_slice().iter().enumerate() {
        if let Some(r) = s
            .range()
            .filter(|r| !r.is_empty() && (v.sels.region.is_active() || replace_inactive(r)))
        {
            positions.entry(r.start).or_insert((i, Assoc::Before));
            positions.insert(r.end, (i, Assoc::After));
        } else if heads.sides.get(&s.head) == Some(&Assoc::After) {
            positions.entry(s.head).or_insert((i, Assoc::Before));
        } else {
            positions.insert(s.head, (i, Assoc::After));
        }
    }
    positions.retain(|pos, _| borders.contains(pos));
    let mut edges = edge_anchors(b, &positions);
    edges.retain(|(id, _)| !empty_ends.contains(id));
    edges
}

/// One change can replace touching defaults. Individual heads (or paste
/// ranges for reversed yanks) retain the boundaries inside that change.
struct InsertionEdges {
    by: InvocationId,
    version: Version,
    count: usize,
    edges: Vec<(AnchorId, usize, Assoc, Pos)>,
}

pub(super) struct FollowInsertion;

fn follows_insertion(def: &CommandDef) -> bool {
    // snippet.self_insert adjusts its own edges before synchronizing mirrors.
    def.is_yank() || (def.delsel == Some(DelSel::Replace) && def.name.as_ref() != "snippet.self_insert")
}

impl InvocationObserver for FollowInsertion {
    fn begin(&self, cx: &mut Cx<'_>, inv: &Invocation, def: &CommandDef, _depth: usize) {
        if !follows_insertion(def) {
            return;
        }
        let ed = cx.editor();
        if ed
            .buffers
            .get(inv.buffer)
            .is_none_or(|b| b.ext.get::<Active>().is_none())
        {
            return;
        }
        ed.flush(inv.buffer);
        let Some(v) = ed
            .views
            .get(inv.view)
            .filter(|v| v.buffer == inv.buffer && !v.sels.rect)
        else {
            return;
        };
        // Repeating a paste appends. Cycling it replaces the last paste,
        // whose mark is still present even though the region is inactive.
        let cycling = matches!(def.name.as_ref(), "edit.yank_pop" | "clip.yank_pop")
            && ned_core::kill::follows_yank(ed, inv);
        let edges = insertion_edges(ed, inv.view, |_| cycling);
        if !edges.is_empty()
            && let Some(b) = ed.buffers.get_mut(inv.buffer)
        {
            let edges = edges
                .into_iter()
                .filter_map(|(id, (i, side))| Some((id, i, side, b.anchors().pos(id)?)))
                .collect();
            b.ext.insert(InsertionEdges {
                by: inv.id,
                version: b.version(),
                count: v.sels.len(),
                edges,
            });
        }
    }

    fn end(&self, cx: &mut Cx<'_>, inv: &Invocation, def: &CommandDef, _depth: usize, result: &CmdResult) {
        if !follows_insertion(def) {
            return;
        }
        let ed = cx.editor();
        let Some(b) = ed.buffers.get_mut(inv.buffer) else {
            return;
        };
        if b.ext.get::<InsertionEdges>().is_none_or(|p| p.by != inv.id) {
            return;
        }
        if let Some(p) = b.ext.remove::<InsertionEdges>()
            && result.is_ok()
            && b.version() == p.version.next()
            && (!def.is_yank() || ned_core::kill::pasted_here(ed, inv))
            && let Some(v) = ed
                .views
                .get(inv.view)
                .filter(|v| v.buffer == inv.buffer && v.sels.len() == p.count)
            && let Some(b) = ed.buffers.get_mut(inv.buffer)
        {
            for (id, i, side, old) in p.edges {
                let sel = &v.sels.as_slice()[i];
                let at = if def.is_yank() {
                    sel.range()
                        .map(|r| if side == Assoc::Before { r.start } else { r.end })
                } else if side == Assoc::After {
                    Some(sel.head)
                } else {
                    b.changes().map(p.version, old, Assoc::Before)
                };
                if let Some(at) = at {
                    b.derived().anchors.set(id, at);
                }
            }
        }
    }
}

/// Positions at the start stay before the edit. Those inside or at the end move past it.
fn mapped(p: Pos, edits: &[(Range<Pos>, usize)]) -> Pos {
    edits
        .iter()
        .filter(|(r, _)| r.start < p)
        .fold(p, |at, (r, len)| at + len - (p.min(r.end) - r.start))
}

/// Direct edits discard nested parts. Edits through a nested field update the parent's default.
pub(crate) fn sync(cx: &mut Cx<'_>, view: ViewId, buffer: BufferId) -> Result<(), CmdError> {
    let ed = cx.editor();
    ed.flush(buffer);
    let Some(mut active) = ed
        .buffers
        .get(buffer)
        .and_then(|b| b.ext.get::<Active>())
        .cloned()
    else {
        return Ok(());
    };
    let heads = FieldHeads::new(ed, view, buffer, &active);
    // Each level holds (snippet, field, edited directly).
    let mut levels: BTreeMap<usize, Vec<(usize, usize, bool)>> = BTreeMap::new();
    for (n, e) in active.expansions.iter_mut().enumerate() {
        let heads = heads.in_snippet(ed, buffer, e);
        settle_parts(ed, buffer, e, heads);
        let mut touched = fields_at(ed, buffer, e, heads);
        touched.extend(e.current);
        if let Some(field) = ed
            .views
            .get(view)
            .filter(|v| heads.binary_search(&v.sels.primary().head).is_ok())
            .and_then(|v| field_at(ed, buffer, e, v.sels.primary().head))
            .or_else(|| heads.iter().find_map(|h| field_at(ed, buffer, e, *h)))
        {
            e.current = Some(field);
        }
        for i in touched {
            levels.entry(e.fields[i].level).or_default().push((n, i, true));
        }
    }
    // Each level can multiply the text copied by the previous one.
    let mut copied = 0usize;
    while let Some((depth, mut level)) = levels.pop_first() {
        // When two cursors share a parent, keep the nested edit.
        level.sort_unstable();
        level.dedup_by_key(|(n, i, _)| (*n, *i));
        let ed = cx.editor();
        let mut edits = Vec::new();
        for (n, i, direct) in level {
            let e = &mut active.expansions[n];
            if e.fields[i].part.dead {
                continue;
            }
            let Some(text) = text_of(ed, buffer, e.fields[i].part.bounds) else {
                continue;
            };
            if *text != *e.fields[i].default {
                if direct {
                    // A command without mirror writes can have committed
                    // before sync learned that it removed a nested field.
                    if drop_nested(e, i)
                        && !ned_core::edit::open_tx::has_text_edits(ed, buffer)
                        && let Some(edges) = &mut e.edges
                        && let Some(b) = ed.buffers.get_mut(buffer)
                    {
                        Arc::make_mut(edges).update(b, &mut e.fields, false);
                    }
                } else {
                    e.fields[i].default = Arc::clone(&text);
                }
            }
            // A mirror write changes its enclosing field just as a nested field edit does.
            let mut changed = |e: &Expanded, parent: Option<usize>| {
                if let Some(p) = parent
                    && e.fields[p].level > depth
                {
                    levels.entry(e.fields[p].level).or_default().push((n, p, false));
                }
            };
            changed(e, e.fields[i].part.parent);
            if e.fields[i].mirrors.is_empty() {
                continue;
            }
            let last_copy = std::mem::replace(&mut e.fields[i].last_copy, Arc::clone(&text));
            for k in 0..e.fields[i].mirrors.len() {
                let m = &e.fields[i].mirrors[k];
                if m.dead {
                    continue;
                }
                let (Some(b), Some(r)) = (ed.buffers.get(buffer), range_of(ed, buffer, m.bounds)) else {
                    continue;
                };
                let actual = b.text().slice(r.clone()).to_cow();
                if *actual != *last_copy {
                    let mirror = &mut e.fields[i].mirrors[k];
                    mirror.dead = true;
                    mirror.pending = ned_core::edit::open_tx::has_text_edits(ed, buffer);
                    if !mirror.pending {
                        mirror.edits.push((b.history().current(), true));
                    }
                } else if text != last_copy {
                    copied = copied.saturating_add(text.len());
                    ned_core::edit::repeat::fits(1, copied, 1)?;
                    edits.push((n, Which::Mirror(i, k), r, Arc::clone(&text)));
                    changed(e, m.parent);
                }
            }
        }
        if !edits.is_empty() {
            write_mirrors(cx, view, buffer, &active, edits)?;
        }
    }
    store(cx.editor(), buffer, active);
    Ok(())
}

fn write_mirrors(
    cx: &mut Cx<'_>,
    view: ViewId,
    buffer: BufferId,
    active: &Active,
    mut edits: Vec<(usize, Which, Range<Pos>, Arc<str>)>,
) -> Result<(), CmdError> {
    // Work backwards to preserve ranges. For empty mirrors at the same point, reverse source order too.
    edits.sort_by_key(|(n, which, r, _)| {
        let order = active.expansions[*n].part(*which).map(|p| p.order);
        std::cmp::Reverse((r.start, r.end, *n, order))
    });
    let sels = cx
        .editor()
        .views
        .get(view)
        .filter(|v| v.buffer == buffer)
        .map(|v| (v.sels.clone(), v.kept_selection()));
    let mut moved: Vec<(Range<Pos>, usize)> = Vec::with_capacity(edits.len());
    let b = cx.editor().buffers.get(buffer).ok_or(CmdError::Cancelled)?;
    let mut positions: BTreeMap<_, _> = active
        .shared_borders(b)
        .into_iter()
        .map(|at| (at, (at, 0)))
        .collect();
    // Empty copies at the same position are separated by keep_apart in
    // source order. Only their neighbours follow the shared boundary.
    let mut copies = FxHashSet::default();
    for (n, which, range, text) in &edits {
        let e = &active.expansions[*n];
        if range.is_empty()
            && let Some((_, extra)) = positions.get_mut(&range.start)
            && let Some(m) = e.part(*which)
        {
            copies.extend([m.bounds.start, m.bounds.end]);
            if b.anchors().pos(e.span.end) == Some(range.start) {
                *extra += text.len();
            }
        }
    }
    let mut edges = edge_anchors(b, &positions);
    edges.retain(|(id, _)| !copies.contains(id));
    for (n, which, range, text) in edits {
        cx.edit(buffer)
            .map_err(|e| CmdError::user(e.to_string()))?
            .replace(range.clone(), &text)
            .map_err(|e| CmdError::user(e.to_string()))?;
        let ed = cx.editor();
        ed.flush(buffer);
        keep_apart(ed, buffer, &active.expansions[n], which);
        moved.push((range, text.len()));
    }
    if !edges.is_empty()
        && let Some(b) = cx.editor().buffers.get_mut(buffer)
    {
        let anchors = b.derived().anchors;
        for (id, (at, extra)) in edges {
            anchors.set(id, mapped(at, &moved) + extra);
        }
    }
    if let Some((mut sels, kept)) = sels {
        sels.update(|_, s| {
            // A selection starting at this boundary belongs to the right
            // snippet. Do not select the copies just added on its left.
            let start = s.range().map_or(s.head, |r| r.start);
            let follow = |p| {
                let extra = if p == start {
                    positions.get(&p).map_or(0, |&(_, n)| n)
                } else {
                    0
                };
                mapped(p, &moved) + extra
            };
            s.mark = s.mark.map(follow);
            s.head = follow(s.head);
        });
        if let Some(v) = cx.editor().views.get_mut(view) {
            v.sels = sels;
            if kept {
                v.keep_selection();
            }
        }
    }
    Ok(())
}

fn drop_nested(e: &mut Expanded, i: usize) -> bool {
    let nested: Vec<Which> = e
        .parts()
        .filter(|(_, part)| !part.dead && e.holds(i, part))
        .map(|(which, _)| which)
        .collect();
    if nested.is_empty() {
        return false;
    }
    for which in nested {
        let part = match which {
            Which::Field(j) => e.fields.get_mut(j).map(|f| &mut f.part),
            Which::Mirror(j, k) => e.fields.get_mut(j).and_then(|f| f.mirrors.get_mut(k)),
        };
        if let Some(part) = part {
            part.dead = true;
            part.pending = false;
        }
    }
    true
}

/// At a shared edge prefer the snippet holding the whole selected field.
/// Nested snippets still win by size, then by expansion order for equal spans.
fn innermost(
    ed: &Editor,
    buffer: BufferId,
    snippets: &[Expanded],
    sels: &[Selection],
    region: RegionState,
) -> Vec<Option<usize>> {
    let mut best = vec![None; sels.len()];
    let mut right = vec![None; sels.len()];
    for (n, e) in snippets.iter().enumerate() {
        let Some(r) = range_of(ed, buffer, e.span) else {
            continue;
        };
        for i in within(sels, r.clone(), |s| s.head) {
            let sel = &sels[i];
            let mark = sel.mark.filter(|_| region.is_active());
            let outside = mark.is_some_and(|m| m < r.start || m > r.end);
            let mut starts_here = false;
            if r.start == sel.head
                && let Some(f) = e.current.and_then(|i| e.fields.get(i))
                && let Some(field) = range_of(ed, buffer, f.part.bounds)
                && field.start == sel.head
            {
                starts_here = at_field_start(sel, &field);
                if !outside && right[i].is_none_or(|(len, _)| r.len() <= len) {
                    right[i] = Some((r.len(), n));
                }
            }
            let rank = (outside, !starts_here, r.end != sel.head, r.len());
            // Later expansions win ties.
            if best[i].is_none_or(|(old, _)| rank <= old) {
                best[i] = Some((rank, n));
            }
        }
    }
    let mut owners: Vec<_> = best.into_iter().map(|entry| entry.map(|(_, n)| n)).collect();
    // Moving back to the start of every field can leave no active mark
    // to distinguish the two sides. Don't collapse the right cursor onto
    // the left one when its own field begins at this exact boundary.
    for i in 1..owners.len() {
        if owners[i] == owners[i - 1]
            && let Some((_, n)) = right[i]
        {
            owners[i] = Some(n);
        }
    }
    owners
}

fn next_field(e: &Expanded, forward: bool) -> Option<usize> {
    let live = |i: &usize| !e.fields[*i].part.dead;
    match (e.current, forward) {
        (Some(at), true) => (at + 1..e.fields.len()).find(live),
        (Some(at), false) => (0..at).rev().find(live).or(Some(at)),
        (None, true) => (0..e.fields.len()).find(live),
        (None, false) => None,
    }
}

/// Step only the innermost snippet. Cursors sharing a snippet move it once and share a selection.
pub(crate) fn step(ed: &mut Editor, view: ViewId, buffer: BufferId, forward: bool) -> bool {
    ed.flush(buffer);
    let Some(active) = ed
        .buffers
        .get(buffer)
        .and_then(|b| b.ext.get::<Active>())
        .cloned()
    else {
        return false;
    };
    if active.expansions.is_empty() {
        return false;
    }
    let Some(v) = ed.views.get(view).filter(|v| v.buffer == buffer) else {
        return false;
    };
    let region = v.sels.region;
    let mut sels = v.sels.as_slice().to_vec();
    let (mut kept, mut ended): (Vec<Expanded>, Vec<Expanded>) =
        active.expansions.into_iter().partition(|e| intact(ed, buffer, e));
    let mut stepped = vec![None; kept.len()];
    let mut finished = vec![false; kept.len()];
    let owners = innermost(ed, buffer, &kept, &sels, region);
    for (sel, owner) in sels.iter_mut().zip(owners) {
        let Some(n) = owner else {
            continue;
        };
        if let Some(next) = stepped[n] {
            *sel = next;
            continue;
        }
        let e = &mut kept[n];
        match next_field(e, forward) {
            Some(i) => {
                e.current = Some(i);
                if let Some(r) = range_of(ed, buffer, e.fields[i].part.bounds) {
                    *sel = field_selection(r);
                }
            }
            None => {
                if let Some(at) = ed
                    .buffers
                    .get(buffer)
                    .and_then(|b| b.anchors().pos(e.exit_anchor()))
                {
                    *sel = Selection::at(at);
                }
                finished[n] = true;
            }
        }
        stepped[n] = Some(*sel);
    }
    let mut left = Vec::with_capacity(kept.len());
    for (n, e) in kept.into_iter().enumerate() {
        if finished[n] {
            ended.push(e);
        } else {
            left.push(e);
        }
    }
    store(
        ed,
        buffer,
        Active {
            expansions: left,
            ..active
        },
    );
    for e in ended {
        release(ed, buffer, &e);
    }
    separate_fields(&mut sels);
    if let Some(v) = ed.views.get_mut(view) {
        v.sels.update(|i, s| *s = sels[i]);
    }
    settle(ed, view, buffer);
    true
}

fn field_selection(r: Range<Pos>) -> Selection {
    if r.is_empty() {
        Selection::at(r.start)
    } else {
        Selection {
            head: r.end,
            mark: Some(r.start),
            goal: None,
        }
    }
}

/// A default ending at the next empty field would have the same head, so
/// selection normalization would merge the two. Keep the default selected
/// from the other end instead, working back through any touching defaults.
pub(super) fn separate_fields(sels: &mut [Selection]) {
    for i in (1..sels.len()).rev() {
        let (left, right) = sels.split_at_mut(i);
        let prev = &mut left[i - 1];
        if prev.head == right[0].head
            && let Some(mark) = &mut prev.mark
            && *mark < prev.head
        {
            std::mem::swap(mark, &mut prev.head);
        }
    }
}

/// The region is shared. Only field marks belong to the new linear selection.
pub(super) fn settle(ed: &mut Editor, view: ViewId, buffer: BufferId) {
    ed.flush(buffer);
    let fields: FxHashSet<_> = current_ranges(ed, buffer).filter(|r| !r.is_empty()).collect();
    if let Some(v) = ed.views.get_mut(view) {
        v.sels.set_rect(false);
        let field = |s: &Selection| s.range().is_some_and(|r| fields.contains(&r));
        if v.sels.as_slice().iter().any(field) {
            if v.sels.len() > 1 {
                v.sels.update(|_, s| {
                    if !field(s) {
                        s.mark = None;
                    }
                });
            }
            v.select_placeholder();
        } else {
            v.sels.set_region(RegionState::Inactive);
        }
    }
    highlight(ed, buffer);
}

pub(crate) fn end_all(ed: &mut Editor, buffer: BufferId) {
    let Some(active) = ed.buffers.get_mut(buffer).and_then(|b| b.ext.remove::<Active>()) else {
        return;
    };
    for e in &active.expansions {
        release(ed, buffer, e);
    }
    highlight(ed, buffer);
}

/// A final line break supplied by save belongs outside even the outermost field.
fn exclude_saved_break(b: &mut Buffer, active: &Active, undo: bool) -> bool {
    let Some(&FinalNewline(version, node, eol)) = b.ext.get::<FinalNewline>() else {
        return false;
    };
    // A counted redo can restore the break and later field edits in one step.
    let history = b.history();
    let includes = |at| history.is_ancestor(node, at);
    let restored = undo && includes(history.current()) && !active.node.is_some_and(includes);
    if version != b.version() && !restored {
        return false;
    }
    let end = b.text().len();
    let before = b.text().floor_char_boundary(end.saturating_sub(eol.len()));
    if b.text().slice(before..end).to_cow() != eol {
        return false;
    }
    let anchors = b.derived().anchors;
    for e in &active.expansions {
        let ends = e.parts().map(|(_, p)| p.bounds.end).chain([e.span.end, e.exit]);
        for id in ends {
            if anchors.pos(id) == Some(end) {
                anchors.set(id, before);
            }
        }
    }
    true
}

/// Restore shared edges on undo before either field can claim text from its neighbour.
pub(super) fn after_command(ed: &mut Editor, view: ViewId, buffer: BufferId, undo: bool) -> bool {
    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return false;
    };
    let node = (b.history_base(), b.history().current());
    let Some(mut active) = b.ext.remove::<Active>() else {
        return false;
    };
    if active.expansions.len() > 1 && active.expansions.iter().any(|e| e.created.is_none()) {
        let borders = active.shared_borders(b);
        for e in active.expansions.iter_mut().filter(|e| e.created.is_none()) {
            let ids: Vec<_> = e
                .anchors()
                .filter(|&id| b.anchors().pos(id).is_some_and(|p| borders.contains(&p)))
                .collect();
            if !ids.is_empty() {
                Arc::make_mut(e.edges.get_or_insert_with(Arc::default)).borders = ids;
            }
        }
    }
    let changed = active.version != b.version() && !undo;
    let saved_break = active.version != b.version() && exclude_saved_break(b, &active, undo);
    active.version = b.version();
    active.node = Some(node.1);
    let mut sync = false;
    let local = FieldHeads::new(ed, view, buffer, &active);
    let mut heads: Vec<Pos> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buffer)
        .flat_map(|(_, v)| v.sels.as_slice().iter().map(|s| s.head))
        .collect();
    heads.sort_unstable();
    let count = active.expansions.len();
    active.expansions.retain_mut(|e| {
        let edited = changed && !local.positions.is_empty() && e.created.is_some();
        e.created.get_or_insert(node);
        for m in e.fields.iter_mut().flat_map(|f| &mut f.mirrors) {
            if std::mem::take(&mut m.pending) {
                m.dead = changed;
                if changed {
                    m.edits.push((node.1, true));
                }
            }
        }
        let local = local.in_snippet(ed, buffer, e);
        if !undo {
            settle_parts(ed, buffer, e, local);
        }
        let restored = e.edges.as_mut().is_none_or(|edges| {
            ed.buffers
                .get_mut(buffer)
                .is_some_and(|b| Arc::make_mut(edges).update(b, &mut e.fields, undo))
        });
        let keep = restored && intact(ed, buffer, e) && !heads_in(ed, buffer, e, &heads).is_empty();
        if !keep {
            release(ed, buffer, e);
        } else if undo && let Some(b) = ed.buffers.get(buffer) {
            let history = b.history();
            let at = history.region_restored().unwrap_or(node.1);
            for field in &mut e.fields {
                let restored = text_of(ed, buffer, field.part.bounds);
                field.used = field.part.restore_edit(b, at) || restored.as_ref() != Some(&field.default);
                if !field.mirrors.is_empty()
                    && let Some(text) = restored
                {
                    field.last_copy = text;
                    for m in field.mirrors.iter_mut().filter(|m| !m.edits.is_empty()) {
                        m.dead = (m.parent.is_some() && m.dead) || m.restore_edit(b, at);
                    }
                }
            }
        } else if edited {
            for i in fields_at(ed, buffer, e, local) {
                let field = &mut e.fields[i];
                if !field.used && !saved_break {
                    field.used = true;
                    field.part.edits.push((node.1, true));
                }
            }
            sync = true;
        }
        keep
    });
    let ended = active.expansions.len() != count;
    store(ed, buffer, active);
    if ended || undo || saved_break {
        highlight(ed, buffer);
    }
    sync
}

fn store(ed: &mut Editor, buffer: BufferId, active: Active) {
    if let Some(b) = ed.buffers.get_mut(buffer) {
        if active.expansions.is_empty() {
            b.ext.remove::<Active>();
        } else {
            b.ext.insert(active);
        }
    }
}

fn release(ed: &mut Editor, buffer: BufferId, e: &Expanded) {
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let anchors = b.derived().anchors;
    let mut free = |bounds: Bounds| {
        anchors.release(bounds.start);
        anchors.release(bounds.end);
    };
    free(e.span);
    for (_, part) in e.parts() {
        free(part.bounds);
    }
    anchors.release(e.exit);
}

fn current_ranges(ed: &Editor, buffer: BufferId) -> impl Iterator<Item = Range<Pos>> {
    ed.buffers
        .get(buffer)
        .and_then(|b| b.ext.get::<Active>())
        .into_iter()
        .flat_map(|active| &active.expansions)
        .filter_map(move |e| range_of(ed, buffer, e.fields.get(e.current?)?.part.bounds))
}

fn highlight(ed: &mut Editor, buffer: BufferId) {
    let ns = namespace(ed, NAMESPACE);
    let Some(face) = ed.reg.faces.id(FIELD_FACE) else {
        return;
    };
    ed.flush(buffer);
    let ranges: Vec<_> = current_ranges(ed, buffer).collect();
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let decorations = ranges
        .into_iter()
        .map(|range| Decoration {
            range,
            kind: DecorKind::Highlight { face },
            priority: 5,
            scope: DecorScope::Buffer,
            // Typing at either edge must extend the highlight with the field.
            gravity: (Gravity::Left, Gravity::Right),
            evaporate: false,
            data: None,
        })
        .collect();
    b.derived().decor.replace(ns, None, decorations);
}
