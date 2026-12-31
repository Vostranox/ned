// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Cached fd listings are filtered in memory on each keystroke.
//! An initial rescan without named changes triggers a timestamp check on the next
//! lookup to cover the gap before watches were installed.

use std::collections::HashMap;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use ned_base::{CancelToken, CpuBudget};
use ned_platform::fs::local::status_changed;
use ned_platform::watch::{Depth, FsBatch, IgnoreFiles, WatchHub, WatchSpec, WatchSub};
use parking_lot::Mutex;

use super::fd::{self, DepthBuckets, EntryKind, FdHit, FdQuery, Skipped};
use super::{FD_IGNORE, IgnoreMode, WalkError};

const DEBOUNCE: Duration = Duration::from_millis(200);

const MAX_LATENCY: Duration = Duration::from_secs(1);

/// Default for `files.listing_keep_ms` after the last lease ends.
pub const KEEP: Duration = Duration::from_secs(60);

const IGNORE_FILES: [&str; 3] = [".gitignore", ".ignore", FD_IGNORE];

/// Timestamps can be coarse (a second on some file systems, two on FAT) and lag the clock a little.
pub const STAMP_SLACK: Duration = Duration::from_secs(2);

pub const MAX_ROOTS: usize = 16;

pub const MAX_ENTRIES: usize = 4_000_000;

#[derive(Clone, Copy, Debug)]
struct Entry {
    /// The end of its path in the arena (the path starts where the previous one ends).
    end: u32,
    /// The start of its last component.
    name: u32,
    depth: u16,
    kind: EntryKind,
}

/// A completed walk in depth and relative path order, or a batch in input order.
#[derive(Debug)]
pub struct Listing {
    root: PathBuf,
    mode: IgnoreMode,
    paths: String,
    entries: Vec<Entry>,
    files: usize,
    skipped: Skipped,
}

impl Listing {
    pub fn build(
        root: &Path,
        mode: IgnoreMode,
        budget: Option<&CpuBudget>,
        cancel: &CancelToken,
    ) -> Result<Listing, WalkError> {
        let found = Mutex::new(DepthBuckets::default());
        let skipped = fd::search(root, None, mode, budget, cancel, &|hits| {
            found.lock().extend(hits)
        })?;
        let mut listing = Self::from_hits(root, mode, &found.into_inner().into_vec())?;
        listing.skipped = skipped;
        Ok(listing)
    }

    pub fn from_hits(root: &Path, mode: IgnoreMode, hits: &[FdHit]) -> Result<Self, WalkError> {
        let mut paths = String::with_capacity(packed_bytes(hits.iter().map(|h| h.path.len()))?);
        let mut entries = Vec::with_capacity(hits.len());
        let mut files = 0;
        for hit in hits {
            files += usize::from(hit.kind == EntryKind::File);
            let start = paths.len();
            paths.push_str(&hit.path);
            let name = hit.path.rfind('/').map_or(start, |i| start + i + 1);
            entries.push(Entry {
                end: paths.len() as u32,
                name: name as u32,
                depth: u16::try_from(hit.depth).unwrap_or(u16::MAX),
                kind: hit.kind,
            });
        }
        Ok(Listing {
            root: root.to_path_buf(),
            mode,
            paths,
            entries,
            files,
            skipped: Skipped::default(),
        })
    }

    /// Heap capacity of the packed paths and entry table, excluding watches and allocator overhead.
    pub fn storage_bytes(&self) -> usize {
        self.paths.capacity() + self.entries.capacity() * std::mem::size_of::<Entry>()
    }

