// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Sections end on whole lines. The writer needs no editor borrow, so Rust builders can
//! run on the CPU pool and Lua builders on the core.

use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use ned_base::{FaceId, KeymapId, Payload, Pos};
use ned_text::{SpanProps, Text};
use rustc_hash::{FxHashMap, FxHasher};

use super::doc::{IdentityTable, Node, SectionDoc, Washer, index, next_serial};
use super::visibility::VisibilitySnapshot;
use crate::list::index::{Item, ItemFlags, ItemKind, Target};
use crate::registry::{RegisterError, Registrar};

pub const LARGE_BODY_LINES: usize = 5_000;

pub const LARGE_BODY_STUB: &str = "large diff — `fold.toggle` loads it";

#[derive(Clone, Debug)]
pub struct SectionSpec {
    pub ty: Arc<str>,
    pub value: Arc<str>,
    /// Whether its body starts folded away (the visibility cache overrides it).
    pub hidden: bool,
    pub keymap: Option<KeymapId>,
    /// Its item; a `Section` item of its depth when `None`. The writer sets the item's depth, its parent,
    /// and its `HIDDEN` flag when an enclosing section is folded.
    pub item: Option<Item>,
    /// The type of the top-level section that takes its place first when a render drops it
    /// ([`Node::related`](super::doc::Node::related)).
    pub related: Option<Arc<str>>,
    /// What its item's payload depends on beyond its text, hashed ([`SectionSpec::stamp`]).
    pub stamp: Option<u64>,
}

impl SectionSpec {
    pub fn new(ty: &str, value: &str) -> Self {
        SectionSpec {
            ty: Arc::from(ty),
            value: Arc::from(value),
            hidden: false,
            keymap: None,
            item: None,
            related: None,
            stamp: None,
        }
    }

    #[must_use]
    pub fn hidden(mut self, hidden: bool) -> Self {
        self.hidden = hidden;
        self
    }

    /// Sets the section's keymap for text where no inner section supplies one.
    #[must_use]
    pub fn keymap(mut self, keymap: KeymapId) -> Self {
        self.keymap = Some(keymap);
        self
    }

    #[must_use]
    pub fn item(mut self, item: Item) -> Self {
        self.item = Some(item);
        self
    }

    #[must_use]
    pub fn related(mut self, ty: &str) -> Self {
        self.related = Some(Arc::from(ty));
        self
    }

    /// Stamp payload dependencies outside the text, such as a file's index in a change list.
    /// Without a stamp the diff cannot reuse the payload.
    #[must_use]
    pub fn stamp(mut self, stamp: u64) -> Self {
        self.stamp = Some(stamp);
        self
    }
}

struct Written {
    field: Option<Arc<str>>,
    range: Range<Pos>,
    face: Option<FaceId>,
    node: u32,
}

pub struct SectionWriter {
    text: String,
    written: Vec<Written>,
    items: Vec<(Range<Pos>, Item)>,
    /// The section of each item: its own for a section's item, else the innermost around it.
    item_nodes: Vec<u32>,
    stamps: Vec<Option<u64>>,
    parents: Vec<Option<u32>>,
    nodes: Vec<Node>,
    by_key: FxHashMap<u64, u32>,
    /// Count equal siblings by `(parent, type, value)` to distinguish their identities.
    occurrences: FxHashMap<u64, u32>,
    open: Vec<u32>,
    headed: Vec<bool>,
    /// Count open folded sections so leaving an inner one keeps the outer body hidden.
    folded: usize,
    washers: Vec<(u32, Washer)>,
    visibility: Option<Arc<VisibilitySnapshot>>,
    data: Option<Payload>,
    /// Each fallback stamper and the first item index it applies to.
    stampers: Vec<(u32, Stamper)>,
}

pub type Stamper = fn(&Item) -> Option<u64>;

