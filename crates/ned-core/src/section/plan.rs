// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Plan changes to items and fringe marks by merging matched pairs in document order.
//! Position alone cannot identify an item. A new empty section can start where two kept
//! ranges meet.

use std::ops::Range;

use ned_base::Pos;

use crate::list::index::gallop;

use super::doc::{IdentityTable, Node, index};
use super::installer::ITEM_WORK;
use super::keyed::{Kept, Matched};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Run {
    Kept {
        old: u32,
        len: u32,
    },
    /// Count of consecutive entries from the plan's fresh items.
    Fresh(u32),
}

/// A section matched by identity whose item needs a new range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Dirty {
    pub(crate) old: u32,
    pub(crate) new: u32,
    /// Whether its item takes the new document's data: its data hash differs, or cannot be compared.
    pub(crate) renew: bool,
}

/// Include the end of the replaced range because a kept heading may start there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    pub(crate) range: Range<Pos>,
    pub(crate) nodes: Range<u32>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RenderPlan {
    /// Without a matching base table, replace every item and mark.
    pub(crate) keyed: bool,
    /// Reuse items only if this serial matches the table that installed them.
    pub(crate) prev: u64,
    pub(crate) runs: Vec<Run>,
    pub(crate) doomed: Vec<u32>,
    pub(crate) fresh: Vec<u32>,
    /// Matched sections whose text was not kept whole, in document order.
    pub(crate) dirty: Vec<Dirty>,
    /// The kept items whose data is new: old index, new index.
    pub(crate) renewed: Vec<(u32, u32)>,
    /// The kept items whose range is set again: empty ones where replaced text ends, which an insertion
    /// there would leave before it. Old index, new index.
    pub(crate) edges: Vec<(u32, u32)>,
    pub(crate) windows: Vec<Window>,
    /// Mark positions in kept text outside the replacement windows.
    pub(crate) points: Vec<Pos>,
}

impl RenderPlan {
    pub(crate) fn full(next: &IdentityTable, len: Pos) -> Self {
        let count = index(next.items.len());
        RenderPlan {
            runs: if count > 0 {
                vec![Run::Fresh(count)]
            } else {
                Vec::new()
            },
            fresh: (0..count).collect(),
            windows: vec![Window {
                range: 0..len,
                nodes: 1..index(next.len()).max(1),
            }],
            ..RenderPlan::default()
        }
    }

    pub(crate) fn work(&self) -> usize {
        let marks: usize = self.windows.iter().map(|w| w.nodes.len() + 4).sum();
        ITEM_WORK * (self.doomed.len() + self.fresh.len())
            + 4 * self.dirty.len()
            + self.renewed.len()
            + self.edges.len()
            + marks
            + 4 * self.points.len()
    }
}

pub(crate) fn plan(
    prev: &IdentityTable,
    next: &IdentityTable,
    kept: &[(Range<Pos>, Range<Pos>)],
    matched: &[Matched],
    len: Pos,
) -> RenderPlan {
    if prev.is_empty() {
        return RenderPlan::full(next, len);
    }
    let old_len = prev.get(0).map_or(0, |root| root.range.end);
    let mut planner = Planner {
        prev,
        next,
        kept,
        kept_at: 0,
        old_at: 0,
        new_at: 0,
        plan: RenderPlan {
            keyed: true,
            prev: prev.serial,
            windows: windows(next, kept, old_len, len),
            ..RenderPlan::default()
        },
    };
    for m in matched {
        planner.pair_matched(*m);
    }
    planner.finish()
}

fn windows(next: &IdentityTable, kept: &[(Range<Pos>, Range<Pos>)], old_len: Pos, len: Pos) -> Vec<Window> {
    let end = (old_len..old_len, len..len);
    let mut windows = Vec::new();
    let (mut old, mut new) = (0, 0);
    let sections = next.nodes.get(1..).unwrap_or_default();
    let mut after_window = 0;
    for (o, n) in kept.iter().chain(std::iter::once(&end)) {
        if old < o.start || new < n.start {
            let range = new..n.start.max(new);
            // Both lists ascend. Search from the previous gap, including sections at either edge.
            let from = gallop(sections, after_window, |node| node.range.start < range.start);
            after_window = gallop(sections, from, |node| node.range.start <= range.end);
            let nodes = index(from + 1)..index(after_window + 1);
            windows.push(Window { range, nodes });
        }
        (old, new) = (o.end, n.end);
    }
    windows
}