    pub fn files(&self) -> usize {
        self.files
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn skipped(&self) -> &Skipped {
        &self.skipped
    }

    pub fn mode(&self) -> IgnoreMode {
        self.mode
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entry `i`'s path relative to the root, `/`-separated.
    pub fn path(&self, i: usize) -> &str {
        let start = if i == 0 {
            0
        } else {
            self.entries[i - 1].end as usize
        };
        &self.paths[start..self.entries[i].end as usize]
    }

    pub fn name(&self, i: usize) -> &str {
        &self.paths[self.entries[i].name as usize..self.entries[i].end as usize]
    }

    /// Entry `i`'s depth (1 for the root's entries).
    pub fn depth(&self, i: usize) -> usize {
        usize::from(self.entries[i].depth)
    }

    pub fn kind(&self, i: usize) -> EntryKind {
        self.entries[i].kind
    }

    /// Pruning checks ancestor names even when a parent arrives in another batch.
    pub fn filter(&self, query: &FdQuery, cancel: &CancelToken) -> Result<Vec<u32>, WalkError> {
        let mut out = Vec::new();
        'entries: for i in 0..self.entries.len() {
            if i % CANCEL_EVERY == 0 {
                cancel.check().map_err(|_| WalkError::Cancelled)?;
            }
            let kind = self.kind(i);
            if !query.matches(self.name(i).as_bytes(), kind)? {
                continue;
            }
            if query.prunes() {
                for dir in self.path(i).rsplit('/').skip(1) {
                    if query.matches(dir.as_bytes(), EntryKind::Dir)? {
                        continue 'entries;
                    }
                }
            }
            out.push(i as u32);
        }
        Ok(out)
    }
}

const CANCEL_EVERY: usize = 4096;

fn packed_bytes(mut lengths: impl ExactSizeIterator<Item = usize>) -> Result<usize, WalkError> {
    let entries = lengths.len();
    let bytes = lengths
        .try_fold(0usize, usize::checked_add)
        .ok_or(WalkError::TooLarge)?;
    // Each folded path has one extra separator. Both arenas use 32-bit offsets.
    let limit = (u32::MAX as usize).min(isize::MAX as usize);
    if entries > isize::MAX as usize / size_of::<Entry>() {
        return Err(WalkError::TooLarge);
    }
    if bytes.checked_add(entries).is_none_or(|total| total > limit) {
        return Err(WalkError::TooLarge);
    }
    Ok(bytes)
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn untouched_before(meta: &Metadata, cutoff: SystemTime) -> bool {
    let before = |t: Option<SystemTime>| t.is_some_and(|t| t < cutoff);
    before(meta.modified().ok()) && before(status_changed(meta))
}

struct Walked {
    listing: Arc<Listing>,
    /// The slot's generation when the walk started.
    generation: u64,
    /// Initial rescans received before this walk or its last timestamp check started.
    verified: AtomicU64,
    started: SystemTime,
    /// Which of the [`Slot::outside`] files were there when it started, if all could be checked.
    outside: Option<Vec<bool>>,
}

#[derive(Default)]
struct Slot {
    listing: Mutex<Option<Arc<Walked>>>,
    generation: Arc<AtomicU64>,
    /// Initial rescans that named no change. A listing made before one needs a timestamp check.
    rescans: Arc<AtomicU64>,
    outside: Vec<PathBuf>,
    used: AtomicU64,
    /// Change only under the cache lock.
    leases: AtomicUsize,
    /// Each release that hides the watches invalidates earlier expiry timers.
    released: AtomicU64,
    /// [`watch_specs`] puts the tree last, after the watches for outside files.
    watches: Mutex<Vec<WatchSub>>,
}

impl Slot {
    /// Run on the CPU pool. The first rescan can require a stat per directory.
    fn fresh(&self) -> Option<Arc<Listing>> {
        let rescans = self.rescans.load(Ordering::SeqCst);
        let walked = self.current()?;
        let unchanged = walked.verified.load(Ordering::SeqCst) >= rescans || self.unchanged(&walked);
        self.finish_check(&walked, rescans, unchanged)
    }

    fn finish_check(&self, walked: &Walked, rescans: u64, unchanged: bool) -> Option<Arc<Listing>> {
        if !unchanged {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
        // A rescan during the check stays for the next lookup.
        walked.verified.fetch_max(rescans, Ordering::SeqCst);
        (unchanged && self.generation.load(Ordering::SeqCst) == walked.generation)
            .then(|| Arc::clone(&walked.listing))
    }

    fn current(&self) -> Option<Arc<Walked>> {
        let generation = self.generation.load(Ordering::SeqCst);
        self.listing
            .lock()
            .as_ref()
            .filter(|walked| walked.generation == generation)
            .cloned()
    }

    /// Entry changes update directory timestamps. Ignore files also matter when edited in place.
    fn unchanged(&self, walked: &Walked) -> bool {
        let Some(cutoff) = walked.started.checked_sub(STAMP_SLACK) else {
            return false;
        };
        let untouched = |meta: std::io::Result<Metadata>| meta.is_ok_and(|m| untouched_before(&m, cutoff));
        let listing = &walked.listing;
        let Some(present) = &walked.outside else {
            return false;
        };
        let outside = || {
            self.outside
                .iter()
                .zip(present)
                .all(|(path, &was)| match path.symlink_metadata() {
                    Ok(meta) => was && untouched_before(&meta, cutoff),
                    Err(err) => !was && err.kind() == std::io::ErrorKind::NotFound,
                })
        };
        let standard = listing.mode() == IgnoreMode::Standard;
        let tree = || {
            (0..listing.len())
                .filter(|&i| {
                    listing.kind(i) == EntryKind::Dir || (standard && IGNORE_FILES.contains(&listing.name(i)))
                })
                .all(|i| untouched(listing.root().join(listing.path(i)).symlink_metadata()))
        };
        untouched(std::fs::metadata(listing.root())) && outside() && tree()
    }

    fn outside_present(&self) -> Option<Vec<bool>> {
        self.outside
            .iter()
            .map(|path| match path.symlink_metadata() {
                Ok(_) => Some(true),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(false),
                Err(_) => None,
            })
            .collect()
    }

    /// Walks can finish out of order. A slow walk must never displace a newer generation.
    fn store(&self, walked: Walked) {
        let mut slot = self.listing.lock();
        if slot
            .as_ref()
            .is_none_or(|kept| kept.generation <= walked.generation)
        {
            *slot = Some(Arc::new(walked));
        }
    }

    fn entries(&self) -> usize {
        self.listing
            .lock()
            .as_ref()
            .map_or(0, |walked| walked.listing.len())
    }

    fn reload_ignore_files(&self) {
        if let Some(tree) = self.watches.lock().last() {
            tree.reload_ignore_files();
        }
    }

    fn show(&self, shown: bool) {
        for watch in self.watches.lock().iter() {
            watch.set_visible(shown);
        }
    }

    fn is_polled(&self) -> bool {
        self.watches.lock().iter().any(WatchSub::is_polled)
    }
}

type Key = (PathBuf, IgnoreMode);

type Slots = Mutex<HashMap<Key, Arc<Slot>>>;

fn take_unleased(slots: &mut HashMap<Key, Arc<Slot>>, key: &Key, slot: &Arc<Slot>) -> bool {
    let kept = slots.get(key).is_some_and(|kept| Arc::ptr_eq(kept, slot));
    if kept && slot.leases.load(Ordering::SeqCst) == 0 {
        slots.remove(key);
        return true;
    }
    false
}

pub type Timer = Arc<dyn Fn(Duration, Expire) + Send + Sync>;

/// Notifies a visible project that a watch requires checking or refreshing its listing.
pub type Rescan = Arc<dyn Fn(&Path, IgnoreMode) + Send + Sync>;

pub struct Expire {
    slots: Weak<Slots>,
    key: Key,
    slot: Weak<Slot>,
    released: u64,
}

impl Expire {
    /// Returns the number of entries dropped, or zero if the root was leased again.
    pub fn run(self) -> usize {
        let (Some(slots), Some(slot)) = (self.slots.upgrade(), self.slot.upgrade()) else {
            return 0;
        };
        // Hold the lock across both checks and removal. A new lease can restart the keep time.
        let mut kept = slots.lock();
        if slot.released.load(Ordering::SeqCst) != self.released
            || !take_unleased(&mut kept, &self.key, &slot)
        {
            return 0;
        }
        drop(kept);
        slot.entries()
    }
}

impl std::fmt::Debug for Expire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Expire")
            .field("root", &self.key.0)
            .finish_non_exhaustive()
    }
}

pub struct Lease {
    cache: Arc<ListingCache>,
    key: Key,
    slot: Arc<Slot>,
}

impl Lease {
    /// Whether this exact listing is current and needs no filesystem timestamp check.
    pub fn verified(&self, listing: &Arc<Listing>) -> bool {
        self.slot.current().is_some_and(|walked| {
            Arc::ptr_eq(&walked.listing, listing)
                && walked.verified.load(Ordering::SeqCst) >= self.slot.rescans.load(Ordering::SeqCst)
        })
    }

