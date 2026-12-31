// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Expanded snippets track fields and mirrors with buffer anchors.
//! Update mirrors inside the editing command so undo restores both together.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{AnchorId, BufferId, Pos, Version, ViewId};
use ned_core::buffer::Buffer;
use ned_core::decor::namespace;
use ned_core::files::save::FinalNewline;
use ned_core::{CmdError, Cx, Editor};
use ned_text::decor::{DecorKind, DecorScope, Decoration};
use ned_text::{Gravity, NodeIx, RegionState, Selection};
use rustc_hash::FxHashSet;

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
    /// A direct edit and its selective undo are both history nodes.
    detached: Vec<(NodeIx, bool)>,
    pending: bool,
}

#[derive(Clone, Debug)]
struct Field {
    part: Part,
    mirrors: Vec<Part>,
    /// Fields that contain this field or a copy of it are updated later.
    level: usize,
    choices: Arc<[Arc<str>]>,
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
    positions: BTreeMap<NodeIx, Vec<Pos>>,
}

impl Edges {
    fn update(&mut self, b: &mut Buffer, undo: bool) -> bool {
        if undo && !self.restore(b) {
            return false;
        }
        let node = b.history().current();
        let positions = self.positions.entry(node).or_default();
        positions.clear();
        for &(end, _) in &self.pairs {
            let Some(at) = b.anchors().pos(end) else {
                return false;
            };
            positions.push(at);
        }
        if self.positions.len() > ned_text::changelog::MAX_COMMITS {
            self.positions.pop_first();
        }
        true
    }

