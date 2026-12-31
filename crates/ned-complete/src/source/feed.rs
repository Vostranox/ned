// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A session feed keeps candidates by matcher item id. The coordinator wakes the feed
//! for each snapshot. The stream stays busy until the current query is answered.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use ned_base::{BatchLimits, CancelToken, PickerId};
use ned_core::runtime::{BatchApply, CoreSender, Progress, StreamStep, WakeKey};
use ned_core::{CmdError, Cx};
use ned_match::frecency::HISTORY_LENGTH;
use ned_match::{
    Coordinator, FrecencyRanks, InputEnd, ItemBatch, ItemKind, MatchPool, MatchSnapshot, PatternConfig,
    PostRules,
};
use rustc_hash::FxHashMap;

use super::{Candidate, CandidateBatch, CandidateSink, hand_over, take_handed};
use crate::pickers::fd::{FileMatches, FileSelection};
use crate::presenter::render::Widest;
use crate::session::{self, SortOrder};

/// The file finder can hand back one indexed result instead of streaming owned candidates.
/// Closing the source wakes the feed to take it.
pub(crate) type PendingFiles = Arc<Mutex<Option<FileMatches>>>;

#[derive(Debug)]
pub(crate) struct FeedShared {
    /// Query generation, zero before the first query.
    pub(crate) waiting: Cell<u64>,
    /// The snapshot last applied: its generation, completeness and items matched over.
    pub(crate) applied: Cell<(u64, bool, usize)>,
    pub(crate) pushed: Cell<usize>,
    pub(crate) delivered: Cell<bool>,
    /// The source closed and the coordinator was told.
    pub(crate) ended: Cell<bool>,
    /// The session dropped the feed.
    pub(crate) closed: Cell<bool>,
    /// The source truncated its results.
    pub(crate) cut: Cell<bool>,
    one_shot: bool,
    wait_for_match: Cell<bool>,
    matches: Cell<usize>,
}

impl FeedShared {
    fn new(one_shot: bool) -> FeedShared {
        FeedShared {
            waiting: Cell::new(0),
            applied: Cell::new((0, false, 0)),
            pushed: Cell::new(0),
            delivered: Cell::new(false),
            ended: Cell::new(false),
            closed: Cell::new(false),
            cut: Cell::new(false),
            one_shot,
            wait_for_match: Cell::new(false),
            matches: Cell::new(0),
        }
    }

    /// One-shot runs wait for the whole table so keys typed ahead see every candidate.
    /// Streaming runs can answer early, but `wait_for_match` requires a match first.
    pub(crate) fn answered(&self) -> bool {
        let (epoch, complete, items) = self.applied.get();
        let caught_up = epoch >= self.waiting.get() && items >= self.pushed.get();
        let settled = if self.ended.get() {
            complete
        } else {
            !self.one_shot && self.delivered.get() && (!self.wait_for_match.get() || self.matches.get() > 0)
        };
        caught_up && settled
    }
}

/// Keep batches as chunks so growing the store never copies earlier candidates.
#[derive(Default)]
struct Store {
    files: Option<Box<FileMatches>>,
    /// The first item id of each chunk, ascending.
    starts: Vec<u32>,
    chunks: Vec<Vec<Candidate>>,
    keyed: FxHashMap<Arc<str>, u32>,
    widest: Widest,
}

impl Store {
    fn push(&mut self, first: u32, chunk: Vec<Candidate>, paths: bool) {
        self.widest = chunk.iter().fold(self.widest, |widest, c| widest.with(c, paths));
        self.keyed.extend(
            chunk
                .iter()
                .zip(first..)
                .filter_map(|(c, id)| Some((c.key.clone()?, id))),
        );
        self.starts.push(first);
        self.chunks.push(chunk);
    }

