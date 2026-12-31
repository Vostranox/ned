// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ops::Range;

use ned_base::{NamespaceId, Pos, ViewId};

use super::anchor::assoc;
use crate::change::ChangeSet;
use crate::decor::{DecorFilter, DecorScope, Decoration};

#[derive(Default)]
pub struct Decorations {
    items: Vec<Item>,
    next: u64,
}

struct Item {
    ns: NamespaceId,
    /// The handle doubles as insertion order.
    handle: u64,
    range: Range<Pos>,
    deco: Decoration,
}

impl Decorations {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn replace(&mut self, ns: NamespaceId, within: Option<Range<Pos>>, d: Vec<Decoration>) {
        self.items.retain(|item| {
            let inside = within
                .as_ref()
                .is_none_or(|w| w.start <= item.range.start && item.range.end <= w.end);
            item.ns != ns || !inside
        });
        for deco in d {
            self.add(ns, deco);
        }
    }

    pub fn add(&mut self, ns: NamespaceId, d: Decoration) -> u64 {
        let handle = self.next;
        self.next += 1;
        self.items.push(Item {
            ns,
            handle,
            range: d.range.start..d.range.end.max(d.range.start),
            deco: d,
        });
        handle
    }

    pub fn remove(&mut self, handle: u64) {
        self.items.retain(|item| item.handle != handle);
    }

    pub fn query(&self, r: Range<Pos>, f: &DecorFilter) -> Vec<(Range<Pos>, NamespaceId, &Decoration)> {
        let mut found: Vec<&Item> = self
            .items
            .iter()
            .filter(|item| {
                f.namespaces
                    .as_ref()
                    .is_none_or(|wanted| wanted.contains(&item.ns))
            })
            .filter(|item| super::interval::overlaps(&item.range, &r) && f.passes(&item.deco))
            .collect();
        found.sort_by_key(|item| (item.deco.priority, item.ns, item.range.start, item.handle));
        found
            .into_iter()
            .map(|item| (item.range.clone(), item.ns, &item.deco))
            .collect()
    }

    pub fn apply(&mut self, cs: &ChangeSet) {
        self.items.retain_mut(|item| {
            let was_empty = item.range.is_empty();
            let end = cs.map(item.range.end, assoc(item.deco.gravity.1));
            let start = cs.map(item.range.start, assoc(item.deco.gravity.0)).min(end);
            item.range = start..end;
            was_empty || start < end || !item.deco.evaporate
        });
    }

    pub fn forget_view(&mut self, view: ViewId) {
        self.items
            .retain(|item| item.deco.scope != DecorScope::View(view));
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}