/// The sections of `table` starting at `at`. A section without a heading of its own can start where
/// its first child does.
pub(crate) fn sections_at(table: &IdentityTable, at: Pos) -> Range<u32> {
    let sections = table.nodes.get(1..).unwrap_or_default();
    let from = sections.partition_point(|n| n.range.start < at);
    let to = gallop(sections, from, |n| n.range.start == at);
    index(from + 1)..index(to + 1)
}

pub(crate) fn has_mark(node: &Node) -> bool {
    !node.body().is_empty() || node.lazy
}

fn lead_items(table: &IdentityTable, node: &Node) -> Range<u32> {
    let end = node
        .children
        .first()
        .and_then(|&c| table.get(c)?.item)
        .unwrap_or(node.items_end);
    let start = node.inner_items().start;
    start..end.max(start)
}

fn heading_items(table: &IdentityTable, node: &Node) -> Range<u32> {
    let lead = lead_items(table, node);
    let metas = table
        .items
        .get(lead.start as usize..lead.end as usize)
        .unwrap_or_default();
    let count = metas.partition_point(|m| m.range.start < node.heading.end);
    lead.start..lead.start + index(count)
}

struct Planner<'a> {
    prev: &'a IdentityTable,
    next: &'a IdentityTable,
    kept: &'a [(Range<Pos>, Range<Pos>)],
    /// Headings are visited in old item order. Earlier kept ranges cannot contain the next heading.
    kept_at: usize,
    old_at: usize,
    new_at: usize,
    plan: RenderPlan,
}

impl Planner<'_> {
    fn pair_matched(&mut self, m: Matched) {
        let (prev, next) = (self.prev, self.next);
        let (Some(old), Some(new)) = (prev.get(m.old), next.get(m.new)) else {
            return;
        };
        if m.kept == Kept::Whole {
            let (o, n) = (old.item.unwrap_or(0), new.item.unwrap_or(0));
            let len = old.items_end.saturating_sub(o);
            if new.items_end.saturating_sub(n) == len {
                self.pair(o, n, len);
            } else if let (Some(o), Some(n)) = (old.item, new.item) {
                // The hashes collided: its own item follows its kept text, the rest is replaced.
                self.pair(o, n, 1);
            }
            return;
        }
        if let (Some(o), Some(n)) = (old.item, new.item) {
            self.pair_dirty(m, o, n);
        }
        let (old_items, new_items) = match m.kept {
            Kept::Lead => (lead_items(prev, old), lead_items(next, new)),
            Kept::Heading => (heading_items(prev, old), heading_items(next, new)),
            Kept::Whole | Kept::Part => return,
        };
        if old_items.len() == new_items.len() {
            self.pair(old_items.start, new_items.start, index(old_items.len()));
        }
    }

    fn pair(&mut self, o: u32, n: u32, len: u32) {
        if len == 0 || !self.ahead(o, n) {
            return;
        }
        self.skip_to(o as usize, n as usize);
        let (prev, next) = (self.prev, self.next);
        for k in 0..len {
            let (oi, ni) = (o + k, n + k);
            let (Some(old), Some(new)) = (prev.items.get(oi as usize), next.items.get(ni as usize)) else {
                continue;
            };
            if old.data.is_none() || old.data != new.data {
                self.plan.renewed.push((oi, ni));
            }
            if new.range.is_empty() && self.window_ends_at(new.range.start) {
                self.plan.edges.push((oi, ni));
            }
        }
        self.keep(o, n, len);
    }

    fn pair_dirty(&mut self, m: Matched, o: u32, n: u32) {
        if !self.ahead(o, n) {
            return;
        }
        self.skip_to(o as usize, n as usize);
        let (prev, next) = (self.prev, self.next);
        let renew = match (prev.items.get(o as usize), next.items.get(n as usize)) {
            (Some(old), Some(new)) => old.data.is_none() || old.data != new.data,
            _ => true,
        };
        self.plan.dirty.push(Dirty {
            old: m.old,
            new: m.new,
            renew,
        });
        if let (Some(old), Some(new)) = (prev.get(m.old), next.get(m.new)) {
            // A section can lose its heading while keeping its first line. Redraw both positions.
            let was = has_mark(old).then(|| self.mapped(old.heading.start)).flatten();
            let is = has_mark(new).then_some(new.heading.start);
            if was != is {
                for at in [was, is].into_iter().flatten() {
                    self.point(at);
                }
            }
        }
        self.keep(o, n, 1);
    }

    /// If the tables disagree on order, leave the items for replacement.
    fn ahead(&self, o: u32, n: u32) -> bool {
        o as usize >= self.old_at && n as usize >= self.new_at
    }

    fn keep(&mut self, o: u32, n: u32, len: u32) {
        match self.plan.runs.last_mut() {
            Some(Run::Kept { old, len: run }) if *old + *run == o => *run += len,
            _ => self.plan.runs.push(Run::Kept { old: o, len }),
        }
        self.old_at = (o + len) as usize;
        self.new_at = (n + len) as usize;
    }

    fn skip_to(&mut self, o: usize, n: usize) {
        let (prev, next) = (self.prev, self.next);
        for i in self.old_at..o {
            self.plan.doomed.push(index(i));
            let gone = prev
                .items
                .get(i)
                .filter(|m| m.section)
                .and_then(|m| prev.get(m.node))
                .filter(|node| has_mark(node));
            if let Some(at) = gone.and_then(|node| self.mapped(node.heading.start)) {
                self.point(at);
            }
        }
        self.old_at = self.old_at.max(o);
        for j in self.new_at..n {
            self.plan.fresh.push(index(j));
            match self.plan.runs.last_mut() {
                Some(Run::Fresh(len)) => *len += 1,
                _ => self.plan.runs.push(Run::Fresh(1)),
            }
            let come = next
                .items
                .get(j)
                .filter(|m| m.section)
                .and_then(|m| next.get(m.node))
                .filter(|node| has_mark(node));
            if let Some(node) = come {
                self.point(node.heading.start);
            }
        }
        self.new_at = self.new_at.max(n);
    }

    fn mapped(&mut self, p: Pos) -> Option<Pos> {
        self.kept_at = gallop(self.kept, self.kept_at, |(old, _)| old.end < p);
        let (old, new) = self.kept.get(self.kept_at)?;
        (old.start <= p).then(|| new.start + (p - old.start))
    }

    fn window_at(&self, p: Pos) -> Option<&Window> {
        let windows = &self.plan.windows;
        let i = windows.partition_point(|w| w.range.end < p);
        windows.get(i).filter(|w| w.range.start <= p)
    }

    fn window_ends_at(&self, p: Pos) -> bool {
        self.window_at(p).is_some_and(|w| w.range.end == p)
    }

    fn point(&mut self, p: Pos) {
        if self.window_at(p).is_none() {
            self.plan.points.push(p);
        }
    }

    fn finish(mut self) -> RenderPlan {
        self.skip_to(self.prev.items.len(), self.next.items.len());
        self.plan.points.sort_unstable();
        self.plan.points.dedup();
        self.plan
    }
}