    fn get(&self, id: u32) -> Option<&Candidate> {
        if let Some(files) = &self.files {
            return files.get(id);
        }
        let k = self.starts.partition_point(|&start| start <= id).checked_sub(1)?;
        let local = usize::try_from(id - self.starts[k]).ok()?;
        self.chunks.get(k)?.get(local)
    }

    fn replace(&mut self, id: u32, c: Candidate, paths: bool) {
        let k = self.starts.partition_point(|&start| start <= id) - 1;
        self.widest = self.widest.with(&c, paths);
        self.chunks[k][(id - self.starts[k]) as usize] = c;
    }

    fn find(&self, text: &str) -> Option<u32> {
        if let Some(files) = &self.files {
            return files.find(text);
        }
        self.starts.iter().zip(&self.chunks).find_map(|(&first, chunk)| {
            let local = chunk.iter().position(|c| &*c.text == text)?;
            Some(first + u32::try_from(local).ok()?)
        })
    }
}

pub(crate) struct Feed {
    coordinator: Coordinator,
    revision: u64,
    last_snapshot: RefCell<std::sync::Weak<MatchSnapshot>>,
    store: Store,
    pending_files: Option<PendingFiles>,
    shared: Rc<FeedShared>,
    cancel: CancelToken,
    order: Order,
    core: CoreSender,
    stream: u64,
    /// Group rotation uses the first item id of each group.
    groups: FxHashMap<Arc<str>, u32>,
    last_group: Option<Arc<str>>,
    /// Track a moved selection by text until its item id is known.
    watch: Option<(Arc<str>, Option<u32>)>,
    paths: bool,
    /// How many names to expect when later batches only update symlinks.
    pub(crate) file_names: Option<usize>,
    parts: bool,
    part: u32,
}

enum Order {
    Arrival,
    Groups(FxHashMap<Arc<str>, u32>),
    /// Frecency is computed per batch.
    FrecencyRanks(Box<FrecencyRanks>),
    /// Each depth is sorted when the source ends.
    Depth,
}

impl Feed {
    pub(crate) fn start(
        cx: &mut Cx<'_>,
        session: PickerId,
        pool: Arc<MatchPool>,
        config: PatternConfig,
        sort: SortOrder,
        ranks: Option<FrecencyRanks>,
        one_shot: bool,
    ) -> Result<(Feed, CandidateSink), CmdError> {
        let core = cx.services().core.clone();
        let (sink, apply) = BatchApply::new(&core, "complete.feed", BatchLimits::ITEMS, hand_over);
        let stream = apply.id();
        let waker = core.clone();
        let coordinator = Coordinator::spawn(pool, config, move |_| waker.wake(WakeKey::Stream(stream)))
            .map_err(|err| CmdError::user(format!("The matcher cannot start: {err}")))?;
        let shared = Rc::new(FeedShared::new(one_shot));
        cx.attach_stream(FeedStream {
            inner: apply,
            session,
            shared: Rc::clone(&shared),
        });
        let order = match (sort, ranks) {
            (SortOrder::History, Some(ranks)) => Order::FrecencyRanks(Box::new(ranks)),
            (SortOrder::Groups, _) => Order::Groups(FxHashMap::default()),
            (SortOrder::Depth, _) => Order::Depth,
            (SortOrder::Store | SortOrder::History, _) => Order::Arrival,
        };
        let feed = Feed {
            coordinator,
            revision: 0,
            last_snapshot: RefCell::default(),
            store: Store::default(),
            pending_files: None,
            shared,
            cancel: CancelToken::detached(),
            order,
            core,
            stream,
            groups: FxHashMap::default(),
            last_group: None,
            watch: None,
            paths: false,
            file_names: None,
            parts: false,
            part: 0,
        };
        Ok((feed, sink))
    }

    pub(crate) fn of(mut self, paths: bool, parts: bool, wait_for_match: bool) -> Feed {
        self.shared.wait_for_match.set(wait_for_match);
        self.paths = paths;
        self.parts = parts;
        self
    }

