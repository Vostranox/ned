// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Snapshots let readers browse results without locking the store. Snapshots sharing a chunk
//! result also share its lazy name and path matches.

use std::ops::Range;
use std::sync::{Arc, OnceLock};

use crate::arena::{Chunk, Store, clip};
use crate::matchers::{difference, everything_but, named_among};
use crate::pattern::Pattern;
use crate::refine::Entry;

#[derive(Clone, Debug)]
pub(crate) enum Survivors {
    All(usize),
    /// These local indices, ascending.
    List(Arc<[u32]>),
}

impl Survivors {
    pub(crate) fn len(&self) -> usize {
        match self {
            Survivors::All(n) => *n,
            Survivors::List(list) => list.len(),
        }
    }

    pub(crate) fn get(&self, k: usize) -> usize {
        match self {
            Survivors::All(_) => k,
            Survivors::List(list) => list[k] as usize,
        }
    }

    pub(crate) fn as_list(&self) -> Option<&[u32]> {
        match self {
            Survivors::All(_) => None,
            Survivors::List(list) => Some(list),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Hit {
    pub(crate) rule: usize,
    /// The survivor's position in its chunk's survivors.
    pub(crate) at: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct ChunkResult {
    pub(crate) survivors: Survivors,
    /// The post-rule hits, ascending by position.
    pub(crate) hits: Arc<[Hit]>,
    /// Name matches computed separately by the coordinator when a name can match without its path.
    /// This stays `None` for names checked later by the snapshot.
    pub(crate) by_name: Option<Arc<[u32]>>,
    pub(crate) parted: Arc<Parted>,
}

impl ChunkResult {
    pub(crate) fn new(survivors: Survivors, hits: Arc<[Hit]>, by_name: Option<Arc<[u32]>>) -> Self {
        let parted = Parted::default();
        if let Some(by_name) = &by_name {
            let _ = parted.by_name.set(Arc::clone(by_name));
        }
        Self {
            survivors,
            hits,
            by_name,
            parted: Arc::new(parted),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row<'a> {
    /// The id returned by the sink stays with the item across sorts.
    pub id: u32,
    pub text: &'a str,
}

/// An immutable listing already ordered for the empty query. Item ids are row indices.
pub trait IndexedPaths: std::fmt::Debug + Send + Sync {
    /// Counts of name matches and the path-only matches following them.
    fn counts(&self) -> (usize, usize);

    /// The single-line relative path at `index`, within the two counts combined.
    fn path(&self, index: usize) -> &str;
}

#[derive(Clone, Debug)]
enum Shows {
    All,
    Names(Arc<Parted>),
    /// Path-only matches, including items the source marked as [`crate::ItemKind::PathMatched`].
    Paths(Arc<Parted>),
}

#[derive(Debug, Default)]
pub(crate) struct Parted {
    by_name: OnceLock<Arc<[u32]>>,
    by_path: OnceLock<Arc<[u32]>>,
}

/// A split chunk contributes two parts, one for name matches and one for path-only matches.
#[derive(Clone, Debug)]
struct Part {
    chunk: Arc<Chunk>,
    survivors: Survivors,
    shows: Shows,
}

/// One bucket or all ranked buckets together. Path-only parts begin at `paths`.
#[derive(Clone, Debug)]
struct Group {
    parts: Range<usize>,
    paths: Option<usize>,
    /// Global offset of the first survivor before post-rule promotions.
    start: usize,
    len: usize,
    /// Cumulative survivor counts within this group. Empty when name and path parts are separate.
    ends: Vec<usize>,
}

/// A snapshot may hold the last references to its chunks. The core releases large snapshots
/// with `ned_base::defer_drop`.
#[derive(Debug)]
pub struct MatchSnapshot {
    revision: u64,
    epoch: u64,
    pattern: Arc<Pattern>,
    /// The empty query can use index order without copying the paths.
    indexed: Option<Arc<dyn IndexedPaths>>,
    parts: Vec<Part>,
    groups: Vec<Group>,
    /// Count before promotion.
    survivors: usize,
    /// The rows the post-rules moved to the front, as (part, local index).
    front: Vec<(usize, usize)>,
    /// Original positions removed from the ordinary rows, in ascending order.
    moved: Vec<usize>,
    items: usize,
    complete: bool,
}

impl MatchSnapshot {
    pub(crate) fn empty(pattern: Arc<Pattern>) -> Self {
        Self {
            epoch: 0,
            revision: 0,
            pattern,
            indexed: None,
            parts: Vec::new(),
            groups: Vec::new(),
            survivors: 0,
            front: Vec::new(),
            moved: Vec::new(),
            items: 0,
            complete: false,
        }
    }

    pub(crate) fn indexed(epoch: u64, pattern: Arc<Pattern>, paths: Arc<dyn IndexedPaths>) -> Self {
        let (names, by_path) = paths.counts();
        Self {
            epoch,
            indexed: Some(paths),
            items: names + by_path,
            survivors: names + by_path,
            complete: true,
            ..Self::empty(pattern)
        }
    }

    pub(crate) fn build(epoch: u64, store: &Store, entry: &Entry, complete: bool) -> Self {
        let mut snapshot = Self {
            epoch,
            revision: store.revision,
            items: store
                .chunks()
                .iter()
                .take(entry.results.len())
                .map(|c| c.len())
                .sum(),
            complete,
            ..Self::empty(Arc::clone(&entry.pattern))
        };
        let order = store.order();
        // Record the group and first part for each chunk with hits. A hit may belong to its path part.
        let mut hits = Vec::new();
        let mut from = 0;
        // Ranked buckets share a group so even a deep name match precedes a shallow path-only match.
        let ranked = entry.pattern.ranked_buckets();
        while from < order.len() {
            let bucket = store.chunks()[order[from]].bucket();
            let to = if ranked {
                order.len()
            } else {
                from + order[from..].partition_point(|&k| store.chunks()[k].bucket() == bucket)
            };
            let results: Vec<(&Arc<Chunk>, &ChunkResult)> = order[from..to]
                .iter()
                .filter_map(|&k| Some((&store.chunks()[k], entry.results.get(k)?)))
                .filter(|(_, result)| result.survivors.len() > 0)
                .collect();
            let first = snapshot.parts.len();
            snapshot.group(&results);
            let g = snapshot.groups.len() - 1;
            for (k, (_, result)) in results.iter().enumerate() {
                if !result.hits.is_empty() {
                    hits.push((g, first + k, Arc::clone(&result.hits)));
                }
            }
            from = to;
        }
        let mut front: Vec<Option<(usize, usize, usize)>> = vec![None; entry.rules.len()];
        for (g, part, chunk_hits) in hits {
            for hit in chunk_hits.iter() {
                let local = snapshot.parts[part].survivors.get(hit.at);
                let (shown, position) = snapshot.position(g, part, (hit.at, local));
                if !entry.rules.keep_duplicates {
                    snapshot.moved.push(position);
                }
                if front[hit.rule].is_none_or(|(earlier, _, _)| position < earlier) {
                    front[hit.rule] = Some((position, shown, local));
                }
            }
        }
        for (position, part, local) in front.into_iter().flatten() {
            if entry.rules.keep_duplicates {
                snapshot.moved.push(position);
            }
            snapshot.front.push((part, local));
        }
        snapshot.moved.sort_unstable();
        snapshot
    }

    fn group(&mut self, results: &[(&Arc<Chunk>, &ChunkResult)]) {
        let first = self.parts.len();
        let part = |(chunk, result): &(&Arc<Chunk>, &ChunkResult), shows: Shows| Part {
            chunk: Arc::clone(chunk),
            survivors: result.survivors.clone(),
            shows,
        };
        let parted: Vec<Option<Arc<Parted>>> = results
            .iter()
            .map(|(chunk, result)| self.parted(chunk, result))
            .collect();
        let paths = if parted.iter().all(Option::is_none) {
            self.parts
                .extend(results.iter().map(|result| part(result, Shows::All)));
            None
        } else {
            for (result, parted) in results.iter().zip(&parted) {
                let shows = parted
                    .as_ref()
                    .map_or(Shows::All, |p| Shows::Names(Arc::clone(p)));
                self.parts.push(part(result, shows));
            }
            let paths = self.parts.len();
            for (result, parted) in results.iter().zip(&parted) {
                if let Some(parted) = parted {
                    self.parts.push(part(result, Shows::Paths(Arc::clone(parted))));
                }
            }
            Some(paths)
        };
        let mut ends = Vec::new();
        if paths.is_none() {
            let mut total = 0;
            for (_, result) in results {
                total += result.survivors.len();
                ends.push(total);
            }
        }
        let len = results.iter().map(|(_, result)| result.survivors.len()).sum();
        self.groups.push(Group {
            parts: first..self.parts.len(),
            paths,
            start: self.survivors,
            len,
            ends,
        });
        self.survivors += len;
    }

    fn parted(&self, chunk: &Chunk, result: &ChunkResult) -> Option<Arc<Parted>> {
        let matched = chunk.by_path()?;
        let every_name = self.pattern.steps().iter().all(|step| step.negated);
        if matched.is_empty() && every_name && result.by_name.is_none() {
            return None;
        }
        Some(Arc::clone(&result.parted))
    }

    fn by_name<'a>(&self, part: &Part, parted: &'a Parted) -> &'a [u32] {
        parted
            .by_name
            .get_or_init(|| named_among(self.pattern.steps(), &part.chunk, part.survivors.as_list()).into())
    }

    fn by_path<'a>(&self, part: &Part, parted: &'a Parted) -> &'a [u32] {
        parted.by_path.get_or_init(|| {
            let by_name = self.by_name(part, parted);
            match part.survivors.as_list() {
                Some(survivors) => difference(survivors, by_name),
                None => everything_but(part.survivors.len(), by_name),
            }
            .into()
        })
    }

    fn count(&self, part: &Part) -> usize {
        match &part.shows {
            Shows::All => part.survivors.len(),
            Shows::Names(parted) => self.by_name(part, parted).len(),
            Shows::Paths(parted) => self.by_path(part, parted).len(),
        }
    }

    fn local(&self, part: &Part, k: usize) -> usize {
        match &part.shows {
            Shows::All => part.survivors.get(k),
            Shows::Names(parted) => self.by_name(part, parted)[k] as usize,
            Shows::Paths(parted) => self.by_path(part, parted)[k] as usize,
        }
    }

    /// Returns the part that displays a hit and its global position before promotion.
    /// `part` is the chunk's first part in group `g`. The hit is at `at` among the chunk's survivors
    /// and at `local` among all items in the chunk.
    fn position(&self, g: usize, part: usize, (at, local): (usize, usize)) -> (usize, usize) {
        let group = &self.groups[g];
        let Shows::Names(parted) = &self.parts[part].shows else {
            return (part, group.start + self.before(g, part) + at);
        };
        let index = |list: &[u32]| list.partition_point(|&i| (i as usize) < local);
        let by_name = self.by_name(&self.parts[part], parted);
        if by_name.get(index(by_name)) == Some(&(local as u32)) {
            return (part, group.start + self.before(g, part) + index(by_name));
        }
        let paths = group.paths.unwrap_or(group.parts.end);
        let shown = (paths..group.parts.end)
            .find(|&p| matches!(&self.parts[p].shows, Shows::Paths(other) if Arc::ptr_eq(other, parted)))
            .unwrap_or(part);
        let by_path = self.by_path(&self.parts[part], parted);
        (shown, group.start + self.before(g, shown) + index(by_path))
    }

    fn before(&self, g: usize, part: usize) -> usize {
        let group = &self.groups[g];
        match group.paths {
            None => (part - group.parts.start)
                .checked_sub(1)
                .map_or(0, |last| group.ends[last]),
            Some(_) => (group.parts.start..part)
                .map(|p| self.count(&self.parts[p]))
                .sum(),
        }
    }

    /// Maps a global position before promotion to a part and a chunk-local item index.
    fn locate(&self, position: usize) -> Option<(usize, usize)> {
        let g = self.groups.partition_point(|g| g.start + g.len <= position);
        let group = self.groups.get(g)?;
        let mut rest = position - group.start;
        if group.paths.is_none() {
            let k = group.ends.partition_point(|&end| end <= rest);
            let part = group.parts.start + k;
            let before = k.checked_sub(1).map_or(0, |last| group.ends[last]);
            return Some((part, self.local(&self.parts[part], rest - before)));
        }
        for part in group.parts.clone() {
            let count = self.count(&self.parts[part]);
            if rest < count {
                return Some((part, self.local(&self.parts[part], rest)));
            }
            rest -= count;
        }
        None
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// For a published snapshot, the number of [`crate::Coordinator::revise`] requests processed.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn pattern(&self) -> &Arc<Pattern> {
        &self.pattern
    }

    pub fn len(&self) -> usize {
        self.front.len() + self.survivors - self.moved.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The number of items covered by the query, including items that did not match.
    pub fn items(&self) -> usize {
        self.items
    }

    /// Completion includes any requested sort.
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    pub fn row(&self, k: usize) -> Option<Row<'_>> {
        if let Some(paths) = &self.indexed {
            return (k < self.items).then(|| Row {
                id: k as u32,
                text: clip(paths.path(k)),
            });
        }
        if let Some(&(part, local)) = self.front.get(k) {
            return Some(self.row_at(part, local));
        }
        let (part, local) = self.locate(self.unmoved(k - self.front.len())?)?;
        Some(self.row_at(part, local))
    }

    /// Yields each run in display order as a starting row and a snapshot sharing the same chunks.
    /// Rows within a run keep store order so the picker can use binary search to find an item.
    /// Runs exclude rows promoted to the front.
    pub fn runs(&self) -> impl Iterator<Item = (usize, MatchSnapshot)> + '_ {
        let runs = self.groups.iter().flat_map(|group| {
            let paths = group.paths.unwrap_or(group.parts.end);
            [group.parts.start..paths, paths..group.parts.end]
        });
        let mut from = 0;
        runs.filter(|parts| !parts.is_empty())
            .map(move |parts| {
                let mut run = Self {
                    epoch: self.epoch,
                    revision: self.revision,
                    items: self.items,
                    complete: self.complete,
                    ..Self::empty(Arc::clone(&self.pattern))
                };
                let mut ends = Vec::new();
                for part in &self.parts[parts.clone()] {
                    run.survivors += self.count(part);
                    ends.push(run.survivors);
                    run.parts.push(part.clone());
                }
                run.groups.push(Group {
                    parts: 0..run.parts.len(),
                    paths: None,
                    start: 0,
                    len: run.survivors,
                    ends,
                });
                let to = from + run.survivors;
                let moved =
                    self.moved.partition_point(|&m| m < from)..self.moved.partition_point(|&m| m < to);
                run.moved = self.moved[moved.clone()].iter().map(|m| m - from).collect();
                let first = self.front.len() + from - moved.start;
                from = to;
                (first, run)
            })
            .chain(self.indexed.iter().map(|paths| {
                (
                    0,
                    Self::indexed(self.epoch, Arc::clone(&self.pattern), Arc::clone(paths)),
                )
            }))
            .filter(|(_, run)| !run.is_empty())
    }

    pub fn rows(&self, range: Range<usize>) -> impl Iterator<Item = Row<'_>> + '_ {
        range.map_while(|k| self.row(k))
    }

    fn row_at(&self, part: usize, local: usize) -> Row<'_> {
        let chunk = &self.parts[part].chunk;
        Row {
            id: chunk.id(local),
            text: chunk.own(local),
        }
    }