    pub fn holds(&self, root: &Path, mode: IgnoreMode) -> bool {
        self.key.0 == root && self.key.1 == mode
    }
}

impl std::fmt::Debug for Lease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lease")
            .field("root", &self.key.0)
            .finish_non_exhaustive()
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.cache.release(&self.key, &self.slot);
    }
}

pub struct ListingCache {
    hub: WatchHub,
    slots: Arc<Slots>,
    clock: AtomicU64,
    timer: Option<Timer>,
    rescan: Option<Rescan>,
    /// The keep time, in milliseconds.
    keep: AtomicU64,
}

impl std::fmt::Debug for ListingCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListingCache")
            .field("roots", &self.slots.lock().len())
            .finish_non_exhaustive()
    }
}

impl ListingCache {
    pub fn new(hub: WatchHub) -> ListingCache {
        ListingCache {
            hub,
            slots: Arc::new(Mutex::new(HashMap::new())),
            clock: AtomicU64::new(0),
            timer: None,
            rescan: None,
            keep: AtomicU64::new(millis(KEEP)),
        }
    }

    pub fn with_timer(hub: WatchHub, timer: Timer) -> ListingCache {
        ListingCache {
            timer: Some(timer),
            ..ListingCache::new(hub)
        }
    }

    pub fn on_rescan(&mut self, rescan: Rescan) {
        self.rescan = Some(rescan);
    }