impl Default for SectionWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl SectionWriter {
    pub fn new() -> Self {
        let root = Node {
            ty: Arc::from(""),
            value: Arc::from(""),
            key: 0,
            parent: None,
            index: 0,
            children: Vec::new(),
            depth: 0,
            range: 0..0,
            heading: 0..0,
            hash: 0,
            heading_hash: 0,
            lead_end: 0,
            lead_hash: 0,
            hidden: false,
            keymap: None,
            item: None,
            items_end: 0,
            lazy: false,
            body_lines: 0,
            related: None,
        };
        SectionWriter {
            text: String::new(),
            written: Vec::new(),
            items: Vec::new(),
            item_nodes: Vec::new(),
            stamps: vec![None],
            parents: Vec::new(),
            nodes: vec![root],
            by_key: FxHashMap::default(),
            occurrences: FxHashMap::default(),
            open: vec![0],
            headed: vec![true],
            folded: 0,
            washers: Vec::new(),
            visibility: None,
            data: None,
            stampers: Vec::new(),
        }
    }

    pub fn with_visibility(vis: Arc<VisibilitySnapshot>) -> Self {
        SectionWriter {
            visibility: Some(vis),
            ..Self::new()
        }
    }

    pub fn pos(&self) -> Pos {
        self.text.len()
    }

    /// Install the shared data with the text so commands always read the displayed snapshot.
    pub fn data(&mut self, data: Payload) -> &mut Self {
        self.data = Some(data);
        self
    }

    /// Applies to subsequent items without a [`SectionSpec::stamp`].
    pub fn stamp_with(&mut self, stamper: Stamper) -> &mut Self {
        self.stampers.push((index(self.items.len()), stamper));
        self
    }

    pub fn section(&mut self, ty: &str, value: &str, body: impl FnOnce(&mut SectionWriter)) -> &mut Self {
        self.section_with(SectionSpec::new(ty, value), body)
    }

    pub fn section_with(&mut self, spec: SectionSpec, body: impl FnOnce(&mut SectionWriter)) -> &mut Self {
        self.open(spec);
        body(self);
        self.close();
        self
    }

    pub fn open(&mut self, spec: SectionSpec) {
        self.end_line();
        let parent = self.current();
        let depth = self.nodes[parent as usize].depth.saturating_add(1);
        let key = self.unique_key(parent, &spec.ty, &spec.value);
        let hidden = self
            .visibility
            .as_ref()
            .and_then(|v| v.hidden_at(key, depth))
            .unwrap_or(spec.hidden);
        let start = self.pos();
        let id = index(self.nodes.len());
        let mut item = spec
            .item
            .unwrap_or_else(|| Item::new(ItemKind::Section { depth }));
        if let ItemKind::Section { depth: d } = &mut item.kind {
            *d = depth;
        }
        if self.folded > 0 {
            item.flags |= ItemFlags::HIDDEN;
        }
        item.parent = None;
        if hidden {
            self.folded += 1;
        }
        let item_index = index(self.items.len());
        self.item_nodes.push(id);
        self.stamps.push(spec.stamp);
        self.items.push((start..start, item));
        self.parents.push(self.nodes[parent as usize].item);
        let siblings = &mut self.nodes[parent as usize].children;
        let sibling_index = index(siblings.len());
        siblings.push(id);
        self.nodes.push(Node {
            ty: spec.ty,
            value: spec.value,
            key,
            parent: Some(parent),
            index: sibling_index,
            children: Vec::new(),
            depth,
            range: start..start,
            heading: start..start,
            hash: 0,
            heading_hash: 0,
            lead_end: start,
            lead_hash: 0,
            hidden,
            keymap: spec.keymap,
            item: Some(item_index),
            items_end: item_index + 1,
            lazy: false,
            body_lines: 0,
            related: spec.related,
        });
        self.by_key.insert(key, id);
        self.open.push(id);
        self.headed.push(false);
    }

    pub fn close(&mut self) {
        if self.open.len() < 2 {
            return;
        }
        self.end_line();
        let end = self.pos();
        let id = self.current();
        let headed = self.headed.pop().unwrap_or(true);
        self.open.pop();
        let node = &mut self.nodes[id as usize];
        if node.hidden {
            self.folded = self.folded.saturating_sub(1);
        }
        node.range.end = end;
        if !headed {
            node.heading.end = first_line_end(&self.text, node.range.clone());
        }
        node.items_end = index(self.items.len());
        if let Some(item) = node.item {
            self.items[item as usize].0.end = end;
        }
    }

