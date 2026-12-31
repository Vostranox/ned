// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each session's coordinator owns the store and publishes a snapshot before calling [`MatchReady`]
//! callbacks. A new query cancels stale work at chunk boundaries.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use crossbeam_channel::{Receiver, Sender, unbounded};
use ned_base::thread::{self, Role};
use ned_base::{CpuBudget, ErrorKind, Kinded, Prio};
use rayon::prelude::*;

use crate::arena::{self, Chunk, ItemBatch, ItemKind, Store};
use crate::frecency::{ActiveRules, PostRules};
use crate::matchers::{Step, intersect, match_chunk, match_paths};
use crate::pattern::{Pattern, PatternConfig, Query};
use crate::refine::{Cache, Entry, Start};
use crate::snapshot::{ChunkResult, IndexedPaths, MatchSnapshot, Survivors};

/// Wait less than a frame at 60 Hz for small batches to fill a chunk.
pub const SEAL_DELAY: Duration = Duration::from_millis(4);

/// Cap the work accumulated before a publication even when batches arrive faster than the clock ticks.
const DRAIN_LIMIT: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum PushError {
    #[error("the matcher stopped")]
    Closed,
    #[error("the list cannot hold more than 4294967295 items")]
    Full,
}

impl Kinded for PushError {
    fn kind(&self) -> ErrorKind {
        match self {
            PushError::Closed => ErrorKind::Cancelled,
            PushError::Full => ErrorKind::TooLarge,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MatchError {
    #[error("cannot start the matcher threads: {0}")]
    Pool(String),
    #[error("cannot start the coordinator thread: {0}")]
    Thread(#[from] std::io::Error),
}

impl Kinded for MatchError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Io
    }
}

/// Interactive permits let chunk jobs use the reserved CPU budget while a picker waits.
#[derive(Debug)]
pub struct MatchPool {
    pool: rayon::ThreadPool,
    budget: CpuBudget,
}

impl MatchPool {
    pub fn new(budget: CpuBudget) -> Result<Self, MatchError> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(budget.size())
            .stack_size(thread::STACK_SIZE)
            .thread_name(|i| format!("ned-rayon-{i}"))
            .start_handler(|_| thread::enter_role(Role::CpuBackground))
            .build()
            .map_err(|error| MatchError::Pool(error.to_string()))?;
        Ok(Self { pool, budget })
    }

    /// Returns `None` if a job detects a stale query before or after waiting for its permit.
    fn run(
        &self,
        jobs: &[Job<'_>],
        stale: &(dyn Fn() -> bool + Sync),
        prepare: Option<&(dyn Fn() + Sync)>,
    ) -> Option<Vec<ChunkResult>> {
        let matched = || {
            jobs.par_iter()
                .map(|job| {
                    if stale() {
                        return None;
                    }
                    let _permit = self.budget.acquire(Prio::Interactive);
                    if stale() {
                        return None;
                    }
                    Some(job.run())
                })
                .collect()
        };
        self.pool.install(|| match prepare {
            Some(prepare) => {
                rayon::join(matched, || {
                    // A stale query's highlights are never shown: no permit to wait for.
                    if stale() {
                        return;
                    }
                    let _permit = self.budget.acquire(Prio::Interactive);
                    if !stale() {
                        prepare();
                    }
                })
                .0
            }
            None => matched(),
        })
    }
}

struct Job<'a> {
    chunk: &'a Chunk,
    prev: Option<&'a ChunkResult>,
    /// All steps, including those already checked by the cached query.
    all: &'a [&'a Step],
    /// Steps remaining after reuse of the cached result, or all steps for an uncached chunk.
    steps: &'a [&'a Step],
    /// A name can match even if the full path fails, so [`match_paths`] must check both.
    check_names_separately: bool,
    rules: &'a ActiveRules<'a>,
    /// The cached result used the same post-rules.
    keep_hits: bool,
    annotated: Option<(&'a Pattern, &'a Store)>,
}