    pub(crate) fn len(&self) -> usize {
        self.shared.pushed.get()
    }

    pub(crate) fn pending_files(&mut self) -> PendingFiles {
        self.pending_files
            .get_or_insert_with(PendingFiles::default)
            .clone()
    }

    /// The token the source's request carries: dropping the feed cancels it.
    pub(crate) fn cancel(&self) -> CancelToken {
        self.cancel.clone()
    }

    pub(crate) fn owns(&self, shared: &Rc<FeedShared>) -> bool {
        Rc::ptr_eq(&self.shared, shared)
    }

    pub(crate) fn shared(&self) -> &Rc<FeedShared> {
        &self.shared
    }

    /// A new feed can reuse item numbers, and a keyed update replaces an item in place.
    pub(crate) fn identity(&self) -> (u64, u64) {
        (self.stream, self.revision)
    }

    /// The feed is the only producer, so item ids follow push order starting at zero.
    pub(crate) fn push(&mut self, batch: CandidateBatch) {
        if batch.0.iter().any(|c| c.key.is_some()) {
            let mut changes = Vec::new();
            let mut unique = Vec::with_capacity(batch.0.len());
            batch.append_to(&mut unique, &mut FxHashMap::default());
            let mut pending = Vec::new();
            for candidate in unique {
                if let Some(id) = candidate
                    .key
                    .as_ref()
                    .and_then(|k| self.store.keyed.get(k))
                    .copied()
                {
                    let mut item = ItemBatch::new();
                    match candidate.annotation.as_deref() {
                        Some(a) => item.push_annotated(&candidate.text, item_kind(&candidate, self.paths), a),
                        None => item.push_as(&candidate.text, item_kind(&candidate, self.paths)),
                    }
                    changes.push((id, item));
                    self.store.replace(id, candidate, self.paths);
                } else {
                    pending.push(candidate);
                }
            }
            self.push_new(pending);
            if !changes.is_empty() {
                self.revision += 1;
                self.shared.applied.set((0, false, 0));
                self.coordinator.revise(changes);
            }
        } else {
            self.push_new(batch.0);
        }
    }

    fn push_new(&mut self, mut candidates: Vec<Candidate>) {
        if candidates.is_empty() || self.cancel.is_cancelled() {
            return;
        }
        // One source batch reaches the matcher as one message, whatever buckets it spans.
        let mut parts = Vec::new();
        match &mut self.order {
            Order::Groups(buckets) => {
                let grouped: Vec<_> = candidates
                    .into_iter()
                    .map(|row| {
                        let next = u32::try_from(buckets.len()).unwrap_or(u32::MAX);
                        let bucket = row
                            .group
                            .as_ref()
                            .map_or(0, |g| *buckets.entry(g.clone()).or_insert(next));
                        (bucket, row)
                    })
                    .collect();
                let mut rows = grouped.into_iter().peekable();
                while let Some((bucket, first)) = rows.next() {
                    let mut batch = vec![first];
                    while let Some((_, row)) = rows.next_if(|(b, _)| *b == bucket) {
                        batch.push(row);
                    }
                    parts.push((bucket, batch));
                }
            }
            Order::Arrival if self.parts => {
                // A group split across batches must keep its bucket so its rows stay together.
                let mut last = self.last_group.clone();
                while !candidates.is_empty() {
                    let group = candidates[0].group.clone();
                    let len = candidates
                        .iter()
                        .position(|c| c.group != group)
                        .unwrap_or(candidates.len());
                    let rest = candidates.split_off(len);
                    if last.is_some() && group != last {
                        self.part = self.part.saturating_add(1);
                    }
                    parts.push((self.part, candidates));
                    last = group;
                    candidates = rest;
                }
            }
            Order::Arrival if candidates.iter().all(|row| row.bucket == u32::MAX) => {
                parts.push((u32::MAX, candidates));
            }
            Order::Arrival => {
                let mut rows = candidates.into_iter().peekable();
                while let Some(first) = rows.next() {
                    let bucket = first.bucket;
                    let mut batch = vec![first];
                    batch.extend(std::iter::from_fn(|| rows.next_if(|row| row.bucket == bucket)));
                    parts.push((bucket, batch));
                }
            }
            Order::FrecencyRanks(ranks) => {
                let texts: Vec<&str> = candidates.iter().map(|c| &*c.text).collect();
                let mut order = ranks.presort(&texts);
                if candidates.iter().any(|c| c.alias) {
                    order = aliases_last(order, &candidates, ranks);
                }
                let mut slots: Vec<Option<Candidate>> = candidates.into_iter().map(Some).collect();
                let sorted = order
                    .into_iter()
                    .filter_map(|k| slots.get_mut(k as usize).and_then(Option::take))
                    .collect();
                parts.push((0, sorted));
            }
            Order::Depth => {
                candidates.sort_by_cached_key(|c| depth(&c.text));
                let mut sorted = candidates.into_iter().peekable();
                while let Some(first) = sorted.next() {
                    let bucket = depth(&first.text);
                    let mut same = vec![first];
                    same.extend(std::iter::from_fn(|| {
                        sorted.next_if(|c| depth(&c.text) == bucket)
                    }));
                    parts.push((u32::from(bucket), same));
                }
            }
        }
        self.push_buckets(parts);
    }