#[cfg(test)]
mod tests {
    use ned_base::Version;

    use super::*;
    use crate::section::doc::SectionDoc;
    use crate::section::keyed::SectionPatch;

    fn status(files: &[usize], changed: impl Fn(usize) -> bool) -> SectionDoc {
        let mut doc = SectionDoc::build(|w| {
            w.line("Head: main", None);
            w.section("unstaged", "", |w| {
                w.heading("Unstaged changes", None);
                for &f in files {
                    w.section("file", &format!("f{f}"), |w| {
                        w.heading(&format!("modified f{f}"), None);
                        for h in 0..2 {
                            w.section("hunk", &format!("@@ {h} @@"), |w| {
                                w.heading(&format!("@@ {h} @@"), None);
                                let edited = changed(f) && h == 0;
                                w.line(if edited { "+edit" } else { "+line" }, None);
                            });
                        }
                    });
                }
            });
        });
        doc.describe_items();
        doc
    }

    fn diff(old: &SectionDoc, new: SectionDoc) -> SectionPatch {
        SectionDoc::diff(old.ids(), new, old.text(), Version(1))
    }

    #[test]
    fn a_vanished_file_dooms_its_items_and_a_new_one_adds_its_own() {
        let old = status(&[0, 1, 2], |_| false);
        let patch = diff(&old, status(&[0, 2, 3], |_| false));
        let plan = &patch.plan;
        assert_eq!(plan.doomed.len(), 3, "file 1 and its two hunks");
        assert_eq!(plan.fresh.len(), 3, "file 3 and its two hunks");
        let names = |items: &[u32], table: &IdentityTable| -> Vec<String> {
            items
                .iter()
                .filter_map(|&i| table.items.get(i as usize))
                .filter_map(|meta| table.get(meta.node))
                .map(|n| n.value.to_string())
                .collect()
        };
        assert_eq!(names(&plan.doomed, old.ids()), ["f1", "@@ 0 @@", "@@ 1 @@"]);
        assert_eq!(names(&plan.fresh, &patch.table), ["f3", "@@ 0 @@", "@@ 1 @@"]);
        let kept: u32 = plan
            .runs
            .iter()
            .map(|r| match *r {
                Run::Kept { len, .. } => len,
                _ => 0,
            })
            .sum();
        assert_eq!(kept as usize + plan.fresh.len(), patch.table.items.len());
    }
}