    /// A selective undo can leave us at a new node. Keep only unambiguous edges there.
    fn restore(&self, b: &mut Buffer) -> bool {
        let history = b.history();
        let node = history.region_restored().unwrap_or_else(|| history.current());
        let Some(positions) = self.positions.get(&node) else {
            let anchors = b.anchors();
            return self.pairs.iter().all(|&(l, r)| anchors.pos(l) == anchors.pos(r));
        };
        let anchors = b.derived().anchors;
        for (&(l, r), &at) in self.pairs.iter().zip(positions) {
            anchors.set(l, at);
            anchors.set(r, at);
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
    /// The text outside fields and mirrors must stay unchanged for the snippet to remain active.
    skeleton: Vec<Literal>,
    current: Option<usize>,
}

impl Expanded {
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
    let mut edges = Edges::default();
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
    (out, (!edges.pairs.is_empty()).then(|| Arc::new(edges)))
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Active {
    expansions: Vec<Expanded>,
    version: Version,
    node: Option<NodeIx>,
}

fn range_of(ed: &Editor, buffer: BufferId, bounds: Bounds) -> Option<Range<Pos>> {
    let anchors = ed.buffers.get(buffer)?.anchors();
    let (start, end) = (anchors.pos(bounds.start)?, anchors.pos(bounds.end)?);
    Some(start..end.max(start))
}

pub(crate) fn inside(ed: &Editor, buffer: BufferId, head: Pos) -> bool {
    let Some(b) = ed.buffers.get(buffer) else {
        return false;
    };
    b.ext.get::<Active>().is_some_and(|active| {
        active.expansions.iter().any(|e| {
            range_of(ed, buffer, e.span).is_some_and(|r| r.start <= head && head <= r.end)
                && intact(ed, buffer, e)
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
            detached: Vec::new(),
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
                last_copy: Arc::clone(&default),
                default,
                used: false,
            }
        })
        .collect();
    order_fields(&mut fields);
    let span = bounds(&(0..template.text.len()));
    let exit = derived.anchors.create(exit_at, Gravity::Right);
    let (skeleton, edges) = skeleton(&template.text, span, parts);
    let expanded = Expanded {
        created: None,
        edges,
        skeleton,
        span,
        fields,
        exit,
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
    heads_of(ed, view, buffer)
        .into_iter()
        .map(|head| {
            let e = &active.expansions[innermost(ed, buffer, &active.expansions, head)?];
            let field = e.fields.get(e.current?)?;
            let range = range_of(ed, buffer, field.part.bounds)?;
            (!field.choices.is_empty() && (range.start..=range.end).contains(&head)).then_some(field)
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

pub(crate) fn choose(
    cx: &mut Cx<'_>,
    view: ViewId,
    buffer: BufferId,
    choices: &[Arc<str>],
    value: &str,
) -> Result<(), CmdError> {
    let ed = cx.editor();
    ed.flush(buffer);
    let fields: Vec<_> = choice_fields(ed, view, buffer)
        .into_iter()
        .map(|field| field.filter(|f| &*f.choices == choices).map(|f| f.part.bounds))
        .collect();
    let mut ranges: Vec<_> = fields
        .iter()
        .flatten()
        .filter_map(|f| range_of(ed, buffer, *f))
        .collect();
    ranges.sort_by_key(|r| std::cmp::Reverse(r.start));
    ranges.dedup();
    for range in ranges {
        cx.edit(buffer)
            .map_err(|e| CmdError::user(e.to_string()))?
            .replace(range, value)
            .map_err(|e| CmdError::user(e.to_string()))?;
    }
    let ed = cx.editor();
    ed.flush(buffer);
    let selected: Vec<_> = fields
        .into_iter()
        .flatten()
        .filter_map(|bounds| range_of(ed, buffer, bounds))
        .collect();
    if let Some(v) = ed.views.get_mut(view) {
        v.sels.update(|_, s| {
            if let Some(range) = selected.iter().find(|r| (r.start..=r.end).contains(&s.head)) {
                *s = field_selection(range.clone());
            }
        });
    }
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
    let holding: Vec<(usize, usize)> = e
        .fields
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.part.dead)
        .filter_map(|(i, f)| Some((i, range_of(ed, buffer, f.part.bounds)?)))
        .filter(|(_, r)| r.start <= head && head <= r.end)
        .map(|(i, r)| (i, r.len()))
        .collect();
    let current = e.current.filter(|c| holding.iter().any(|(i, _)| i == c));
    current.or_else(|| holding.iter().min_by_key(|(_, len)| *len).map(|(i, _)| *i))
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

fn fields_at(ed: &Editor, buffer: BufferId, e: &Expanded, heads: &[Pos]) -> Vec<usize> {
    let mut fields: Vec<usize> = heads.iter().filter_map(|h| field_at(ed, buffer, e, *h)).collect();
    fields.sort_unstable();
    fields.dedup();
    fields
}

fn heads_of(ed: &Editor, view: ViewId, buffer: BufferId) -> Vec<Pos> {
    ed.views
        .get(view)
        .filter(|v| v.buffer == buffer)
        .map(|v| v.sels.as_slice().iter().map(|s| s.head).collect())
        .unwrap_or_default()
}

fn settle_parts(ed: &mut Editor, buffer: BufferId, e: &Expanded, heads: &[Pos]) {
    for i in fields_at(ed, buffer, e, heads) {
        keep_apart(ed, buffer, e, Which::Field(i));
    }
}

pub(crate) fn mirrored(ed: &Editor, buffer: BufferId, heads: &[Pos]) -> bool {
    let Some(active) = ed.buffers.get(buffer).and_then(|b| b.ext.get::<Active>()) else {
        return false;
    };
    active.expansions.iter().any(|e| {
        fields_at(ed, buffer, e, heads)
            .into_iter()
            .flat_map(|i| e.fields_from(Some(i)))
            .any(|i| !e.fields[i].part.dead && e.fields[i].mirrors.iter().any(|m| !m.dead))
    })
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
    let heads = heads_of(ed, view, buffer);
    let Some(mut active) = ed
        .buffers
        .get(buffer)
        .and_then(|b| b.ext.get::<Active>())
        .cloned()
    else {
        return Ok(());
    };
    // Each level holds (snippet, field, edited directly).
    let mut levels: BTreeMap<usize, Vec<(usize, usize, bool)>> = BTreeMap::new();
    for (n, e) in active.expansions.iter_mut().enumerate() {
        settle_parts(ed, buffer, e, &heads);
        let mut touched = fields_at(ed, buffer, e, &heads);
        touched.extend(e.current);
        if let Some(field) = ed
            .views
            .get(view)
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
                    drop_nested(e, i);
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
                        mirror.detached.push((b.history().current(), true));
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
    if let Some((mut sels, kept)) = sels {
        sels.update(|_, s| {
            s.head = mapped(s.head, &moved);
            s.mark = s.mark.map(|m| mapped(m, &moved));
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

fn drop_nested(e: &mut Expanded, i: usize) {
    let nested: Vec<Which> = e
        .parts()
        .filter(|(_, part)| e.holds(i, part))
        .map(|(which, _)| which)
        .collect();
    for which in nested {
        let part = match which {
            Which::Field(j) => e.fields.get_mut(j).map(|f| &mut f.part),
            Which::Mirror(j, k) => e.fields.get_mut(j).and_then(|f| f.mirrors.get_mut(k)),
        };
        if let Some(part) = part {
            part.dead = true;
            part.detached.clear();
            part.pending = false;
        }
    }
}

fn innermost(ed: &Editor, buffer: BufferId, snippets: &[Expanded], head: Pos) -> Option<usize> {
    snippets
        .iter()
        .enumerate()
        .filter_map(|(n, e)| Some((n, range_of(ed, buffer, e.span)?)))
        .filter(|(_, r)| r.start <= head && head <= r.end)
        .min_by_key(|(n, r)| (r.len(), std::cmp::Reverse(*n)))
        .map(|(n, _)| n)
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
    let mut sels = ed
        .views
        .get(view)
        .map(|v| v.sels.as_slice().to_vec())
        .unwrap_or_default();
    let (mut kept, mut ended): (Vec<Expanded>, Vec<Expanded>) =
        active.expansions.into_iter().partition(|e| intact(ed, buffer, e));
    let mut stepped = vec![None; kept.len()];
    let mut finished: Vec<usize> = Vec::new();
    for sel in &mut sels {
        let Some(n) = innermost(ed, buffer, &kept, sel.head) else {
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
                if let Some(at) = ed.buffers.get(buffer).and_then(|b| b.anchors().pos(e.exit)) {
                    *sel = Selection::at(at);
                }
                finished.push(n);
            }
        }
        stepped[n] = Some(*sel);
    }
    let mut left = Vec::with_capacity(kept.len());
    for (n, e) in kept.into_iter().enumerate() {
        if finished.contains(&n) {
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

/// The region is shared. Only field marks belong to the new linear selection.
pub(super) fn settle(ed: &mut Editor, view: ViewId, buffer: BufferId) {
    ed.flush(buffer);
    let fields: FxHashSet<_> = current_ranges(ed, buffer).filter(|r| !r.is_empty()).collect();
    if let Some(v) = ed.views.get_mut(view) {
        v.sels.set_rect(false);
        let field = |s: &Selection| s.mark.is_some_and(|m| fields.contains(&(m..s.head)));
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
    let changed = active.version != b.version() && !undo;
    let saved_break = active.version != b.version() && exclude_saved_break(b, &active, undo);
    active.version = b.version();
    active.node = Some(node.1);
    let mut sync = false;
    let local = heads_of(ed, view, buffer);
    let heads: Vec<Pos> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buffer)
        .flat_map(|(_, v)| v.sels.as_slice().iter().map(|s| s.head).collect::<Vec<_>>())
        .collect();
    let count = active.expansions.len();
    active.expansions.retain_mut(|e| {
        let edited = changed && !local.is_empty() && e.created.is_some();
        e.created.get_or_insert(node);
        for m in e.fields.iter_mut().flat_map(|f| &mut f.mirrors) {
            if std::mem::take(&mut m.pending) {
                m.dead = changed;
                if changed {
                    m.detached.push((node.1, true));
                }
            }
        }
        if !undo {
            settle_parts(ed, buffer, e, &local);
        }
        let mut keep = intact(ed, buffer, e)
            && range_of(ed, buffer, e.span)
                .is_some_and(|r| heads.iter().any(|h| r.start <= *h && *h <= r.end));
        if keep
            && let Some(edges) = &mut e.edges
            && let Some(b) = ed.buffers.get_mut(buffer)
        {
            keep = Arc::make_mut(edges).update(b, undo);
        }
        if !keep {
            release(ed, buffer, e);
        } else if undo && let Some(b) = ed.buffers.get(buffer) {
            let history = b.history();
            let at = history.region_restored().unwrap_or(node.1);
            for field in &mut e.fields {
                let restored = text_of(ed, buffer, field.part.bounds);
                field.used = restored.as_ref() != Some(&field.default);
                if !field.mirrors.is_empty()
                    && let Some(text) = restored
                {
                    field.last_copy = text;
                    for m in field.mirrors.iter_mut().filter(|m| !m.detached.is_empty()) {
                        let state = m.detached.iter().rev().find(|(n, _)| history.is_ancestor(*n, at));
                        m.dead = matches!(state, Some((_, true)));
                        if let Some(&(since, true)) = state
                            && history.region_undid(since)
                        {
                            m.dead = false;
                            m.detached.push((node.1, false));
                        }
                    }
                }
            }
        } else if edited {
            for i in fields_at(ed, buffer, e, &local) {
                e.fields[i].used |= !saved_break;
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