    fn push_buckets(&mut self, parts: Vec<(u32, Vec<Candidate>)>) {
        let batches = parts
            .iter()
            .map(|(bucket, candidates)| {
                let mut items = ItemBatch::in_bucket(*bucket);
                for candidate in candidates {
                    let kind = item_kind(candidate, self.paths);
                    // The annotation goes along for the pattern's `&` components.
                    match candidate.annotation.as_deref() {
                        Some(annotation) => items.push_annotated(&candidate.text, kind, annotation),
                        None => items.push_as(&candidate.text, kind),
                    }
                }
                items
            })
            .collect();
        let Some(ids) = pushed(self.coordinator.sink().push_all(batches)) else {
            return;
        };
        for ((_, candidates), ids) in parts.into_iter().zip(ids) {
            self.index(ids.start, &candidates);
            self.shared
                .pushed
                .set(self.shared.pushed.get() + candidates.len());
            self.shared.delivered.set(true);
            self.store.push(ids.start, candidates, self.paths);
        }
    }

    fn index(&mut self, first: u32, candidates: &[Candidate]) {
        for (candidate, id) in candidates.iter().zip(first..) {
            if let Some((text, found @ None)) = &mut self.watch
                && candidate.text == *text
            {
                *found = Some(id);
            }
            if self.last_group != candidate.group {
                if let Some(group) = &candidate.group {
                    self.groups.entry(Arc::clone(group)).or_insert(id);
                }
                self.last_group.clone_from(&candidate.group);
            }
        }
    }

    pub(crate) fn end(&mut self) {
        if !self.cancel.is_cancelled()
            && let Some(files) = self
                .pending_files
                .take()
                .and_then(|slot| crate::lock(&slot).take())
            && let Some(count) = pushed(self.coordinator.end_paths(files.index()))
        {
            if let Some((text, found)) = &mut self.watch {
                *found = files.find(text);
            }
            self.shared.cut.set(files.cut());
            self.shared.pushed.set(count as usize);
            self.shared.delivered.set(count != 0);
            self.store.files = Some(Box::new(files));
            return;
        }
        let end = match self.order {
            Order::Depth => InputEnd::SortBuckets,
            Order::Arrival | Order::Groups(_) | Order::FrecencyRanks(_) => InputEnd::Keep,
        };
        self.coordinator.end_input(end);
    }

    pub(crate) fn set_query(&self, query: &str, rules: PostRules) {
        let epoch = self.coordinator.set_query(query, rules);
        self.shared.waiting.set(epoch);
    }