    /// Pass empty text to finish a heading written in several faces.
    pub fn heading(&mut self, text: &str, face: Option<FaceId>) -> &mut Self {
        self.insert(text, face);
        self.end_line();
        let at = self.pos();
        let id = self.current() as usize;
        if let Some(headed) = self.headed.last_mut() {
            *headed = true;
        }
        self.nodes[id].heading.end = at;
        self
    }

    pub fn insert(&mut self, text: &str, face: Option<FaceId>) -> &mut Self {
        self.push(text, face);
        self
    }

    /// Writes a named field so commands can identify its operand independently of the displayed text.
    pub fn field(&mut self, text: &str, face: FaceId, field: Arc<str>) -> &mut Self {
        self.push_field(text, Some(face), Some(field));
        self
    }

    pub fn line(&mut self, text: &str, face: Option<FaceId>) -> &mut Self {
        self.push(text, face);
        self.newline();
        self
    }

    pub fn item(&mut self, text: &str, face: Option<FaceId>, mut item: Item) -> &mut Self {
        if self.folded > 0 {
            item.flags |= ItemFlags::HIDDEN;
        }
        item.parent = None;
        self.end_line();
        let start = self.pos();
        self.line(text.strip_suffix('\n').unwrap_or(text), face);
        let node = self.current();
        self.item_nodes.push(node);
        self.items.push((start..self.pos(), item));
        self.parents.push(self.nodes[node as usize].item);
        self
    }

    pub fn keymap(&mut self, keymap: KeymapId) -> &mut Self {
        let id = self.current() as usize;
        if id > 0 {
            self.nodes[id].keymap = Some(keymap);
        }
        self
    }

    /// Hidden bodies wait for expansion and large visible bodies show a stub.
    /// Previously loaded bodies are always written immediately.
    pub fn lazy(&mut self, lines: usize, washer: Washer) -> &mut Self {
        let id = self.current();
        let (key, hidden) = (self.nodes[id as usize].key, self.nodes[id as usize].hidden);
        let loaded = id == 0 || self.visibility.as_ref().is_some_and(|v| v.loaded(key));
        if loaded || (!hidden && lines <= LARGE_BODY_LINES) {
            washer(self);
            return self;
        }
        if !hidden {
            self.line(LARGE_BODY_STUB, None);
        }
        self.nodes[id as usize].lazy = true;
        self.nodes[id as usize].body_lines = lines;
        self.washers.push((id, washer));
        self
    }

    /// Never stub a visible list, however long it is. Its entries can defer their own bodies.
    pub fn deferred(&mut self, washer: Washer) -> &mut Self {
        self.lazy(0, washer)
    }

    pub fn finish(mut self) -> SectionDoc {
        while self.open.len() > 1 {
            self.close();
        }
        let len = self.pos();
        self.nodes[0].range = 0..len;
        self.nodes[0].items_end = index(self.items.len());
        let runs = self.runs();
        hash_nodes(&mut self.nodes, &self.text, &runs, &self.items, &self.item_nodes);
        let folds = folds(&self.nodes);
        SectionDoc {
            text: Text::from(self.text.as_str()),
            runs: runs.into_iter().map(|(range, props, _)| (range, props)).collect(),
            items: self.items,
            parents: self.parents,
            folds,
            ids: IdentityTable {
                nodes: self.nodes,
                by_key: self.by_key,
                items: Vec::new(),
                serial: next_serial(),
            },
            washers: self.washers,
            data: self.data,
            item_nodes: self.item_nodes,
            stamps: self.stamps,
            stampers: self.stampers,
        }
    }

    fn current(&self) -> u32 {
        self.open.last().copied().unwrap_or(0)
    }

