// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A section's identity hashes its `(type, value)` path and distinguishes equal siblings.
//! The diff compares content separately so unchanged subtrees can move intact.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::{ItemKey, KeymapId, Payload, Pos};
use ned_text::{SpanProps, Text};
use rustc_hash::FxHashMap;

use super::build::{SectionWriter, Stamper, data_hash};
use super::visibility::VisibilitySnapshot;
use crate::list::index::Item;
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

/// Writes a deferred body into the open section on expansion or when its stub is loaded.
pub type Washer = Arc<dyn Fn(&mut SectionWriter) + Send + Sync>;

#[derive(Clone, Debug)]
pub struct Node {
    pub ty: Arc<str>,
    pub value: Arc<str>,
    pub key: u64,
    pub parent: Option<u32>,
    /// Its place among its parent's children.
    pub index: u32,
    /// Its child sections, in position order.
    pub children: Vec<u32>,
    pub depth: u8,
    /// Whole lines, including the heading and all descendants.
    pub range: Range<Pos>,
    pub heading: Range<Pos>,
    /// The content hash covers text, runs and item ranges relative to the section's start, plus
    /// the identities, visibility and lazy state of the sections in it.
    pub hash: u64,
    pub heading_hash: u64,
    /// The lead ends at the first child, possibly inside the heading, or at the section end.
    pub lead_end: Pos,
    pub lead_hash: u64,
    pub hidden: bool,
    pub keymap: Option<KeymapId>,
    pub item: Option<u32>,
    /// Exclusive end of the subtree's items in document order.
    pub items_end: u32,
    /// Whether a washer stands in for its body (hidden until expanded, or a large body's stub).
    pub lazy: bool,
    /// Estimated line count for a lazy body.
    pub body_lines: usize,
    /// Preferred replacement when this section disappears, e.g. `unstaged` for `staged`.
    pub related: Option<Arc<str>>,
}

impl Node {
    pub fn body(&self) -> Range<Pos> {
        self.heading.end..self.range.end
    }

    /// The indices of the items written inside it (its own item excluded), in the document's items.
    pub fn inner_items(&self) -> Range<u32> {
        self.item.map_or(0, |i| i + 1)..self.items_end
    }

    pub fn same(&self, other: &Node) -> bool {
        self.key == other.key && self.ty == other.ty && self.value == other.value
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ItemMeta {
    pub(crate) range: Range<Pos>,
    /// Own section or innermost enclosing section, with 0 for the document.
    pub(crate) node: u32,
    pub(crate) section: bool,
    /// The hash of its kind, target, stamp and flags except `HIDDEN` and `VISITED`. Folding controls
    /// `HIDDEN`, and renewal preserves visits. An unstamped payload or custom target gives `None`,
    /// so the item takes new data on every render.
    pub(crate) data: Option<u64>,
}

/// Node 0 represents the whole document.
#[derive(Clone, Debug, Default)]
pub struct IdentityTable {
    pub(crate) nodes: Vec<Node>,
    pub(crate) by_key: FxHashMap<u64, u32>,
    pub(crate) items: Vec<ItemMeta>,
    /// The table's serial number (0 for no document). A patch can reuse items only if it was
    /// diffed against the table that installed them.
    pub(crate) serial: u64,
}

impl IdentityTable {
    pub fn get(&self, i: u32) -> Option<&Node> {
        self.nodes.get(i as usize)
    }

    pub fn find(&self, key: u64) -> Option<u32> {
        self.by_key.get(&key).copied()
    }

    pub fn find_same(&self, node: &Node) -> Option<u32> {
        self.find(node.key)
            .filter(|&i| self.get(i).is_some_and(|mine| mine.same(node)))
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The nodes, the document first, then the sections in position order.
    pub fn iter(&self) -> impl Iterator<Item = (u32, &Node)> + '_ {
        self.nodes.iter().enumerate().map(|(i, n)| (index(i), n))
    }

    /// Each subtree is contiguous because parents precede their children in position order.
    pub fn subtree(&self, i: u32) -> Range<u32> {
        let mut last = i;
        while let Some(&child) = self.get(last).and_then(|n| n.children.last()) {
            last = child;
        }
        i..last.saturating_add(1).min(index(self.nodes.len()))
    }

    pub fn innermost(&self, p: Pos) -> Option<u32> {
        let mut at = 0_u32;
        let mut found = None;
        loop {
            let node = self.get(at)?;
            let next = node
                .children
                .partition_point(|&c| self.get(c).is_some_and(|c| c.range.start <= p));
            let child = next
                .checked_sub(1)
                .map(|i| node.children[i])
                .filter(|&c| self.get(c).is_some_and(|c| p < c.range.end));
            match child {
                Some(c) => {
                    found = Some(c);
                    at = c;
                }
                None => return found,
            }
        }
    }

    /// The identity path of node `i`, innermost first: `[("hunk", h), ("file", f), ("unstaged", "")]`.
    pub fn path(&self, i: u32) -> Vec<(Arc<str>, Arc<str>)> {
        let mut path = Vec::new();
        let mut at = Some(i);
        while let Some(node) = at.and_then(|i| self.get(i)) {
            if node.parent.is_some() {
                path.push((Arc::clone(&node.ty), Arc::clone(&node.value)));
            }
            at = node.parent;
        }
        path
    }
}

#[derive(Clone)]
pub struct Section {
    pub ty: Arc<str>,
    pub value: Value,
    pub hidden: bool,
    pub keymap: Option<KeymapId>,
    pub children: Vec<ItemKey>,
    pub washer: Option<Washer>,
}

impl std::fmt::Debug for Section {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Section")
            .field("ty", &self.ty)
            .field("value", &self.value)
            .field("hidden", &self.hidden)
            .field("keymap", &self.keymap)
            .field("children", &self.children)
            .field("washer", &self.washer.is_some())
            .finish()
    }
}

#[derive(Clone)]
pub struct SectionDoc {
    pub(crate) text: Text,
    pub(crate) runs: Vec<(Range<Pos>, SpanProps)>,
    pub(crate) items: Vec<(Range<Pos>, Item)>,
    /// Parent indices refer to items. A section can contain several items.
    pub(crate) parents: Vec<Option<u32>>,
    pub(crate) folds: Vec<Range<Pos>>,
    pub(crate) ids: IdentityTable,
    pub(crate) washers: Vec<(u32, Washer)>,
    pub(crate) data: Option<Payload>,
    pub(crate) item_nodes: Vec<u32>,
    /// Indexed by node, including the document root.
    pub(crate) stamps: Vec<Option<u64>>,
    /// Each fallback stamper and the first item index it applies to.
    pub(crate) stampers: Vec<(u32, Stamper)>,
}

impl std::fmt::Debug for SectionDoc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SectionDoc")
            .field("len", &self.text.len())
            .field("runs", &self.runs.len())
            .field("items", &self.items.len())
            .field("folds", &self.folds.len())
            .field("sections", &self.ids.len())
            .finish_non_exhaustive()
    }
}