    /// Sets the keep time for unleased roots, starting with the next release. Zero drops a root
    /// with its last lease. A nonzero duration schedules expiry only if the cache has a timer.
    pub fn set_keep(&self, keep: Duration) {
        self.keep.store(millis(keep), Ordering::SeqCst);
    }

    /// Walks on the calling thread. Lease the root first so its watches stay visible.
    pub fn get(
        &self,
        root: &Path,
        mode: IgnoreMode,
        budget: Option<&CpuBudget>,
        cancel: &CancelToken,
    ) -> Result<Arc<Listing>, WalkError> {
        self.get_or_walk(root, mode, || Listing::build(root, mode, budget, cancel))
    }

    /// A cache hit returns the listing without sending batches.
    /// A picker can join a background walk, so a busy CPU pool must not limit it to one thread.
    pub fn stream(
        &self,
        root: &Path,
        mode: IgnoreMode,
        cancel: &CancelToken,
        batch: &(dyn Fn(Listing) + Sync),
    ) -> Result<Arc<Listing>, WalkError> {
        self.get_or_walk(root, mode, || {
            let found = Mutex::new(DepthBuckets::default());
            let skipped = fd::search_with_threads(root, None, mode, fd::picker_threads(), cancel, &|hits| {
                // An oversized batch also fails the complete listing below.
                if let Ok(listing) = Listing::from_hits(root, mode, &hits) {
                    batch(listing);
                }
                found.lock().extend(hits);
            })?;
            let mut listing = Listing::from_hits(root, mode, &found.into_inner().into_vec())?;
            listing.skipped = skipped;
            Ok(listing)
        })
    }

    fn get_or_walk(
        &self,
        root: &Path,
        mode: IgnoreMode,
        walk: impl FnOnce() -> Result<Listing, WalkError>,
    ) -> Result<Arc<Listing>, WalkError> {
        let slot = self.slot(root, mode);
        if let Some(listing) = slot.fresh() {
            return Ok(listing);
        }
        // Read before the walk: a change during it leaves the new listing stale.
        let generation = slot.generation.load(Ordering::SeqCst);
        let rescans = slot.rescans.load(Ordering::SeqCst);
        let (started, outside) = (SystemTime::now(), slot.outside_present());
        let listing = Arc::new(walk()?);
        slot.store(Walked {
            listing: Arc::clone(&listing),
            generation,
            verified: AtomicU64::new(rescans),
            started,
            outside,
        });
        self.evict();
        Ok(listing)
    }

    /// Only leased roots are polled beyond the watch budget.
    pub fn lease(self: &Arc<Self>, root: &Path, mode: IgnoreMode) -> Lease {
        let mut slots = self.slots.lock();
        let slot = self.slot_in(&mut slots, root, mode);
        if slot.leases.fetch_add(1, Ordering::SeqCst) == 0 {
            slot.show(true);
        }
        drop(slots);
        self.evict();
        Lease {
            cache: Arc::clone(self),
            key: (root.to_path_buf(), mode),
            slot,
        }
    }