    fn end_line(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.newline();
        }
    }

    fn newline(&mut self) {
        let (node, at) = (self.current(), self.pos());
        let face = self
            .written
            .last()
            .filter(|w| w.node == node && w.range.end == at)
            .and_then(|w| w.face);
        self.push("\n", face);
    }

    fn push(&mut self, text: &str, face: Option<FaceId>) {
        self.push_field(text, face, None);
    }

    fn push_field(&mut self, text: &str, face: Option<FaceId>, field: Option<Arc<str>>) {
        if text.is_empty() {
            return;
        }
        let (node, start) = (self.current(), self.pos());
        self.text.push_str(text);
        let end = self.pos();
        match self.written.last_mut() {
            Some(last)
                if last.node == node
                    && last.face == face
                    && last.field == field
                    && last.range.end == start =>
            {
                last.range.end = end;
            }
            _ => self.written.push(Written {
                range: start..end,
                field,
                face,
                node,
            }),
        }
    }

    /// The root has key zero. Equal siblings are numbered from zero.
    pub fn section_key(parent: u64, ty: &str, value: &str, nth: u32) -> u64 {
        let mut h = FxHasher::default();
        (parent, ty, value, nth).hash(&mut h);
        h.finish()
    }

    /// On a collision or the root's reserved key zero, try the next sibling number.
    fn unique_key(&mut self, parent: u32, ty: &str, value: &str) -> u64 {
        let parent_key = self.nodes[parent as usize].key;
        let mut base = FxHasher::default();
        (parent_key, ty, value).hash(&mut base);
        let nth = self.occurrences.entry(base.finish()).or_insert(0);
        loop {
            let key = Self::section_key(parent_key, ty, value, *nth);
            *nth = nth.saturating_add(1);
            if key != 0 && !self.by_key.contains_key(&key) {
                return key;
            }
        }
    }

    fn runs(&self) -> Vec<(Range<Pos>, SpanProps, u32)> {
        let keymaps = effective_keymaps(&self.nodes);
        let mut runs: Vec<(Range<Pos>, SpanProps, u32)> = Vec::with_capacity(self.written.len());
        for w in &self.written {
            let keymap = keymaps[w.node as usize];
            if w.face.is_none() && keymap.is_none() {
                continue;
            }
            if let Some((range, props, node)) = runs.last_mut()
                && *node == w.node
                && range.end == w.range.start
                && props.field == w.field
                && props.face == w.face
                && props.keymap == keymap
            {
                range.end = w.range.end;
                continue;
            }
            let props = SpanProps {
                field: w.field.clone(),
                face: w.face,
                keymap,
                ..SpanProps::default()
            };
            runs.push((w.range.clone(), props, w.node));
        }
        runs
    }
}

fn first_line_end(text: &str, range: Range<Pos>) -> Pos {
    text[range.clone()]
        .find('\n')
        .map_or(range.end, |i| range.start + i + 1)
}

/// Parents precede children, so each inherited keymap is already resolved.
fn effective_keymaps(nodes: &[Node]) -> Vec<Option<KeymapId>> {
    let mut out: Vec<Option<KeymapId>> = Vec::with_capacity(nodes.len());
    for node in nodes {
        let inherited = node.parent.and_then(|p| out[p as usize]);
        out.push(node.keymap.or(inherited));
    }
    out
}