    pub(crate) fn matches_epoch(&self, snapshot: &MatchSnapshot) -> bool {
        snapshot.epoch() == self.shared.waiting.get()
    }

    /// After the source closes, wait for the final snapshot so the card can size itself to the rows.
    pub(crate) fn fresh_snapshot(&self) -> Option<Arc<MatchSnapshot>> {
        let snapshot = self.coordinator.snapshot();
        let seen = (snapshot.epoch(), snapshot.is_complete(), snapshot.items());
        if snapshot.revision() < self.revision
            || snapshot.epoch() < self.shared.waiting.get()
            || self.last_snapshot.borrow().ptr_eq(&Arc::downgrade(&snapshot))
            || (self.ended() && !snapshot.is_complete())
        {
            return None;
        }
        *self.last_snapshot.borrow_mut() = Arc::downgrade(&snapshot);
        self.shared.matches.set(snapshot.len());
        self.shared.applied.set(seen);
        Some(snapshot)
    }

    /// Unlike `answered`, this includes snapshots the session has yet to apply.
    pub(crate) fn matcher_answered(&self) -> bool {
        let snapshot = self.coordinator.snapshot();
        snapshot.revision() >= self.revision
            && snapshot.epoch() >= self.shared.waiting.get()
            && snapshot.items() >= self.shared.pushed.get()
    }

    /// Column widths cover all candidates regardless of the current filter.
    pub(crate) fn widest(&self) -> Widest {
        self.store.widest
    }

    pub(crate) fn candidate(&self, id: u32) -> Option<&Candidate> {
        self.store.get(id)
    }

    /// A whole result can outlive this feed without filling its display cache.
    pub(crate) fn file_selection(&self, snapshot: &Arc<MatchSnapshot>) -> Option<FileSelection> {
        Some(self.store.files.as_ref()?.selection(snapshot))
    }

    pub(crate) fn keyed(&self, key: &str) -> Option<&Candidate> {
        self.store.get(*self.store.keyed.get(key)?)
    }

    /// The displayed feed remains on screen until the matcher answers the replacement query.
    pub(crate) fn refresh_names(&mut self, ed: &ned_core::Editor) {
        for candidate in self.store.chunks.iter_mut().flatten() {
            if let Some(ned_core::list::Target::Buffer(id)) = &mut candidate.target
                && let Some(live) = ned_core::session::restore::live(ed, *id)
                && let Some(buffer) = ed.buffers.get(live)
            {
                *id = live;
                if candidate.text == *buffer.name() {
                    continue;
                }
                candidate.text = buffer.name().clone();
                candidate.title = None;
                self.store.widest = self.store.widest.with(candidate, self.paths);
            }
        }
    }

    /// Find the item for a buffer independently of equal text in other sources.
    pub(crate) fn buffer_item(&self, buffer: ned_base::BufferId) -> Option<u32> {
        self.store
            .starts
            .iter()
            .zip(&self.store.chunks)
            .find_map(|(&first, chunk)| {
                let index = chunk.iter().position(
                    |c| matches!(c.target, Some(ned_core::list::Target::Buffer(id)) if id == buffer),
                )?;
                first.checked_add(u32::try_from(index).ok()?)
            })
    }

    /// Depth and group sorting can break item order even after the promoted rows.
    pub(crate) fn in_item_order(&self) -> bool {
        !matches!(self.order, Order::Depth | Order::Groups(_))
    }

    pub(crate) fn group_start(&self, group: &str) -> Option<u32> {
        self.groups.get(group).copied()
    }

    pub(crate) fn group_count(&self) -> usize {
        self.groups.len()
    }

    pub(crate) fn watch(&mut self, text: Arc<str>) {
        if self.watch.as_ref().is_some_and(|(watched, _)| *watched == text) {
            return;
        }
        let found = self.store.find(&text);
        self.watch = Some((text, found));
    }