impl Job<'_> {
    fn run(&self) -> ChunkResult {
        if let Some(prev) = self.prev
            && self.keep_hits
            && self.steps.is_empty()
        {
            return prev.clone();
        }
        // A refinement can only match prior survivors, whether they matched by name or path.
        let within = self.prev.and_then(|prev| prev.survivors.as_list());
        if self.check_names_separately && self.chunk.by_path().is_some() {
            let (survivors, mut by_name) = match_paths(self.chunk, self.all, within);
            let before = survivors.len();
            let survivors = self.on_annotations(Survivors::List(survivors.into()));
            if let Survivors::List(kept) = &survivors
                && kept.len() != before
            {
                by_name = intersect(&by_name, kept);
            }
            let hits = self.rules.hits(self.chunk, &survivors);
            return ChunkResult::new(survivors, hits, Some(by_name.into()));
        }
        // A cached name match may have failed on the full path. Recheck all steps on those survivors.
        let (prev, steps) = match self.prev {
            Some(prev) if prev.by_name.is_some() => (None, self.all),
            prev => (prev, self.steps),
        };
        let survivors = if steps.is_empty() {
            prev.map_or(Survivors::All(self.chunk.len()), |prev| prev.survivors.clone())
        } else {
            Survivors::List(match_chunk(self.chunk, steps, within).into())
        };
        let survivors = self.on_annotations(survivors);
        let hits = self.rules.hits(self.chunk, &survivors);
        ChunkResult::new(survivors, hits, None)
    }

    /// Missing annotations count as empty.
    fn on_annotations(&self, survivors: Survivors) -> Survivors {
        let Some((pattern, store)) = self.annotated else {
            return survivors;
        };
        let kept = |&i: &u32| pattern.matches_annotation(store.annotation(self.chunk.id(i as usize)));
        let kept: Vec<u32> = match &survivors {
            Survivors::All(n) => (0..arena::index(*n)).filter(kept).collect(),
            Survivors::List(list) => list.iter().copied().filter(kept).collect(),
        };
        Survivors::List(kept.into())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatchReady {
    /// The query's epoch, zero before the first [`Coordinator::set_query`].
    pub epoch: u64,
    pub rows: usize,
    pub complete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEnd {
    /// Keep arrival order within each bucket.
    Keep,
    /// Sort each bucket by text so a parallel walk ends in a deterministic order.
    SortBuckets,
}

enum Msg {
    Items {
        first: u32,
        batches: Vec<ItemBatch>,
    },
    Query {
        epoch: u64,
        input: String,
        rules: PostRules,
    },
    Revise(Vec<(u32, ItemBatch)>),
    End(InputEnd),
    Paths(Arc<dyn IndexedPaths>),
    Sorted(Vec<Chunk>),
    Stop,
}

struct Shared {
    epoch: AtomicU64,
    /// A stop was requested: seen before the messages queued ahead of the stop.
    stopping: AtomicBool,
    next_id: AtomicU32,
    published: ArcSwap<MatchSnapshot>,
}

impl Shared {
    fn stale(&self, epoch: u64) -> bool {
        self.epoch.load(Ordering::SeqCst) != epoch
    }
}

/// Dropping the handle requests a stop without waiting.
pub struct Coordinator {
    tx: Sender<Msg>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Coordinator {
    /// Until the first query the empty query is current, so pushed items show as they arrive.
    pub fn spawn(
        pool: Arc<MatchPool>,
        config: PatternConfig,
        ready: impl Fn(MatchReady) + Send + 'static,
    ) -> Result<Self, MatchError> {
        static SESSIONS: AtomicU64 = AtomicU64::new(0);
        let pattern = Arc::new(Pattern::compile("", &config));
        let shared = Arc::new(Shared {
            epoch: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            next_id: AtomicU32::new(0),
            published: ArcSwap::from_pointee(MatchSnapshot::empty(Arc::clone(&pattern))),
        });
        let (tx, rx) = unbounded();
        let mut cache = Cache::default();
        cache.insert(Entry {
            pattern,
            rules: Arc::new(PostRules::none()),
            results: Vec::new(),
        });
        let name = format!("ned-match-{}", SESSIONS.fetch_add(1, Ordering::Relaxed));
        let worker = Worker {
            pool,
            config,
            shared: Arc::clone(&shared),
            ready: Box::new(ready),
            tx: tx.clone(),
            name: name.clone(),
            store: Store::default(),
            indexed: None,
            cache,
            epoch: 0,
            pending: None,
            end: None,
            ended: false,
            sort: Sort::Idle,
            sorted: false,
        };
        let thread = thread::spawn_named(name, Role::Matcher, move || worker.serve(&rx))?;
        Ok(Self {
            tx,
            shared,
            thread: Some(thread),
        })
    }

    pub fn sink(&self) -> ItemSink {
        ItemSink {
            tx: self.tx.clone(),
            shared: Arc::clone(&self.shared),
        }
    }

    /// Updates previously published items by id, each replacement a single-item batch.
    pub fn revise(&self, changes: Vec<(u32, ItemBatch)>) {
        self.send(Msg::Revise(changes));
    }

    /// Returns the new epoch carried by snapshots for this query. Jobs already matching a chunk finish it.
    /// Advancing the epoch before sending lets workers stop while the query is still queued.
    pub fn set_query(&self, input: &str, rules: PostRules) -> u64 {
        let epoch = self.shared.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.send(Msg::Query {
            epoch,
            input: input.to_owned(),
            rules,
        });
        epoch
    }

    /// Signals the end of input. Snapshots become complete once matching and any requested sort finish.
    pub fn end_input(&self, end: InputEnd) {
        self.send(Msg::End(end));
    }

    /// The empty query can read the index directly. Returns the number of ids, starting at zero.
    /// [`PushError::Closed`] also means input was already supplied.
    pub fn end_paths(&self, paths: Arc<dyn IndexedPaths>) -> Result<u32, PushError> {
        let (names, by_path) = paths.counts();
        let count = names
            .checked_add(by_path)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(PushError::Full)?;
        // Claim the store exclusively. No batch can precede or follow the index.
        self.shared
            .next_id
            .compare_exchange(0, u32::MAX, Ordering::Relaxed, Ordering::Relaxed)
            .map_err(|_| PushError::Closed)?;
        self.tx.send(Msg::Paths(paths)).map_err(|_| PushError::Closed)?;
        Ok(count)
    }

    pub fn snapshot(&self) -> Arc<MatchSnapshot> {
        self.shared.published.load_full()
    }

    pub fn reader(&self) -> SnapshotReader {
        SnapshotReader(Arc::clone(&self.shared))
    }

    pub fn epoch(&self) -> u64 {
        self.shared.epoch.load(Ordering::SeqCst)
    }

    /// Stops the coordinator and waits for it to free the store. Call only off the core and UI threads.
    pub fn stop(mut self) {
        self.request_stop();
        if let Some(thread) = self.thread.take() {
            // A panic of the thread was reported by its hook already.
            let _ = thread.join();
        }
    }

    fn request_stop(&self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        self.shared.epoch.fetch_add(1, Ordering::SeqCst);
        self.send(Msg::Stop);
    }

    /// Send errors mean the coordinator has already shut down.
    fn send(&self, msg: Msg) {
        let _ = self.tx.send(msg);
    }
}

impl Drop for Coordinator {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.request_stop();
        }
    }
}

#[derive(Clone)]
pub struct ItemSink {
    tx: Sender<Msg>,
    shared: Arc<Shared>,
}

impl ItemSink {
    /// Returns ids in batch order. To amortize messages, batch about a thousand items or a few
    /// milliseconds of arrivals.
    pub fn push(&self, batch: ItemBatch) -> Result<Range<u32>, PushError> {
        let mut ids = self.push_all(vec![batch])?;
        Ok(ids.pop().unwrap_or_default())
    }

    /// Batches are accepted and published together. An annotation in the last batch activates
    /// the `&` filter even for the first.
    pub fn push_all(&self, batches: Vec<ItemBatch>) -> Result<Vec<Range<u32>>, PushError> {
        let count = batches
            .iter()
            .try_fold(0u32, |sum, batch| {
                u32::try_from(batch.len())
                    .ok()
                    .and_then(|len| sum.checked_add(len))
            })
            .ok_or(PushError::Full)?;
        // A rejected batch must leave the next id free.
        let next_id = &self.shared.next_id;
        let mut first = next_id.load(Ordering::Relaxed);
        loop {
            let end = first.checked_add(count).ok_or(PushError::Full)?;
            match next_id.compare_exchange_weak(first, end, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(now) => first = now,
            }
        }
        let mut next = first;
        let ids = batches
            .iter()
            .map(|batch| {
                let start = next;
                next += arena::index(batch.len());
                start..next
            })
            .collect();
        self.tx
            .send(Msg::Items { first, batches })
            .map_err(|_| PushError::Closed)?;
        Ok(ids)
    }
}

#[derive(Clone)]
pub struct SnapshotReader(Arc<Shared>);

impl SnapshotReader {
    pub fn load(&self) -> Arc<MatchSnapshot> {
        self.0.published.load_full()
    }
}

struct Worker {
    pool: Arc<MatchPool>,
    config: PatternConfig,
    shared: Arc<Shared>,
    ready: Box<dyn Fn(MatchReady) + Send>,
    tx: Sender<Msg>,
    name: String,
    store: Store,
    indexed: Option<Arc<dyn IndexedPaths>>,
    /// The last cache entry belongs to the current query.
    cache: Cache,
    epoch: u64,
    pending: Option<(u64, String, PostRules)>,
    end: Option<InputEnd>,
    ended: bool,
    sort: Sort,
    /// Distinguishes an installed sort result from a sort that never started. Both leave `sort` idle.
    sorted: bool,
}

/// Tracks the original chunks so the coordinator can reject a stale [`InputEnd::SortBuckets`] result.
enum Sort {
    Idle,
    Running(Vec<Arc<Chunk>>),
    Arrived(Vec<Arc<Chunk>>, Vec<Chunk>),
}

impl Sort {
    /// A retry can finish inline if its thread cannot start. Install that result before
    /// waiting on the channel again, since no further message may arrive.
    fn install(&mut self, store: &mut Store, retry: impl Fn(&Store) -> Self) -> bool {
        while let Self::Arrived(base, sorted) = self {
            if store.replace_sorted(base, std::mem::take(sorted)) {
                *self = Self::Idle;
                return true;
            }
            *self = retry(store);
        }
        false
    }
}

impl Worker {
    fn serve(mut self, rx: &Receiver<Msg>) {
        while let Ok(msg) = rx.recv() {
            let annotated = self.store.has_annotations();
            if !self.take(msg) || !self.drain(rx) {
                return;
            }
            // The stop message may still be queued behind the drained messages.
            if self.shared.stopping.load(Ordering::SeqCst) {
                return;
            }
            if self.indexed.is_some() && self.needs_text() && !self.load_paths() {
                return;
            }
            if annotated != self.store.has_annotations() {
                self.cache.annotations_changed();
            }
            if let Some(rebuilt) = self.store.seal() {
                self.cache.truncate(rebuilt);
            }
            self.work();
        }
    }

    /// Bound each drain so a busy producer cannot delay publication indefinitely.
    fn drain(&mut self, rx: &Receiver<Msg>) -> bool {
        let deadline = Instant::now() + SEAL_DELAY;
        for _ in 1..DRAIN_LIMIT {
            if Instant::now() >= deadline {
                break;
            }
            let msg = match rx.try_recv() {
                Ok(msg) => msg,
                Err(_)
                    if self.pending.is_none()
                        && self.end.is_none()
                        && !matches!(self.sort, Sort::Arrived(..))
                        && self.store.has_open() =>
                {
                    let Ok(msg) = rx.recv_deadline(deadline) else {
                        break;
                    };
                    msg
                }
                Err(_) => break,
            };
            if !self.take(msg) {
                return false;
            }
        }
        true
    }

    fn take(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Items { mut first, batches } => {
                for batch in batches {
                    let count = arena::index(batch.len());
                    self.store.add(first, batch);
                    first = first.wrapping_add(count);
                }
            }
            Msg::Query { epoch, input, rules } => {
                // Concurrent callers can send out of order. Keep the highest pending epoch.
                if epoch > self.epoch && self.pending.as_ref().is_none_or(|(newest, ..)| epoch > *newest) {
                    self.pending = Some((epoch, input, rules));
                }
            }
            Msg::Revise(changes) => {
                if !self.load_paths() {
                    return false;
                }
                if let Some(first) = self.store.revise(changes) {
                    self.cache.truncate(first);
                }
            }
            Msg::End(end) => self.end = Some(end),
            Msg::Paths(paths) => {
                self.indexed = Some(paths);
                self.end = Some(InputEnd::Keep);
            }
            Msg::Sorted(sorted) => {
                if let Sort::Running(base) = &mut self.sort {
                    let base = std::mem::take(base);
                    self.sort = Sort::Arrived(base, sorted);
                }
            }
            Msg::Stop => return false,
        }
        true
    }

    fn work(&mut self) {
        let start =
            |store: &Store| Self::start_sort(store, &self.name, &self.tx, &self.pool.budget, &self.shared);
        if let Some(end) = self.end.take() {
            self.ended = true;
            if end == InputEnd::SortBuckets && !self.sorted && matches!(self.sort, Sort::Idle) {
                self.sort = start(&self.store);
            }
        }
        if self.sort.install(&mut self.store, start) {
            self.sorted = true;
            self.cache.restart();
        }
        if let Some((epoch, input, rules)) = self.pending.take() {
            self.query(epoch, &input, rules);
        } else {
            self.delta();
        }
    }

    /// The filter can arrive before the listing, in the same drain, or after it.
    fn needs_text(&self) -> bool {
        match &self.pending {
            Some((_, input, rules)) => !input.is_empty() || !rules.is_empty(),
            None => self
                .cache
                .current()
                .is_some_and(|entry| !entry.pattern.matches_everything() || !entry.rules.is_empty()),
        }
    }

    /// Keep the row ids from the unfiltered index when switching to chunks.
    fn load_paths(&mut self) -> bool {
        let Some(paths) = self.indexed.take() else {
            return true;
        };
        if self.shared.stopping.load(Ordering::SeqCst) {
            return false;
        }
        let _permit = self.pool.budget.acquire(Prio::Interactive);
        let (names, by_path) = paths.counts();
        let count = names + by_path;
        for first in (0..count).step_by(arena::CHUNK_ITEMS) {
            if self.shared.stopping.load(Ordering::SeqCst) {
                return false;
            }
            let mut items = ItemBatch::in_bucket(u32::MAX);
            for i in first..count.min(first.saturating_add(arena::CHUNK_ITEMS)) {
                let kind = if i < names {
                    ItemKind::Path
                } else {
                    ItemKind::PathMatched
                };
                items.push_as(paths.path(i), kind);
            }
            self.store.add(arena::index(first), items);
        }
        true
    }

    /// Keep matching queries on the unsorted chunks while the sort runs.
    fn start_sort(
        store: &Store,
        name: &str,
        tx: &Sender<Msg>,
        budget: &CpuBudget,
        shared: &Arc<Shared>,
    ) -> Sort {
        let base = store.chunks().to_vec();
        let chunks = base.clone();
        let (tx, budget, shared) = (tx.clone(), budget.clone(), Arc::clone(shared));
        let spawned = thread::spawn_named(format!("{name}-sort"), Role::CpuBackground, move || {
            let stopping = || shared.stopping.load(Ordering::SeqCst);
            if stopping() {
                return;
            }
            let _permit = budget.acquire(Prio::Background);
            if !stopping() {
                let _ = tx.send(Msg::Sorted(arena::sorted(&chunks)));
            }
        });
        match spawned {
            Ok(_) => Sort::Running(base),
            Err(_) => {
                let sorted = arena::sorted(&base);
                Sort::Arrived(base, sorted)
            }
        }
    }

    fn query(&mut self, epoch: u64, input: &str, rules: PostRules) {
        if self.shared.stale(epoch) {
            return;
        }
        let query = Query::parse(input);
        let (pattern, start) = match self.cache.find(&query) {
            Some(hit) => (Arc::clone(&self.cache.get(hit).pattern), Start::Hit(hit)),
            None => {
                let pattern = Arc::new(Pattern::new(query, &self.config));
                let start = self.cache.start(&pattern, |n| self.store.uncovered(n));
                (pattern, start)
            }
        };
        let rules = Arc::new(rules);
        let Some(results) = self.results(&pattern, &rules, start, epoch) else {
            return;
        };
        // Full cache hits, empty stores and a last job already running can miss the worker checks.
        if self.shared.stale(epoch) {
            return;
        }
        self.epoch = epoch;
        self.cache.insert(Entry {
            pattern,
            rules,
            results,
        });
        self.publish();
    }

    fn results(
        &self,
        pattern: &Pattern,
        rules: &PostRules,
        start: Start,
        epoch: u64,
    ) -> Option<Vec<ChunkResult>> {
        let all: Vec<&Step> = pattern.steps().iter().collect();
        let mut steps = Vec::new();
        let mut keep_hits = false;
        let base: &[ChunkResult] = match start {
            Start::Hit(k) => {
                let hit = self.cache.get(k);
                keep_hits = *hit.rules == *rules;
                if keep_hits && hit.results.len() == self.store.chunks().len() {
                    return Some(hit.results.clone());
                }
                &hit.results
            }
            Start::Ancestor(k, remaining) => {
                steps.extend(remaining.iter().map(|&s| &pattern.steps()[s]));
                &self.cache.get(k).results
            }
            Start::Scratch => &[],
        };
        let active = rules.active(pattern);
        let annotated = self.annotated(pattern);
        let jobs: Vec<Job<'_>> = self
            .store
            .chunks()
            .iter()
            .enumerate()
            .map(|(k, chunk)| {
                let prev = base.get(k);
                Job {
                    chunk,
                    prev,
                    all: &all,
                    steps: if prev.is_some() { &steps } else { &all },
                    check_names_separately: !pattern.name_implies_path(chunk),
                    rules: &active,
                    keep_hits,
                    annotated,
                }
            })
            .collect();
        let shared = &*self.shared;
        let prepare = || pattern.prepare_highlights();
        let prepare: Option<&(dyn Fn() + Sync)> = pattern.highlights_pending().then_some(&prepare);
        self.pool.run(&jobs, &|| shared.stale(epoch), prepare)
    }

    fn annotated<'a>(&'a self, pattern: &'a Pattern) -> Option<(&'a Pattern, &'a Store)> {
        (pattern.has_annotation_components() && self.store.has_annotations())
            .then_some((pattern, &self.store))
    }

    fn delta(&mut self) {
        let Some(current) = self.cache.current() else {
            return;
        };
        let covered = current.results.len();
        let chunks = self.store.chunks();
        if covered == chunks.len() {
            let published = self.shared.published.load();
            if self.complete() != published.is_complete() || self.store.revision != published.revision() {
                self.publish();
            }
            return;
        }
        let steps: Vec<&Step> = current.pattern.steps().iter().collect();
        let active = current.rules.active(&current.pattern);
        let annotated = self.annotated(&current.pattern);
        let jobs: Vec<Job<'_>> = chunks[covered..]
            .iter()
            .map(|chunk| Job {
                chunk,
                prev: None,
                all: &steps,
                steps: &steps,
                check_names_separately: !current.pattern.name_implies_path(chunk),
                rules: &active,
                keep_hits: false,
                annotated,
            })
            .collect();
        let (epoch, shared) = (self.epoch, &*self.shared);
        let Some(results) = self.pool.run(&jobs, &|| shared.stale(epoch), None) else {
            return;
        };
        if let Some(current) = self.cache.current_mut() {
            current.results.extend(results);
        }
        self.publish();
    }

    fn complete(&self) -> bool {
        self.ended
            && matches!(self.sort, Sort::Idle)
            && self
                .cache
                .current()
                .is_some_and(|current| current.results.len() == self.store.chunks().len())
    }

    fn publish(&mut self) {
        let Some(current) = self.cache.current() else {
            return;
        };
        let complete = self.complete();
        let snapshot = match &self.indexed {
            Some(paths) => {
                MatchSnapshot::indexed(self.epoch, Arc::clone(&current.pattern), Arc::clone(paths))
            }
            None => MatchSnapshot::build(self.epoch, &self.store, current, complete),
        };
        let ready = MatchReady {
            epoch: self.epoch,
            rows: snapshot.len(),
            complete,
        };
        self.shared.published.store(Arc::new(snapshot));
        (self.ready)(ready);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_past_the_last_id_is_refused_and_reserves_nothing() {
        let pool = Arc::new(MatchPool::new(CpuBudget::new(1)).expect("pool"));
        let coordinator = Coordinator::spawn(pool, PatternConfig::default(), |_| {}).expect("coordinator");
        let sink = coordinator.sink();
        coordinator.shared.next_id.store(u32::MAX - 2, Ordering::Relaxed);
        assert_eq!(
            sink.push(["a", "b", "c"].into_iter().collect()),
            Err(PushError::Full),
            "three ids past the last one"
        );
        assert_eq!(
            sink.push_all(vec![
                ["a"].into_iter().collect(),
                ["b", "c"].into_iter().collect()
            ]),
            Err(PushError::Full),
            "batches that only together go past it"
        );
        assert_eq!(
            sink.push(["a", "b"].into_iter().collect()),
            Ok(u32::MAX - 2..u32::MAX),
            "the ids left still number a batch that fits"
        );
        assert_eq!(sink.push(["c"].into_iter().collect()), Err(PushError::Full));
        coordinator.stop();
    }

    #[test]
    fn an_inline_retry_of_a_stale_sort_needs_no_further_message() {
        let inline = |store: &Store| Sort::Arrived(store.chunks().to_vec(), arena::sorted(store.chunks()));
        let mut store = Store::of_chunks(&[&["z", "b"]]);
        let mut sort = inline(&store);
        store.revise(vec![(1, ["a"].into_iter().collect())]);
        assert!(sort.install(&mut store, inline));
        assert!(matches!(sort, Sort::Idle));
        assert_eq!(store.chunks()[0].item(0), "a");
    }

    #[test]
    fn a_stop_behind_a_backlog_needs_no_permit() {
        let budget = CpuBudget::new(1);
        let pool = Arc::new(MatchPool::new(budget.clone()).expect("pool"));
        let (entered, in_ready) = unbounded::<()>();
        let (release, gate) = unbounded::<()>();
        let first = AtomicBool::new(true);
        let coordinator = Coordinator::spawn(pool, PatternConfig::default(), move |_| {
            if first.swap(false, Ordering::SeqCst) {
                let _ = entered.send(());
                let _ = gate.recv();
            }
        })
        .expect("coordinator");
        let sink = coordinator.sink();
        sink.push(["alpha"].into_iter().collect()).expect("push");
        in_ready
            .recv_timeout(Duration::from_secs(20))
            .expect("the first publication");
        // Queue a query that needs a permit and keep the stop beyond the first drain.
        coordinator.set_query("a$", PostRules::none());
        for _ in 0..DRAIN_LIMIT {
            sink.push(["beta"].into_iter().collect()).expect("push");
        }
        // The shared permit and the Interactive reservation.
        let permits = [
            budget.acquire(Prio::Interactive),
            budget.acquire(Prio::Interactive),
        ];
        let shared = Arc::clone(&coordinator.shared);
        let asked = shared.epoch.load(Ordering::SeqCst);
        let (stopped, done) = unbounded();
        let stopper = std::thread::spawn(move || {
            coordinator.stop();
            let _ = stopped.send(());
        });
        while shared.epoch.load(Ordering::SeqCst) == asked {
            std::thread::yield_now();
        }
        release.send(()).expect("release");
        let finished = done.recv_timeout(Duration::from_secs(20));
        drop(permits);
        stopper.join().expect("the stop");
        assert!(finished.is_ok(), "the stop waited for the permit");
    }

    #[test]
    fn a_late_cache_hit_cannot_replace_a_newer_query() {
        let pool = Arc::new(MatchPool::new(CpuBudget::new(1)).expect("pool"));
        let (ready, published) = unbounded();
        let coordinator = Coordinator::spawn(pool, PatternConfig::default(), move |r| {
            let _ = ready.send(r);
        })
        .expect("coordinator");
        coordinator
            .sink()
            .push(["alpha", "beta"].into_iter().collect())
            .expect("push");
        published
            .recv_timeout(Duration::from_secs(20))
            .expect("empty query");
        let older = coordinator.shared.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let newer = coordinator.set_query("beta", PostRules::none());
        while published
            .recv_timeout(Duration::from_secs(20))
            .expect("newer")
            .epoch
            != newer
        {}
        // The caller that reserved the older epoch finally sends its empty query.
        coordinator.send(Msg::Query {
            epoch: older,
            input: String::new(),
            rules: PostRules::none(),
        });
        coordinator.end_input(InputEnd::Keep);
        let final_result = published.recv_timeout(Duration::from_secs(20)).expect("end");
        assert_eq!(
            final_result,
            MatchReady {
                epoch: newer,
                rows: 1,
                complete: true
            }
        );
        coordinator.stop();
    }

    fn matched(coordinator: &Coordinator, published: &Receiver<MatchReady>, input: &str) -> Vec<String> {
        let epoch = coordinator.set_query(input, PostRules::none());
        loop {
            let r: MatchReady = published
                .recv_timeout(Duration::from_secs(20))
                .expect("a snapshot");
            if r.epoch == epoch && r.complete {
                break;
            }
        }
        let snapshot = coordinator.snapshot();
        snapshot
            .rows(0..snapshot.len())
            .map(|row| row.text.to_owned())
            .collect()
    }

    /// Separate messages could fill a drain before the only annotation arrives.
    #[test]
    fn batches_pushed_together_are_filtered_by_annotations_from_the_first_snapshot() {
        let pool = Arc::new(MatchPool::new(CpuBudget::new(2)).expect("the pool starts"));
        let reader = Arc::new(std::sync::OnceLock::<SnapshotReader>::new());
        let (ready, published) = unbounded();
        let seen = Arc::clone(&reader);
        let coordinator = Coordinator::spawn(pool, PatternConfig::default(), move |r: MatchReady| {
            let rows: Vec<String> = seen.get().map_or_else(Vec::new, |reader| {
                let snapshot = reader.load();
                snapshot
                    .rows(0..snapshot.len())
                    .map(|row| row.text.to_owned())
                    .collect()
            });
            let _ = ready.send((r, rows));
        })
        .expect("the coordinator starts");
        let _ = reader.set(coordinator.reader());
        let epoch = coordinator.set_query("item &wanted", PostRules::none());
        let count = 2 * DRAIN_LIMIT;
        let batches = (0..count)
            .map(|i| {
                let mut batch = ItemBatch::in_bucket(arena::index(i % 2));
                if i + 1 == count {
                    batch.push_annotated(&format!("item{i}"), crate::ItemKind::Text, "wanted");
                } else {
                    batch.push(&format!("item{i}"));
                }
                batch
            })
            .collect();
        coordinator
            .sink()
            .push_all(batches)
            .expect("the coordinator runs");
        coordinator.end_input(InputEnd::Keep);
        let wanted = format!("item{}", count - 1);
        loop {
            let (r, rows) = published
                .recv_timeout(Duration::from_secs(20))
                .expect("a snapshot");
            assert!(rows.iter().all(|row| *row == wanted), "{rows:?}");
            if r.epoch == epoch && r.complete {
                assert_eq!(rows, [wanted]);
                break;
            }
        }
        coordinator.stop();
    }

    #[test]
    fn revising_a_row_preserves_its_id_and_rematches_cached_queries() {
        let pool = Arc::new(MatchPool::new(CpuBudget::new(2)).expect("pool"));
        let (ready, published) = unbounded();
        let coordinator = Coordinator::spawn(pool, PatternConfig::default(), move |r| {
            let _ = ready.send(r);
        })
        .expect("coordinator");
        let mut original = ItemBatch::new();
        original.push("fixed");
        original.push("session");
        coordinator.sink().push(original).expect("input");
        coordinator.end_input(InputEnd::Keep);
        assert!(matched(&coordinator, &published, "login").is_empty());
        let mut title = ItemBatch::new();
        title.push("session login");
        coordinator.revise(vec![(1, title)]);
        loop {
            published
                .recv_timeout(Duration::from_secs(20))
                .expect("the revision wakes the picker");
            let snapshot = coordinator.snapshot();
            if snapshot.revision() == 1 {
                assert_eq!(snapshot.row(0).expect("a new match").text, "session login");
                break;
            }
        }
        assert_eq!(matched(&coordinator, &published, "login"), ["session login"]);
        assert_eq!(coordinator.snapshot().row(0).expect("matching row").id, 1);
        coordinator.stop();
    }
}