/// Hash each node's own text once and include child hashes bottom-up. Relative positions
/// let the diff reuse a whole subtree even when it moves.
fn hash_nodes(
    nodes: &mut [Node],
    text: &str,
    runs: &[(Range<Pos>, SpanProps, u32)],
    items: &[(Range<Pos>, Item)],
    item_nodes: &[u32],
) {
    let mut own_runs: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (i, (_, _, node)) in runs.iter().enumerate() {
        own_runs[*node as usize].push(i);
    }
    let mut own_items: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (i, &node) in item_nodes.iter().enumerate() {
        if nodes[node as usize].item != Some(index(i)) {
            own_items[node as usize].push(i);
        }
    }
    for id in (0..nodes.len()).rev() {
        let node = &nodes[id];
        let start = node.range.start;
        let lead_end = node
            .children
            .first()
            .map_or(node.range.end, |&c| nodes[c as usize].range.start);
        let mut h = FxHasher::default();
        (&node.ty, &node.value, node.hidden, node.lazy, node.heading.len()).hash(&mut h);
        let mut at = start;
        for &c in &node.children {
            let child = &nodes[c as usize];
            text.as_bytes()[at..child.range.start].hash(&mut h);
            (child.range.start - start, child.range.len(), child.hash).hash(&mut h);
            at = child.range.end;
        }
        text.as_bytes()[at..node.range.end].hash(&mut h);
        let mut heading = FxHasher::default();
        text.as_bytes()[node.heading.clone()].hash(&mut heading);
        // Include every run over the heading. Without an explicit heading a section uses its
        // first line, which may be its first child's.
        let over = runs.partition_point(|(r, _, _)| r.end <= node.heading.start);
        for (range, props, _) in runs[over..]
            .iter()
            .take_while(|(r, _, _)| r.start < node.heading.end)
        {
            let (from, to) = (
                range.start.max(node.heading.start),
                range.end.min(node.heading.end),
            );
            (from - start, to - from, props.face, props.keymap, &props.field).hash(&mut heading);
        }
        let mut lead = FxHasher::default();
        text.as_bytes()[start..lead_end].hash(&mut lead);
        for &r in &own_runs[id] {
            let (range, props, _) = &runs[r];
            let rel = (
                range.start - start,
                range.len(),
                props.face,
                props.keymap,
                &props.field,
            );
            rel.hash(&mut h);
            if range.start < lead_end {
                rel.hash(&mut lead);
            }
        }
        for &i in &own_items[id] {
            let range = &items[i].0;
            let rel = (range.start - start, range.len());
            rel.hash(&mut h);
            if range.start < node.heading.end {
                rel.hash(&mut heading);
            }
            if range.start < lead_end {
                rel.hash(&mut lead);
            }
        }
        let (hash, heading_hash, lead_hash) = (h.finish(), heading.finish(), lead.finish());
        let node = &mut nodes[id];
        node.hash = hash;
        node.heading_hash = heading_hash;
        node.lead_end = lead_end;
        node.lead_hash = lead_hash;
    }
}

pub(crate) fn data_hash(item: &Item, stamp: Option<u64>) -> Option<u64> {
    let custom = matches!(item.target, Some(Target::Custom(_)));
    if (custom || item.payload.is_some()) && stamp.is_none() {
        return None;
    }
    let mut h = FxHasher::default();
    item.kind.hash(&mut h);
    item.mouse.hash(&mut h);
    (item.flags - (ItemFlags::HIDDEN | ItemFlags::VISITED)).hash(&mut h);
    if let Some(target) = &item.target {
        hash_target(target, &mut h);
    }
    stamp.hash(&mut h);
    Some(h.finish())
}

/// Hashes `target` into `h`; a custom target adds nothing, as only its stamp can compare it.
fn hash_target(target: &Target, h: &mut FxHasher) {
    match target {
        Target::Location { file, at, end } => (0_u8, file, at, end).hash(h),
        Target::Buffer(buffer) => (1_u8, buffer).hash(h),
        Target::Dir(path) => (2_u8, path).hash(h),
        Target::Commit { repo, oid } => (3_u8, repo, oid).hash(h),
        Target::Url(url) => (4_u8, url).hash(h),
        Target::Help(help) => (5_u8, help).hash(h),
        Target::Custom(_) => {}
    }
}

fn folds(nodes: &[Node]) -> Vec<Range<Pos>> {
    let mut folds: Vec<Range<Pos>> = Vec::new();
    for node in nodes.iter().skip(1) {
        let body = node.body();
        if !node.hidden || body.is_empty() {
            continue;
        }
        if folds
            .last()
            .is_some_and(|last| last.start <= body.start && body.end <= last.end)
        {
            continue;
        }
        folds.push(body);
    }
    folds
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keymaps_cover_their_sections_innermost_first() {
        let doc = SectionDoc::build(|w| {
            w.section_with(SectionSpec::new("file", "a").keymap(KeymapId(7)), |w| {
                w.heading("a", None);
                w.section_with(SectionSpec::new("hunk", "h").keymap(KeymapId(8)), |w| {
                    w.line("+x", None);
                });
                w.line("tail", None);
            });
        });
        let maps: Vec<(Range<Pos>, Option<KeymapId>)> =
            doc.runs().iter().map(|(r, p)| (r.clone(), p.keymap)).collect();
        assert_eq!(
            maps,
            vec![
                (0..2, Some(KeymapId(7))),
                (2..5, Some(KeymapId(8))),
                (5..10, Some(KeymapId(7)))
            ]
        );
    }
}