    pub fn is_leased(&self, root: &Path, mode: IgnoreMode) -> bool {
        self.slots
            .lock()
            .get(&(root.to_path_buf(), mode))
            .is_some_and(|slot| slot.leases.load(Ordering::SeqCst) > 0)
    }

    /// Showing a polled tree again forces a rescan, so there's no benefit to keeping it.
    fn release(&self, key: &Key, slot: &Arc<Slot>) {
        let mut slots = self.slots.lock();
        if slot.leases.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }
        let keep = Duration::from_millis(self.keep.load(Ordering::SeqCst));
        if keep.is_zero() || slot.current().is_none() || slot.is_polled() {
            if slots.get(key).is_some_and(|kept| Arc::ptr_eq(kept, slot)) {
                slots.remove(key);
            }
            return;
        }
        slot.show(false);
        let released = slot.released.fetch_add(1, Ordering::SeqCst) + 1;
        drop(slots);
        self.evict();
        if let Some(timer) = &self.timer {
            let expire = Expire {
                slots: Arc::downgrade(&self.slots),
                key: key.clone(),
                slot: Arc::downgrade(slot),
                released,
            };
            timer(keep, expire);
        }
    }

    pub fn cached(&self, root: &Path, mode: IgnoreMode) -> Option<Arc<Listing>> {
        let slot = self.slots.lock().get(&(root.to_path_buf(), mode)).cloned()?;
        slot.used.store(self.tick(), Ordering::SeqCst);
        slot.fresh()
    }

    pub fn invalidate(&self, root: &Path) {
        let mut slots = self.slots.lock();
        for ((r, _), slot) in slots.iter() {
            if r == root {
                slot.generation.fetch_add(1, Ordering::SeqCst);
            }
        }
        slots.retain(|(r, _), slot| r != root || slot.leases.load(Ordering::SeqCst) > 0);
    }

    pub fn roots(&self) -> Vec<(PathBuf, IgnoreMode)> {
        self.slots.lock().keys().cloned().collect()
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::SeqCst)
    }

    fn slot(&self, root: &Path, mode: IgnoreMode) -> Arc<Slot> {
        let slot = self.slot_in(&mut self.slots.lock(), root, mode);
        self.evict();
        slot
    }

    fn slot_in(&self, slots: &mut HashMap<Key, Arc<Slot>>, root: &Path, mode: IgnoreMode) -> Arc<Slot> {
        let used = self.tick();
        let key = (root.to_path_buf(), mode);
        if let Some(slot) = slots.get(&key) {
            slot.used.store(used, Ordering::SeqCst);
            return Arc::clone(slot);
        }
        let outside = outside_files(root, mode);
        let slot = Arc::new(Slot {
            used: AtomicU64::new(used),
            outside: outside
                .iter()
                .flat_map(|(dir, names)| names.iter().map(|name| dir.join(name)))
                .collect(),
            ..Slot::default()
        });
        let watches = watch_specs(root, mode, outside)
            .into_iter()
            .map(|spec| {
                let outside = spec.depth == Depth::Dir;
                let (generation, rescans) = (Arc::clone(&slot.generation), Arc::clone(&slot.rescans));
                let (slots, mine, key) = (Arc::downgrade(&self.slots), Arc::downgrade(&slot), key.clone());
                let first = AtomicBool::new(true);
                let rescan = self.rescan.clone();
                let watch = self.hub.subscribe(
                    spec,
                    Arc::new(move |batch: FsBatch| {
                        if first.swap(false, Ordering::SeqCst) && batch.rescan && batch.changes.is_empty() {
                            rescans.fetch_add(1, Ordering::SeqCst);
                            if let Some(rescan) = &rescan {
                                rescan(&key.0, key.1);
                            }
                            return;
                        }
                        generation.fetch_add(1, Ordering::SeqCst);
                        // Taking the cache lock also waits for the tree subscription to be installed.
                        // An unleased listing goes with its watches, so it needs no reload.
                        if let (Some(slots), Some(slot)) = (slots.upgrade(), mine.upgrade()) {
                            let removed = take_unleased(&mut slots.lock(), &key, &slot);
                            if outside && !removed {
                                slot.reload_ignore_files();
                            }
                        }
                        if let Some(rescan) = &rescan {
                            rescan(&key.0, key.1);
                        }
                    }),
                );
                watch.set_visible(false);
                watch
            })
            .collect();
        *slot.watches.lock() = watches;
        slots.insert(key, Arc::clone(&slot));
        slot
    }

    /// Leased roots and the last remaining root can exceed the budget.
    fn evict(&self) {
        let mut slots = self.slots.lock();
        loop {
            let entries: usize = slots.values().map(|s| s.entries()).sum();
            if slots.len() <= 1 || (slots.len() <= MAX_ROOTS && entries <= MAX_ENTRIES) {
                return;
            }
            let oldest = slots
                .iter()
                .filter(|(_, s)| s.leases.load(Ordering::SeqCst) == 0)
                .min_by_key(|(_, s)| s.used.load(Ordering::SeqCst))
                .map(|(key, _)| key.clone());
            let Some(key) = oldest else { return };
            slots.remove(&key);
        }
    }
}