    /// The position of the `rest`-th survivor that the post-rules did not move to the front.
    fn unmoved(&self, rest: usize) -> Option<usize> {
        if rest >= self.survivors - self.moved.len() {
            return None;
        }
        let (mut low, mut high) = (rest, rest + self.moved.len());
        while low < high {
            let mid = low + (high - low) / 2;
            let kept = mid + 1 - self.moved.partition_point(|&m| m <= mid);
            if kept > rest {
                high = mid;
            } else {
                low = mid + 1;
            }
        }
        Some(low)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frecency::PostRules;

    fn entry(store: &Store, survivors: &[&[u32]], rules: PostRules) -> Entry {
        let pattern = Pattern::empty();
        let active = rules.active(&pattern);
        let results = store
            .chunks()
            .iter()
            .zip(survivors)
            .map(|(chunk, list)| {
                let survivors = Survivors::List(Arc::from(*list));
                let hits = active.hits(chunk, &survivors);
                ChunkResult::new(survivors, hits, None)
            })
            .collect();
        Entry {
            pattern: Arc::new(Pattern::empty()),
            rules: Arc::new(rules),
            results,
        }
    }

    #[test]
    fn a_default_promotes_only_the_item_stored_as_it_is() {
        use crate::arena::sorted;
        use crate::{ItemBatch, ItemKind};
        // Sorting or revising a neighbour must preserve the altered flag on item 1.
        let expected: [&[(u32, &str)]; 3] = [
            &[(2, "d/a b"), (0, "d/alpha"), (1, "d/a b")],
            &[(2, "d/a b"), (1, "d/a b"), (0, "d/alpha")],
            &[(2, "d/a b"), (0, "d/beta"), (1, "d/a b")],
        ];
        for kind in [ItemKind::Path, ItemKind::Text] {
            for (rebuild, expected) in expected.iter().enumerate() {
                let mut store = Store::default();
                let mut batch = ItemBatch::new();
                for item in ["d/alpha", "d/a\nb", "d/a b"] {
                    batch.push_as(item, kind);
                }
                store.add(0, batch);
                store.seal();
                if rebuild == 1 {
                    let base = store.chunks().to_vec();
                    assert!(store.replace_sorted(&base, sorted(&base)));
                } else if rebuild == 2 {
                    let mut neighbour = ItemBatch::new();
                    neighbour.push_as("d/beta", kind);
                    store.revise(vec![(0, neighbour)]);
                }
                let rules = PostRules::front(["d/a b"]);
                let snapshot = MatchSnapshot::build(1, &store, &entry(&store, &[&[0, 1, 2]], rules), true);
                let rows: Vec<_> = snapshot
                    .rows(0..usize::MAX)
                    .map(|row| (row.id, row.text))
                    .collect();
                assert_eq!(rows, *expected, "{kind:?}, rebuild {rebuild}");
            }
        }
    }
}