    pub(crate) fn watched(&self, text: &str) -> Option<u32> {
        match &self.watch {
            Some((watched, found)) if **watched == *text => *found,
            _ => None,
        }
    }

    pub(crate) fn answered(&self) -> bool {
        self.shared.answered()
    }

    pub(crate) fn ended(&self) -> bool {
        self.shared.ended.get()
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.shared.closed.set(true);
        self.core.wake(WakeKey::Stream(self.stream));
        ned_base::defer_drop((std::mem::take(&mut self.store), self.pending_files.take()));
        ned_base::defer_drop(std::mem::take(&mut self.groups));
    }
}

/// A stopped coordinator belongs to a feed being dropped. Running out of ids loses rows.
fn pushed<T>(result: Result<T, ned_match::PushError>) -> Option<T> {
    if let Err(full @ ned_match::PushError::Full) = &result {
        tracing::warn!(target: "ned_complete", "{full}: the rest of the rows are not listed");
    }
    result.ok()
}

fn item_kind(candidate: &Candidate, paths: bool) -> ItemKind<'_> {
    match candidate.dir.as_deref() {
        Some(dir) if !dir.is_empty() => ItemKind::InDir(dir),
        _ if candidate.prefix_len != 0 => ItemKind::Prefixed(candidate.prefix_len),
        _ if candidate.by_path => ItemKind::PathMatched,
        _ if paths || candidate.path => ItemKind::Path,
        _ => ItemKind::Text,
    }
}

pub(crate) fn depth(text: &str) -> u16 {
    u16::try_from(text.bytes().filter(|&b| b == b'/').count()).unwrap_or(u16::MAX)
}

/// Among candidates without history, a short mode alias would otherwise outrank a command
/// on a partial match. Known aliases keep their rank.
fn aliases_last(order: Vec<u32>, candidates: &[Candidate], ranks: &FrecencyRanks) -> Vec<u32> {
    let candidate = |k: u32| candidates.get(k as usize);
    let known = |c: &Candidate| ranks.position(&c.text) < HISTORY_LENGTH || ranks.frequency(&c.text) > 0.0;
    let first_unknown = order
        .iter()
        .position(|&k| candidate(k).is_some_and(|c| !known(c)))
        .unwrap_or(order.len());
    let (head, tail) = order.split_at(first_unknown);
    let (names, aliases): (Vec<u32>, Vec<u32>) =
        tail.iter().partition(|&&k| candidate(k).is_none_or(|c| !c.alias));
    head.iter().copied().chain(names).chain(aliases).collect()
}

struct FeedStream {
    inner: BatchApply<CandidateBatch>,
    session: PickerId,
    shared: Rc<FeedShared>,
}

impl StreamStep for FeedStream {
    fn id(&self) -> u64 {
        self.inner.id()
    }

    fn origin(&self) -> &'static str {
        "complete.feed"
    }

    fn step(&mut self, cx: &mut Cx<'_>) -> Progress {
        if self.shared.closed.get() {
            return Progress::Done;
        }
        let progress = self.inner.step(cx);
        if let Some(batch) = take_handed(cx) {
            session::feed_arrived(cx, self.session, &self.shared, batch);
        }
        if self.inner.is_finished() && !self.shared.ended.get() {
            self.shared.ended.set(true);
            session::feed_ended(cx, self.session, &self.shared);
        }
        session::feed_matched(cx, self.session, &self.shared);
        progress
    }

    fn is_idle(&self) -> bool {
        self.shared.closed.get() || (self.inner.is_idle() && self.shared.answered())
    }

    fn is_finished(&self) -> bool {
        self.shared.closed.get()
    }

    /// With no batch ready, the next wake comes from the producer or the matcher.
    fn waits_elsewhere(&self) -> bool {
        !self.shared.closed.get() && self.inner.is_idle() && !self.shared.answered()
    }
}