fn outside_files(root: &Path, mode: IgnoreMode) -> Vec<(PathBuf, Vec<String>)> {
    if mode != IgnoreMode::Standard {
        return Vec::new();
    }
    let ignore_files: Vec<String> = IGNORE_FILES.iter().map(|s| (*s).to_owned()).collect();
    let mut files: Vec<_> = root
        .ancestors()
        .skip(1)
        .map(|parent| (parent.to_path_buf(), ignore_files.clone()))
        .collect();
    if let Some(repo) = root.ancestors().find(|a| a.join(".git").is_dir()) {
        files.push((repo.join(".git/info"), vec!["exclude".to_owned()]));
    }
    if let Some(global) = ignore::gitignore::gitconfig_excludes_path()
        && let (Some(dir), Some(name)) = (global.parent(), global.file_name())
    {
        files.push((dir.to_path_buf(), vec![name.to_string_lossy().into_owned()]));
    }
    files
}

/// Watch [`outside_files`] before the tree so a change there is either read by the walk or reported.
fn watch_specs(root: &Path, mode: IgnoreMode, outside: Vec<(PathBuf, Vec<String>)>) -> Vec<WatchSpec> {
    let spec = |root: PathBuf, depth: Depth, names: Option<Vec<String>>| WatchSpec {
        root,
        depth,
        filter: names.map(|names| {
            Arc::new(move |path: &Path| {
                path.file_name()
                    .is_some_and(|n| names.iter().any(|x| n == x.as_str()))
            }) as ned_platform::watch::PathFilter
        }),
        debounce: DEBOUNCE,
        max_latency: MAX_LATENCY,
    };
    let tree = Depth::Tree {
        ignore: match mode {
            IgnoreMode::Standard => IgnoreFiles::StandardAnd(FD_IGNORE),
            IgnoreMode::None => IgnoreFiles::None,
        },
        exclude_git_dir: true,
    };
    outside
        .into_iter()
        .map(|(dir, names)| spec(dir, Depth::Dir, Some(names)))
        .chain(std::iter::once(spec(root.to_path_buf(), tree, None)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::walk::KindFilter;
    use ned_platform::test_tools::{Scratch, mode, set_mode};

    #[test]
    fn a_path_past_the_packed_limit_is_rejected_whole() {
        let limit = (u32::MAX as usize).min(isize::MAX as usize);
        let last = limit - 1;
        assert_eq!(packed_bytes([last].into_iter()), Ok(last));
        assert_eq!(packed_bytes([last, 1].into_iter()), Err(WalkError::TooLarge));
        assert_eq!(
            packed_bytes([last, "é".len()].into_iter()),
            Err(WalkError::TooLarge)
        );
    }

    #[test]
    fn a_subtree_read_error_keeps_the_readable_listing_cached() {
        let root = Scratch::new("partial-listing").unwrap();
        let hidden = root.join("private");
        std::fs::create_dir(&hidden).unwrap();
        std::fs::write(hidden.join("later"), "").unwrap();
        std::fs::write(root.join("public"), "").unwrap();
        let Some(original) = mode(&hidden).unwrap() else {
            return;
        };
        set_mode(&hidden, 0).unwrap();
        let cache = ListingCache::new(WatchHub::inert());
        let saw_public = AtomicBool::new(false);
        let result = cache.stream(&root, IgnoreMode::None, &CancelToken::never(), &|batch| {
            if (0..batch.len()).any(|i| batch.path(i) == "public") {
                saw_public.store(true, Ordering::Relaxed);
            }
        });
        let again = cache.get(&root, IgnoreMode::None, None, &CancelToken::never());
        let denied = std::fs::read_dir(&hidden).is_err();
        set_mode(&hidden, original).unwrap();
        if !denied {
            return;
        }
        assert!(saw_public.load(Ordering::Relaxed));
        let listing = result.unwrap();
        assert_eq!(listing.files(), 1);
        assert_eq!(
            listing.skipped(),
            &Skipped {
                count: 1,
                first: Some(hidden.to_path_buf()),
            },
            "the listing says which folder it could not read"
        );
        assert!(Arc::ptr_eq(&listing, &again.unwrap()));
    }

    #[test]
    fn pruning_does_not_need_a_parent_in_the_same_batch() {
        let child = FdHit {
            path: "a/hit/b/hit".into(),
            depth: 4,
            kind: EntryKind::File,
        };
        let parent = FdHit {
            path: "a/hit".into(),
            depth: 2,
            kind: EntryKind::Dir,
        };
        let hits = [child, parent];
        let filter = |batch: &[FdHit], kinds| {
            let listing = Listing::from_hits(Path::new("."), IgnoreMode::None, batch).unwrap();
            let query = FdQuery::new(&["hit"], kinds, true).unwrap();
            listing.filter(&query, &CancelToken::never()).unwrap()
        };
        assert_eq!(filter(&hits, KindFilter::ALL), [1]);
        assert!(filter(&hits[..1], KindFilter::ALL).is_empty());
        assert_eq!(filter(&hits, KindFilter::FILES), [0]);
    }

    #[test]
    fn a_watch_change_during_verification_overrides_old_timestamps() {
        let root = Scratch::new("changed-during-stat").unwrap();
        let slot = Slot::default();
        slot.store(Walked {
            listing: Arc::new(Listing::from_hits(&root, IgnoreMode::None, &[]).unwrap()),
            generation: 0,
            verified: AtomicU64::default(),
            started: SystemTime::now() + STAMP_SLACK + Duration::from_secs(10),
            outside: Some(vec![]),
        });
        slot.rescans.store(1, Ordering::SeqCst);
        let walked = slot.current().unwrap();
        let unchanged = slot.unchanged(&walked);
        assert!(unchanged);
        slot.generation.fetch_add(1, Ordering::SeqCst);
        assert!(slot.finish_check(&walked, 1, unchanged).is_none());
    }

    #[test]
    fn a_rescan_during_an_older_check_stays_unverified() {
        let root = Scratch::new("rescan-during-check").unwrap();
        let slot = Slot::default();
        slot.store(Walked {
            listing: Arc::new(Listing::from_hits(&root, IgnoreMode::None, &[]).unwrap()),
            generation: 0,
            verified: AtomicU64::default(),
            started: SystemTime::now() + STAMP_SLACK + Duration::from_secs(10),
            outside: Some(vec![]),
        });
        slot.rescans.store(1, Ordering::SeqCst);
        let walked = slot.current().unwrap();
        let verified = || walked.verified.load(Ordering::SeqCst) >= slot.rescans.load(Ordering::SeqCst);
        // A second watch reports its first rescan between two checks of the first watch's rescan.
        assert!(slot.finish_check(&walked, 1, true).is_some());
        assert!(verified());
        slot.rescans.fetch_add(1, Ordering::SeqCst);
        assert!(slot.finish_check(&walked, 1, true).is_some());
        assert!(!verified(), "the second rescan was never checked");
        assert!(slot.finish_check(&walked, 2, true).is_some());
        assert!(verified());
    }

    #[test]
    fn unknown_outside_metadata_cannot_confirm_absence() {
        let root = Scratch::new("outside-metadata").unwrap();
        let slot = Slot {
            outside: vec![root.join("bad\0.ignore")],
            ..Slot::default()
        };
        let mut walked = Walked {
            listing: Arc::new(Listing::from_hits(&root, IgnoreMode::Standard, &[]).unwrap()),
            generation: 0,
            verified: AtomicU64::default(),
            started: SystemTime::now() + STAMP_SLACK + Duration::from_secs(10),
            outside: slot.outside_present(),
        };
        assert!(!slot.unchanged(&walked));
        walked.outside = Some(vec![false]);
        assert!(!slot.unchanged(&walked));
    }
}