impl SectionDoc {
    pub fn build(f: impl FnOnce(&mut SectionWriter)) -> Self {
        let mut w = SectionWriter::new();
        f(&mut w);
        w.finish()
    }

    pub fn build_with(vis: Arc<VisibilitySnapshot>, f: impl FnOnce(&mut SectionWriter)) -> Self {
        let mut w = SectionWriter::with_visibility(vis);
        f(&mut w);
        w.finish()
    }

    pub fn text(&self) -> &Text {
        &self.text
    }

    pub fn runs(&self) -> &[(Range<Pos>, SpanProps)] {
        &self.runs
    }

    /// A section's item precedes all items inside it, even at the same position.
    pub fn items(&self) -> &[(Range<Pos>, Item)] {
        &self.items
    }

    /// The folded ranges are the bodies of hidden sections, in whole lines. Empty bodies and
    /// folds contained in another fold are omitted.
    pub fn folds(&self) -> &[Range<Pos>] {
        &self.folds
    }

    pub fn ids(&self) -> &IdentityTable {
        &self.ids
    }

    pub fn data(&self) -> Option<&Payload> {
        self.data.as_ref()
    }

    /// Leave item hashing to the diff so asynchronous renders can do it off the core.
    pub(crate) fn describe_items(&mut self) {
        if self.ids.items.len() == self.items.len() {
            return;
        }
        let mut stampers = self.stampers.iter().peekable();
        let mut stamper: Option<Stamper> = None;
        let nodes = &self.ids.nodes;
        self.ids.items = self
            .items
            .iter()
            .zip(&self.item_nodes)
            .enumerate()
            .map(|(i, ((range, item), &node))| {
                while let Some((_, next)) = stampers.next_if(|(from, _)| *from as usize <= i) {
                    stamper = Some(*next);
                }
                let section = nodes.get(node as usize).is_some_and(|n| n.item == Some(index(i)));
                let own = if section {
                    self.stamps.get(node as usize).copied().flatten()
                } else {
                    None
                };
                let stamp = own.or_else(|| stamper.and_then(|stamp_of| stamp_of(item)));
                ItemMeta {
                    range: range.clone(),
                    node,
                    section,
                    data: data_hash(item, stamp),
                }
            })
            .collect();
    }
}

pub(crate) fn index(i: usize) -> u32 {
    u32::try_from(i).unwrap_or(u32::MAX)
}

pub(crate) fn next_serial() -> u64 {
    static SERIALS: AtomicU64 = AtomicU64::new(1);
    SERIALS.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
