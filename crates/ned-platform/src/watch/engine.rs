// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The hub shares OS watches by directory identity. A replacement at the same path
//! needs a fresh watch and a rescan. Watch before listing so no change falls in the gap.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::future::Future;
use std::hash::Hash;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Waker};
use std::time::{Duration, Instant};

use ned_base::{Clock, trace};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use super::debounce::Pending;
use super::poll::{Listing, POLL_INTERVAL};
use super::sub::{ChangeKind, Depth, FsBatch, FsChange, FsSink, SubFlags, WatchSpec};
use super::tree::{self, Rules};
use crate::fs::local::{CreationId, directory_id};

/// Leave room under the per-user kernel limit for other programs.
pub const DEFAULT_MAX_WATCHES: usize = 131_072;

/// A rename can span reads. Wait this long before treating it as a move out.
pub(super) const MOVE_WAIT: Duration = Duration::from_millis(10);

/// A burst of reports can span several subscriptions' debounce periods.
const OVERFLOW_QUIET: Duration = Duration::from_secs(1);

const MAX_RETIRED: usize = 64;

/// Give commands and OS events a turn between batches of directory reads or watch attempts.
const POLL_BATCH: usize = 16;

fn starts_burst(last: &mut Option<Instant>, now: Instant) -> bool {
    last.replace(now)
        .is_none_or(|at| now.duration_since(at) >= OVERFLOW_QUIET)
}

pub(super) enum Command {
    Subscribe {
        id: u64,
        spec: WatchSpec,
        sink: FsSink,
        flags: Arc<SubFlags>,
    },
    Unsubscribe(u64),
    Visibility(u64),
    /// A file watch saw a modification the tree's ignore rules may have skipped.
    FileModified(u64, PathBuf),
    ReloadIgnoreFiles(u64),
    Inject(FsBatch),
    /// Acknowledge only after releasing native handles. Skip polls until `Resume`.
    Pause(u64, PathBuf, tokio::sync::oneshot::Sender<()>),
    Resume(u64),
    Budget(usize),
    Flush,
}

#[derive(Debug)]
#[cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        reason = "each backend reports some of these: FSEvents and ReadDirectoryChangesExW by path"
    )
)]
pub(super) enum AddError {
    NoRoom,
    Missing,
    Other(io::Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        reason = "each backend reports some of these: FSEvents and ReadDirectoryChangesExW by path"
    )
)]
pub(super) enum EntryChange {
    Created,
    Removed,
    Modified,
    Metadata,
    MovedFrom,
    MovedTo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        reason = "each backend reports some of these: FSEvents and ReadDirectoryChangesExW by path"
    )
)]
pub(super) enum RawEvent<K> {
    Entry {
        key: K,
        name: OsString,
        change: EntryChange,
        is_dir: bool,
        cookie: u32,
    },
    /// Recursive backends report descendants here. The root itself uses directory events.
    #[cfg_attr(
        all(target_os = "linux", not(test)),
        expect(dead_code, reason = "inotify watches each directory and names entries")
    )]
    Path {
        key: K,
        rel: PathBuf,
        change: EntryChange,
        is_dir: bool,
        /// Backends without cookies must assign one to each rename pair.
        cookie: u32,
    },
    Gone {
        key: K,
    },
    MovedSelf {
        key: K,
    },
    OwnMetadata {
        key: K,
    },
    Dropped {
        key: K,
    },
    /// Part of a recursive watch needs rechecking. An empty path names the stream's root.
    #[cfg_attr(
        all(target_os = "linux", not(test)),
        expect(dead_code, reason = "inotify does not say which directories lost events")
    )]
    Rescan {
        key: K,
        rel: PathBuf,
    },
    Overflow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Shape {
    PerDir,
    RecursiveRoot,
}

pub(super) trait Watcher {
    type Key: Copy + Eq + Hash + fmt::Debug;

    fn shape(&self) -> Shape {
        Shape::PerDir
    }

    /// A per-directory watch must return the same key for aliases of one directory.
    /// Follow a symlink at `dir` only when `follow` is set.
    fn add(&self, dir: &Path, follow: bool) -> Result<Self::Key, AddError>;

    /// Tolerate a watch the OS already dropped.
    fn remove(&self, key: Self::Key);

    /// Bound removals between drains because inotify queues an event for each one.
    fn removals_between_reads(&self) -> usize {
        usize::MAX
    }

    /// Appends the events queued so far to `out`, without waiting.
    fn drain(&self, _out: &mut Vec<RawEvent<Self::Key>>) {}

    /// Make buffered events available to `drain` despite FSEvents latency.
    fn flush(&self) {}
}

pub(super) trait EventSource {
    type Key;

    /// Cancellation must leave all events already read in `out`.
    fn next(&mut self, out: &mut Vec<RawEvent<Self::Key>>) -> impl Future<Output = io::Result<()>>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WatchStats {
    pub subscriptions: usize,
    /// Watch keys in use. A recursive watch counts once for the tree it covers.
    pub watched: usize,
    /// Includes missing roots and shallow probes, even without a directory listing.
    pub polled: usize,
    /// Includes requests to rescan a subtree.
    pub overflows: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    Working,
    Waiting(Option<Instant>),
}

pub(super) struct LiveState {
    pub(super) subscriptions: AtomicUsize,
    pub(super) commands: AtomicUsize,
    turn: Mutex<Turn>,
    clock: Arc<dyn Clock>,
    stats: Mutex<WatchStats>,
}

impl fmt::Debug for LiveState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveState")
            .field("subscriptions", &self.subscriptions)
            .field("commands", &self.commands)
            .field("turn", &*self.turn.lock())
            .finish_non_exhaustive()
    }
}

impl LiveState {
    pub(super) fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            subscriptions: AtomicUsize::new(0),
            commands: AtomicUsize::new(0),
            turn: Mutex::new(Turn::Waiting(None)),
            clock,
            stats: Mutex::new(WatchStats::default()),
        }
    }

    /// Future batches count as idle so the harness can advance its manual clock.
    /// Events still queued in the kernel are invisible here.
    pub(super) fn is_idle(&self) -> bool {
        if self.commands.load(Ordering::SeqCst) != 0 {
            return false;
        }
        let turn = *self.turn.lock();
        match turn {
            Turn::Working => false,
            Turn::Waiting(next) => next.is_none_or(|at| at > self.clock.now()),
        }
    }

    pub(super) fn stats(&self) -> WatchStats {
        WatchStats {
            subscriptions: self.subscriptions.load(Ordering::SeqCst),
            ..*self.stats.lock()
        }
    }
}

/// `events` runs inside the thread's runtime so inotify can register with its reactor.
pub(super) fn run<W, E>(
    watcher: W,
    events: impl FnOnce() -> io::Result<E>,
    clock: Arc<dyn Clock>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    live: Arc<LiveState>,
) where
    W: Watcher,
    E: EventSource<Key = W::Key>,
{
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(target: "ned_platform", "the watch hub cannot start its runtime: {err}");
            return;
        }
    };
    runtime.block_on(async move {
        let mut hub = Hub::new(watcher, clock, live);
        let mut events = match events() {
            Ok(events) => Some(events),
            Err(err) => {
                tracing::error!(target: "ned_platform", "the watch hub cannot read events and polls instead: {err}");
                hub.reader_failed();
                None
            }
        };
        let mut raw = Vec::new();
        loop {
            if hub.poll_work.is_some() {
                if commands.is_closed() {
                    break;
                }
                hub.continue_poll(&mut commands);
                continue;
            }
            let stashed = std::mem::take(&mut hub.watches.stash);
            if !stashed.is_empty() {
                hub.begin();
                hub.os_events(stashed);
                hub.finish_turn();
                continue;
            }
            let next = hub.next_deadline();
            let mut alarm = pin!(deadline(&*hub.clock, hub.next_due(), hub.next_poll));
            // Armed before the turn ends: once the hub looks idle, a manual clock knows its deadline.
            if alarm.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_ready() {
                hub.begin();
                hub.finish_turn();
                continue;
            }
            hub.rest(next);
            let read = async {
                match events.as_mut() {
                    Some(events) => events.next(&mut raw).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                command = commands.recv() => {
                    let Some(command) = command else { break };
                    hub.begin();
                    hub.command(command);
                    hub.drain_commands(&mut commands);
                }
                read = read => {
                    hub.begin();
                    hub.os_events(std::mem::take(&mut raw));
                    if let Err(err) = read {
                        // A read error permanently disables native watches for this hub.
                        tracing::error!(target: "ned_platform", "the watch hub cannot read events and polls instead: {err}");
                        events = None;
                        hub.reader_failed();
                    }
                }
                () = alarm => hub.begin(),
            }
            hub.finish_turn();
        }
    });
}

fn deadline(
    clock: &dyn Clock,
    due: Option<Instant>,
    poll: Option<Instant>,
) -> impl Future<Output = ()> + use<> {
    let due = due.map(|at| clock.sleep_until(at));
    let poll = poll.map(|at| clock.sleep_until_recurring(at));
    async move {
        let due = async {
            match due {
                Some(sleep) => sleep.await,
                None => std::future::pending().await,
            }
        };
        let poll = async {
            match poll {
                Some(sleep) => sleep.await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = due => {}
            () = poll => {}
        }
    }
}

#[derive(Debug)]
struct Dir<K> {
    identity: Option<CreationId>,
    users: Vec<u64>,
    how: How<K>,
    follow: bool,
}

#[derive(Debug)]
enum How<K> {
    Watched(K),
    Covered(K),
    Polled(Option<Listing>),
}

struct Retired<K> {
    key: K,
    root: PathBuf,
    physical: Option<PathBuf>,
}

impl<K: Copy> RawEvent<K> {
    fn key(&self) -> Option<K> {
        match self {
            RawEvent::Entry { key, .. }
            | RawEvent::Path { key, .. }
            | RawEvent::Gone { key }
            | RawEvent::MovedSelf { key }
            | RawEvent::OwnMetadata { key }
            | RawEvent::Dropped { key }
            | RawEvent::Rescan { key, .. } => Some(*key),
            RawEvent::Overflow => None,
        }
    }
}

impl<K> Dir<K> {
    /// A known directory can lose read access before its first poll.
    fn waiting_for_directory(&self) -> bool {
        self.identity.is_none() && matches!(self.how, How::Polled(None))
    }

    /// A temporary failure to read metadata says nothing about a move.
    fn displaced(&self, observed: io::Result<Option<CreationId>>) -> io::Result<bool> {
        match observed {
            Ok(identity) => Ok(self.changed(identity)),
            Err(err) if tree::missing(&err) => Ok(!self.waiting_for_directory()),
            Err(err) => Err(err),
        }
    }

    fn changed(&self, current: Option<CreationId>) -> bool {
        self.identity != current || self.waiting_for_directory()
    }

    fn lists_entries(&self) -> bool {
        matches!(self.how, How::Polled(Some(_)))
    }
}

#[derive(Debug)]
struct Move<K> {
    /// inotify cookies span directories. Recursive backends number moves within each watch.
    cookie: (Option<K>, u32),
    from: PathBuf,
    parent: PathBuf,
    is_dir: bool,
}

struct Sub {
    spec: WatchSpec,
    sink: FsSink,
    flags: Arc<SubFlags>,
    shown: bool,
    rules: Rules,
    dirs: BTreeSet<PathBuf>,
    root_missing: bool,
    pending: Pending,
}

impl Sub {
    fn dropped(&self) -> bool {
        self.flags.dropped.load(Ordering::SeqCst)
    }

    /// A rename can cross a tree boundary. Check each end against its own parent.
    fn reads_ignore_file(&self, path: &Path) -> bool {
        path.file_name().is_some_and(|name| self.rules.reads(name))
            && path.parent().is_some_and(|dir| self.dirs.contains(dir))
    }

    /// A new directory may have no users watching it yet.
    fn request_scan(&mut self, path: &Path, physical: &Path, now: Instant) -> bool {
        if self.spec.depth == Depth::Shallow {
            // Probes keep the canonical root and only check selected names.
            let Some(root) = self.dirs.first() else {
                return false;
            };
            let direct = physical.parent() == Some(root)
                && self.spec.filter.as_ref().is_none_or(|accept| accept(physical));
            if !direct && !root.starts_with(physical) {
                return false;
            }
            self.pending.scan(root, now);
            return true;
        }
        // An ignore file decides what its whole directory takes in.
        let path = match (path.parent(), path.file_name()) {
            (Some(dir), Some(name)) if self.rules.reads(name) => dir,
            _ => path,
        };
        let root = &self.spec.root;
        if root.starts_with(path) {
            self.pending.scan(root, now);
            return true;
        }
        if !path.starts_with(root) {
            return false;
        }
        let affected = match self.spec.depth {
            Depth::Tree { .. } => path
                .ancestors()
                .take_while(|dir| *dir != root)
                .all(|dir| self.rules.takes_dir(root, dir)),
            Depth::Listing => {
                self.spec.covers(path)
                    || path
                        .parent()
                        .is_some_and(|dir| dir.parent() == Some(root) && self.spec.covers(dir))
            }
            _ => self.spec.covers(path),
        };
        if affected {
            self.pending.scan(path, now);
        }
        affected
    }

    fn concerns(&mut self, change: &FsChange, is_dir: bool) -> bool {
        let sees = |path: &Path, rules: &mut Rules| {
            self.spec.covers(path) && !rules.ignores(&self.spec.root, path, is_dir)
        };
        sees(&change.path, &mut self.rules)
            || matches!(&change.kind, ChangeKind::Renamed { from } if sees(from, &mut self.rules))
    }

    fn due(&self) -> Option<Instant> {
        self.pending.due(self.spec.debounce, self.spec.max_latency)
    }
}

struct Watches<W: Watcher> {
    watcher: W,
    /// Subtree scans rely on descendants sorting together just after their parent.
    dirs: BTreeMap<PathBuf, Dir<W::Key>>,
    /// Replacements found while a walk holds one subscription or a promotion holds a new key.
    replaced: BTreeSet<PathBuf>,
    retry: BTreeSet<PathBuf>,
    /// Several paths can alias one watched directory.
    keys: HashMap<W::Key, Vec<PathBuf>>,
    /// Recursive roots whose physical spelling differs from the subscribed name.
    physical: HashMap<W::Key, PathBuf>,
    /// A stopped watch can still have a loss report queued.
    retired: VecDeque<Retired<W::Key>>,
    polled: BTreeSet<PathBuf>,
    polled_changed: bool,
    paused: HashMap<u64, PathBuf>,
    budget: usize,
    kernel_full: bool,
    removed: usize,
    /// Events read while watches were stopped, to be handled before any read after them.
    stash: Vec<RawEvent<W::Key>>,
}

impl<W: Watcher> Watches<W> {
    fn new(watcher: W) -> Self {
        Self {
            watcher,
            dirs: BTreeMap::new(),
            replaced: BTreeSet::new(),
            retry: BTreeSet::new(),
            keys: HashMap::new(),
            physical: HashMap::new(),
            retired: VecDeque::new(),
            polled: BTreeSet::new(),
            polled_changed: false,
            paused: HashMap::new(),
            budget: DEFAULT_MAX_WATCHES,
            kernel_full: false,
            removed: 0,
            stash: Vec::new(),
        }
    }

    /// Keep watches below unreadable directories until the next poll.
    fn walk(
        &mut self,
        id: u64,
        sub: &mut Sub,
        start: &Path,
        created: Option<Instant>,
    ) -> io::Result<tree::Walk> {
        let root = &sub.spec.root;
        let mut found = |path: PathBuf| {
            if let Some(now) = created
                && sub.spec.covers(&path)
            {
                sub.pending.push(
                    FsChange {
                        path,
                        kind: ChangeKind::Created,
                    },
                    now,
                );
            }
        };
        let walk = tree::walk(
            root,
            start,
            &mut sub.rules,
            &sub.flags.dropped,
            created.is_some().then_some(&mut found as &mut dyn FnMut(PathBuf)),
            |dir, identity| self.acquire(dir, id, dir == root, identity),
        )?;
        for dir in &walk.unreadable {
            if !matches!(self.dirs[dir].how, How::Polled(None)) {
                self.retry.insert(dir.clone());
            }
        }
        Ok(walk)
    }

    fn acquire(&mut self, dir: &Path, id: u64, follow: bool, observed: io::Result<Option<CreationId>>) {
        if let Some(entry) = self.dirs.get_mut(dir) {
            if matches!(entry.displaced(observed), Ok(true)) {
                self.replaced.insert(dir.to_owned());
            }
            if !entry.users.contains(&id) {
                entry.follow |= follow;
                entry.users.push(id);
                self.polled_changed |= matches!(entry.how, How::Polled(_));
            }
            return;
        }
        let (identity, how) = match observed {
            Ok(identity) => (identity, self.track(dir, follow)),
            Err(_) => (None, How::Polled(None)),
        };
        if matches!(how, How::Polled(_)) {
            self.polled.insert(dir.to_path_buf());
            self.polled_changed = true;
        }
        self.dirs.insert(
            dir.to_path_buf(),
            Dir {
                identity,
                users: vec![id],
                how,
                follow,
            },
        );
    }

    fn release(&mut self, dir: &Path, id: u64) {
        let Some(entry) = self.dirs.get_mut(dir) else {
            return;
        };
        entry.users.retain(|user| *user != id);
        self.polled_changed |= matches!(entry.how, How::Polled(_));
        if !entry.users.is_empty() {
            return;
        }
        self.retry.remove(dir);
        match self.dirs.remove(dir).map(|entry| entry.how) {
            Some(How::Watched(key)) => {
                self.uncover(dir, key);
                self.unwatch(key, dir);
            }
            Some(How::Polled(_)) => {
                self.polled.remove(dir);
            }
            Some(How::Covered(_)) | None => {}
        }
    }

    fn recursive(&self) -> bool {
        self.watcher.shape() == Shape::RecursiveRoot
    }

    fn probes(&self, sub: &Sub) -> bool {
        sub.spec.depth == Depth::Shallow && self.recursive()
    }

    /// Recursive watches don't cover paths reached through a symlink.
    fn cover(&self, dir: &Path, follow: bool) -> Option<W::Key> {
        // Below a subscription root the identity check already rejects a link at `dir`.
        for above in dir.ancestors().skip(usize::from(!follow)) {
            if above != dir
                && let Some(key) = self.reporter(above)
            {
                return Some(key);
            }
            if !fs::symlink_metadata(above).is_ok_and(|meta| meta.is_dir()) {
                return None;
            }
        }
        None
    }

    fn reporter(&self, dir: &Path) -> Option<W::Key> {
        match self.dirs.get(dir)?.how {
            How::Watched(key) | How::Covered(key) => Some(key),
            How::Polled(_) => None,
        }
    }

    /// Replace coverage before stopping `key`, shallowest first so one watch can cover the rest.
    fn uncover(&mut self, root: &Path, key: W::Key) -> Vec<PathBuf> {
        if !self.recursive() {
            return Vec::new();
        }
        let covered: Vec<PathBuf> = self
            .dirs
            .range::<Path, _>((Bound::Excluded(root), Bound::Unbounded))
            .take_while(|(dir, _)| dir.starts_with(root))
            .filter(|(_, dir)| matches!(dir.how, How::Covered(by) if by == key))
            .map(|(dir, _)| dir.clone())
            .collect();
        for dir in &covered {
            self.retrack(dir);
        }
        covered
    }

    fn retrack(&mut self, path: &Path) {
        if self.displaced(path) {
            self.replaced.insert(path.to_owned());
        }
        let how = self.track(path, self.dirs[path].follow);
        if matches!(how, How::Polled(_)) {
            self.polled.insert(path.to_owned());
            self.polled_changed = true;
        } else {
            self.polled_changed |= self.polled.remove(path);
        }
        if let Some(entry) = self.dirs.get_mut(path) {
            entry.how = how;
        }
    }

    fn track(&mut self, dir: &Path, follow: bool) -> How<W::Key> {
        if self.recursive()
            && let Some(key) = self.cover(dir, follow)
        {
            return How::Covered(key);
        }
        if self.keys.len() < self.budget && !self.is_paused(dir) {
            match self.watcher.add(dir, follow) {
                Ok(key) => {
                    self.record_watch(key, dir);
                    return How::Watched(key);
                }
                Err(AddError::Missing) => return How::Polled(None),
                Err(AddError::NoRoom) => self.warn_kernel_full(),
                Err(AddError::Other(err)) => {
                    tracing::debug!(target: "ned_platform", "{} is polled: {err}", dir.display());
                }
            }
        }
        How::Polled(Listing::read(dir).ok())
    }

    fn record_watch(&mut self, key: W::Key, dir: &Path) {
        if self.recursive()
            && let Ok(real) = crate::path::canonical(dir)
            && real != dir
        {
            self.physical.insert(key, real);
        }
        self.keys.entry(key).or_default().push(dir.to_path_buf());
    }

    fn unwatch(&mut self, key: W::Key, dir: &Path) {
        let Some(paths) = self.keys.get_mut(&key) else {
            return;
        };
        paths.retain(|path| path != dir);
        if paths.is_empty() {
            self.keys.remove(&key);
            let physical = self.physical.remove(&key);
            if self.recursive() {
                self.retired.truncate(MAX_RETIRED - 1);
                self.retired.push_front(Retired {
                    key,
                    root: dir.to_path_buf(),
                    physical,
                });
            }
            self.watcher.remove(key);
            // Each stopped inotify watch queues an event. Releasing a big tree at once could
            // overflow the queue and make every subscription rescan.
            self.removed += 1;
            if self.removed >= self.watcher.removals_between_reads() {
                self.removed = 0;
                self.watcher.drain(&mut self.stash);
            }
        }
    }

    fn warn_kernel_full(&mut self) {
        if !self.kernel_full {
            self.kernel_full = true;
            tracing::warn!(
                target: "ned_platform",
                "the kernel's limit of file watches is reached (fs.inotify.max_user_watches); \
                 directories past it are polled every {} s while shown",
                POLL_INTERVAL.as_secs()
            );
        }
    }

    fn is_paused(&self, path: &Path) -> bool {
        self.paused
            .values()
            .any(|root| crate::path::below(path, root).is_some())
    }

    fn pause_tree(&mut self, id: u64, root: PathBuf) {
        // Only native handles opened inside the tree can block its deletion.
        let roots: Vec<_> = self
            .keys
            .values()
            .flatten()
            .filter(|path| crate::path::below(path, &root).is_some())
            .cloned()
            .collect();
        self.paused.insert(id, root);
        for path in roots {
            self.poll_instead(&path);
        }
    }

    fn poll_instead(&mut self, path: &Path) -> Vec<PathBuf> {
        let Some(entry) = self.dirs.get(path) else {
            return Vec::new();
        };
        let How::Watched(key) = entry.how else {
            return Vec::new();
        };
        if self.displaced(path) {
            self.replaced.insert(path.to_owned());
        }
        if let Some(entry) = self.dirs.get_mut(path) {
            entry.how = How::Polled(Listing::read(path).ok());
        }
        self.polled.insert(path.to_owned());
        self.polled_changed = true;
        let covered = self.uncover(path, key);
        self.unwatch(key, path);
        covered
    }

    /// Shed the deepest watches first because shallow ones cover more.
    fn fit_budget(&mut self) -> Vec<PathBuf> {
        if self.keys.len() <= self.budget {
            return Vec::new();
        }
        let mut watched: Vec<PathBuf> = self
            .dirs
            .iter()
            .filter(|(_, dir)| matches!(dir.how, How::Watched(_)))
            .map(|(path, _)| path.clone())
            .collect();
        watched.sort_by_key(|path| Reverse(path.components().count()));
        let mut changed = Vec::new();
        for path in watched {
            if self.keys.len() <= self.budget {
                break;
            }
            let covered = self.poll_instead(&path);
            changed.push(path);
            changed.extend(covered);
        }
        changed
    }

    /// A direct watch can skip a level between it and a separate subscription below it.
    fn displaced(&mut self, path: &Path) -> bool {
        let subtree = self
            .dirs
            .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
            .take_while(|(dir, _)| dir.starts_with(path));
        for (dir, entry) in subtree {
            match entry.displaced(directory_id(dir, entry.follow)) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => {
                    self.retry.insert(dir.clone());
                }
            }
            if dir == path {
                break;
            }
        }
        false
    }

    fn is_watched(&self, dir: &Path) -> bool {
        self.reporter(dir).is_some()
    }

    fn users(&self, dir: &Path) -> Vec<u64> {
        self.dirs
            .get(dir)
            .map(|dir| dir.users.clone())
            .unwrap_or_default()
    }

    fn paths_of(&self, key: W::Key) -> Vec<PathBuf> {
        self.keys.get(&key).cloned().unwrap_or_default()
    }

    fn roots_of(&self, key: W::Key) -> Vec<(PathBuf, PathBuf)> {
        let spelled =
            |root: &PathBuf, physical: Option<&PathBuf>| (root.clone(), physical.unwrap_or(root).clone());
        if let Some(roots) = self.keys.get(&key) {
            let physical = self.physical.get(&key);
            return roots.iter().map(|root| spelled(root, physical)).collect();
        }
        self.retired
            .iter()
            .find(|watch| watch.key == key)
            .map(|watch| spelled(&watch.root, watch.physical.as_ref()))
            .into_iter()
            .collect()
    }

    fn any_reports_below(&self, path: &Path, matches: impl Fn(W::Key) -> bool) -> bool {
        self.dirs
            .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
            .take_while(|(dir, _)| dir.starts_with(path))
            .any(|(_, dir)| match &dir.how {
                How::Watched(key) | How::Covered(key) => matches(*key),
                How::Polled(_) => false,
            })
    }
}

/// Recheck each path when resuming. Its subscribers may have changed between turns.
enum PollWork {
    List {
        due: VecDeque<PathBuf>,
        parents: Vec<PathBuf>,
    },
    Promote {
        candidates: VecDeque<PathBuf>,
        full: bool,
    },
}

struct Hub<W: Watcher> {
    clock: Arc<dyn Clock>,
    live: Arc<LiveState>,
    subs: HashMap<u64, Sub>,
    watches: Watches<W>,
    reader_failed: bool,
    /// Shallow subscriptions on recursive backends reuse existing events without opening watches.
    probes: HashMap<PathBuf, Vec<u64>>,
    moves: Vec<Move<W::Key>>,
    /// Hold later events too so a removal still precedes any reuse of the name.
    deferred: Vec<RawEvent<W::Key>>,
    /// The deadline and how many deferred events have waited since it was set.
    moves_until: Option<(Instant, usize)>,
    held_listings: BTreeSet<PathBuf>,
    held_promotion: bool,
    ignore_changed: BTreeSet<u64>,
    poll_work: Option<PollWork>,
    next_poll: Option<Instant>,
    overflows: u64,
    last_overflow: Option<Instant>,
}

impl<W: Watcher> Hub<W> {
    fn new(watcher: W, clock: Arc<dyn Clock>, live: Arc<LiveState>) -> Self {
        Self {
            clock,
            live,
            subs: HashMap::new(),
            watches: Watches::new(watcher),
            reader_failed: false,
            probes: HashMap::new(),
            moves: Vec::new(),
            deferred: Vec::new(),
            moves_until: None,
            held_listings: BTreeSet::new(),
            held_promotion: false,
            ignore_changed: BTreeSet::new(),
            poll_work: None,
            next_poll: None,
            overflows: 0,
            last_overflow: None,
        }
    }

    fn begin(&self) {
        *self.live.turn.lock() = Turn::Working;
    }

    fn rest(&self, next: Option<Instant>) {
        *self.live.turn.lock() = Turn::Waiting(next);
    }

    /// Delivery can add polled directories, so schedule polls and publish counts afterwards.
    fn finish_turn(&mut self) {
        let now = self.clock.now();
        // Retry held listings as soon as their wait ends, even if another begins immediately.
        let mut wait_ended = self.moves_until.is_none();
        if let Some((at, expired)) = self.moves_until
            && at <= now
        {
            wait_ended = true;
            self.moves_until = None;
            let mut events = std::mem::take(&mut self.deferred);
            events.append(&mut self.watches.stash);
            // A busy hub can wake after the deadline with the destination already queued.
            self.watches.watcher.drain(&mut events);
            self.dispatch_events(events, expired);
            if self.watches.keys.len() > self.watches.budget {
                self.lower_budget();
            }
        }
        if wait_ended {
            for path in std::mem::take(&mut self.held_listings) {
                self.poll_dir(&path, None);
            }
            if self.held_promotion {
                self.promote();
            }
        }
        if self.poll_work.is_none() && self.next_poll.is_some_and(|at| at <= now) {
            self.next_poll = None;
            self.start_poll();
        }
        self.poll_batch();
        self.reload_ignore_rules();
        self.follow_replacements();
        self.deliver(self.clock.now());
        if self.poll_work.is_some() {
            // Publishing the polling flags walks the whole set. Do it once per pass.
            return;
        }
        if !self.polls_anything() {
            self.next_poll = None;
        } else if self.next_poll.is_none() {
            // A slow pass can take longer than the interval itself.
            self.next_poll = self.clock.now().checked_add(POLL_INTERVAL);
        }
        self.publish_polled();
        *self.live.stats.lock() = WatchStats {
            subscriptions: 0,
            watched: self.watches.keys.len(),
            polled: self.watches.polled.len() + self.probes.len(),
            overflows: self.overflows,
        };
    }

    fn publish_polled(&mut self) {
        if !std::mem::take(&mut self.watches.polled_changed) {
            return;
        }
        let users: HashSet<u64> = self
            .watches
            .polled
            .iter()
            .filter_map(|path| self.watches.dirs.get(path))
            .filter(|dir| dir.lists_entries())
            .flat_map(|dir| dir.users.iter().copied())
            .collect();
        for (id, sub) in &self.subs {
            sub.flags
                .polled
                .store(users.contains(id) || self.watches.probes(sub), Ordering::SeqCst);
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.next_due().into_iter().chain(self.next_poll).min()
    }

    fn next_due(&self) -> Option<Instant> {
        self.subs
            .values()
            .filter_map(Sub::due)
            .chain(self.moves_until.map(|(at, _)| at))
            .min()
    }

    fn drain_commands(&mut self, commands: &mut mpsc::UnboundedReceiver<Command>) {
        while let Ok(command) = commands.try_recv() {
            self.command(command);
        }
    }

    fn drain_events(&mut self) {
        let mut events = std::mem::take(&mut self.watches.stash);
        self.watches.watcher.drain(&mut events);
        self.os_events(events);
    }

    /// Read events the OS is holding back while their watch keys still name directories.
    fn flush_events(&mut self) {
        self.watches.watcher.flush();
        self.drain_events();
    }

    /// Stay busy between batches even when there is no deadline to wake the hub.
    fn continue_poll(&mut self, commands: &mut mpsc::UnboundedReceiver<Command>) {
        self.drain_events();
        self.drain_commands(commands);
        self.finish_turn();
    }

    fn command(&mut self, command: Command) {
        self.live.commands.fetch_sub(1, Ordering::SeqCst);
        match command {
            Command::Subscribe {
                id,
                spec,
                sink,
                flags,
            } => self.subscribe(id, spec, sink, flags),
            Command::Unsubscribe(id) => {
                self.detach(id);
                if self.subs.remove(&id).is_some() {
                    self.promote();
                }
            }
            Command::Visibility(id) => self.visibility(id),
            Command::FileModified(id, path) => {
                if let Some(sub) = self.subs.get_mut(&id)
                    && sub.spec.covers(&path)
                    && (path.parent().is_some_and(|dir| !sub.dirs.contains(dir))
                        || sub.rules.ignores(&sub.spec.root, &path, false))
                {
                    sub.pending.push(
                        FsChange {
                            path,
                            kind: ChangeKind::Modified,
                        },
                        self.clock.now(),
                    );
                }
            }
            Command::ReloadIgnoreFiles(id) => {
                self.ignore_changed.insert(id);
            }
            Command::Inject(batch) => self.inject(&batch),
            Command::Pause(id, root, ready) => {
                self.watches.pause_tree(id, root);
                let _ = ready.send(());
            }
            Command::Resume(id) => {
                self.watches.paused.remove(&id);
                self.promote();
            }
            Command::Budget(budget) => self.set_budget(budget),
            Command::Flush => {
                self.flush_events();
                // The test clock skips recurring polls. Poll here unless it would overtake a pending rename.
                if self.moves_until.is_none() && self.polls_anything() {
                    // A pass in progress may already have listed a directory that just changed.
                    self.next_poll = Some(self.clock.now());
                }
            }
        }
    }

    /// Rescan after attaching to catch changes since the subscriber's last read.
    fn subscribe(&mut self, id: u64, spec: WatchSpec, sink: FsSink, flags: Arc<SubFlags>) {
        if flags.dropped.load(Ordering::SeqCst) {
            return;
        }
        let sub = Sub {
            rules: Rules::new(&spec),
            shown: flags.visible.load(Ordering::SeqCst),
            spec,
            sink,
            flags,
            dirs: BTreeSet::new(),
            root_missing: false,
            pending: Pending::default(),
        };
        self.subs.insert(id, sub);
        self.start(id);
    }

    fn attach(&mut self, id: u64) {
        let Some(sub) = self.subs.get_mut(&id) else {
            return;
        };
        if self.watches.probes(sub) {
            // Match the physical paths reported by existing recursive watches.
            let root = crate::path::canonical(&sub.spec.root).unwrap_or_else(|_| sub.spec.root.clone());
            self.probes.entry(root.clone()).or_default().push(id);
            sub.dirs.insert(root);
            sub.flags.polled.store(true, Ordering::SeqCst);
            return;
        }
        let root = sub.spec.root.clone();
        match self.watches.walk(id, sub, &root, None) {
            Ok(walk) => {
                sub.root_missing = false;
                sub.dirs.extend(walk.dirs);
            }
            Err(_) if sub.dropped() => {}
            Err(err) => {
                sub.root_missing = true;
                sub.dirs.insert(root.clone());
                self.watches.acquire(&root, id, true, Err(err));
            }
        }
    }

    fn detach(&mut self, id: u64) {
        let Some(sub) = self.subs.get_mut(&id) else {
            return;
        };
        // Children before parents, so a recursive watch stops after the directories it covers.
        // That way, directories being released don't need watches of their own.
        for dir in std::mem::take(&mut sub.dirs).into_iter().rev() {
            if self.watches.probes(sub) {
                if let Some(users) = self.probes.get_mut(&dir) {
                    users.retain(|user| *user != id);
                    if users.is_empty() {
                        self.probes.remove(&dir);
                    }
                }
            } else {
                self.watches.release(&dir, id);
            }
        }
    }

    /// Detach all users first. A shared watch would otherwise follow the old directory.
    fn restart(&mut self, ids: &[u64]) {
        for id in ids {
            self.detach(*id);
        }
        for id in ids {
            if let Some(sub) = self.subs.get_mut(id).filter(|sub| !sub.dropped()) {
                sub.rules.reload(&sub.spec.root);
                self.start(*id);
            }
        }
    }

    fn start(&mut self, id: u64) {
        self.attach(id);
        let Some(sub) = self.subs.get_mut(&id) else {
            return;
        };
        if sub.dropped() {
            self.detach(id);
        } else if !sub.root_missing {
            sub.pending.rescan(self.clock.now());
        }
    }

    /// An ignore file edit alone (`None`) needs a full walk but can keep existing watches.
    fn resync(&mut self, id: u64, lost: Option<&Path>) {
        let Some(sub) = self.subs.get_mut(&id) else {
            return;
        };
        if self.watches.probes(sub) || sub.dropped() {
            return;
        }
        if sub.root_missing {
            let root = sub.spec.root.clone();
            if self.watches.displaced(&root) {
                self.replace_dir(&root);
            }
            return;
        }
        let root = sub.spec.root.clone();
        let start = lost.unwrap_or(&root);
        if start != root && !sub.rules.takes_dir(&root, start) {
            return;
        }
        // Only the subscription root may be a symlink. A directory can have
        // been replaced by a link while its rescan waited for delivery.
        let mut within_tree = true;
        for dir in start.ancestors().take_while(|dir| *dir != root).skip(1) {
            match fs::symlink_metadata(dir) {
                Ok(meta) if meta.is_dir() => {}
                Err(err) if !tree::missing(&err) => {
                    self.watches.retry.insert(root.clone());
                    return;
                }
                _ => {
                    within_tree = false;
                    break;
                }
            }
        }
        // A directory that moved within the tree is watched under its new name before the old one goes.
        let walked = if within_tree {
            self.watches.walk(id, sub, start, None).ok()
        } else {
            None
        };
        if walked.is_none() && start == root {
            self.dir_gone(&root);
            return;
        }
        let tree::Walk { dirs, unreadable } = walked.unwrap_or_default();
        let walked: BTreeSet<_> = dirs.into_iter().collect();
        let gone: Vec<_> = sub
            .dirs
            .range::<Path, _>((Bound::Included(start), Bound::Unbounded))
            .take_while(|dir| dir.starts_with(start))
            .filter(|dir| !walked.contains(*dir))
            .filter(|dir| unreadable.is_empty() || !dir.ancestors().any(|p| unreadable.contains(p)))
            .cloned()
            .collect();
        for dir in gone.iter().rev() {
            sub.dirs.remove(dir);
            self.watches.release(dir, id);
        }
        sub.dirs.extend(walked);
        if sub.dropped() {
            self.detach(id);
        }
    }

    fn visibility(&mut self, id: u64) {
        let polled = self.watches.polled.iter().any(|path| {
            self.watches
                .dirs
                .get(path)
                .is_some_and(|dir| dir.lists_entries() && dir.users.contains(&id))
        });
        let now = self.clock.now();
        let Some(sub) = self.subs.get_mut(&id) else {
            return;
        };
        let shown = sub.flags.visible.load(Ordering::SeqCst);
        // Without a visible user the hub skips polls, so changes may have been missed.
        if shown && !sub.shown && (polled || self.watches.probes(sub)) {
            sub.pending.rescan(now);
        }
        sub.shown = shown;
    }

    fn inject(&mut self, batch: &FsBatch) {
        let now = self.clock.now();
        for sub in self.subs.values_mut() {
            if batch.rescan {
                sub.flags.missed_writes.store(true, Ordering::Relaxed);
                sub.pending.rescan(now);
            }
            for change in batch.changes.iter().flat_map(|c| sub.spec.changes_seen(c)) {
                sub.pending.push(change, now);
            }
        }
    }

    fn reader_failed(&mut self) {
        self.reader_failed = true;
        self.set_budget(0);
        // Changes missed before the switch already belong to the new polling baseline.
        if !self.subs.is_empty() {
            self.lost_events(None);
        }
    }

    fn set_budget(&mut self, budget: usize) {
        self.watches.budget = if self.reader_failed { 0 } else { budget };
        if self.watches.keys.len() > self.watches.budget {
            if !self.reader_failed {
                self.flush_events();
                if let Some((deadline, count)) = &mut self.moves_until {
                    // An earlier wait may cover only part of the queue we just read.
                    if *count < self.deferred.len() {
                        *deadline = self.clock.now() + MOVE_WAIT;
                        *count = self.deferred.len();
                    }
                    return;
                }
            }
            self.lower_budget();
        }
        self.promote();
    }

    /// A write after the drain may already be in the new baseline, even with the old timestamp.
    fn lower_budget(&mut self) {
        let now = self.clock.now();
        for path in self.watches.fit_budget() {
            for id in &self.watches.dirs[&path].users {
                if let Some(sub) = self.subs.get_mut(id) {
                    sub.flags.missed_writes.store(true, Ordering::Relaxed);
                    sub.pending.scan(&path, now);
                }
            }
        }
    }

    /// List once after the watch starts to catch changes since the last poll.
    fn promote(&mut self) {
        // A listing pass always checks for room when it finishes.
        if matches!(self.poll_work, Some(PollWork::List { .. })) {
            return;
        }
        self.poll_work = None;
        self.held_promotion = false;
        if self.watches.polled.is_empty()
            || self.watches.budget == 0
            || (!self.watches.recursive() && self.watches.keys.len() >= self.watches.budget)
        {
            return;
        }
        let mut candidates: Vec<PathBuf> = self
            .watches
            .polled
            .iter()
            .filter(|path| self.watches.dirs.get(*path).is_some_and(Dir::lists_entries))
            .cloned()
            .collect();
        candidates.sort_by_key(|path| path.components().count());
        self.promote_batch(candidates.into(), false);
    }

    fn promote_batch(&mut self, mut candidates: VecDeque<PathBuf>, mut full: bool) {
        for _ in 0..POLL_BATCH {
            if self.live.commands.load(Ordering::SeqCst) != 0 {
                break;
            }
            let Some(path) = candidates.pop_front() else {
                return;
            };
            let Some(dir) = self.watches.dirs.get(&path) else {
                continue;
            };
            if !dir.lists_entries() || self.watches.is_paused(&path) {
                continue;
            }
            let follow = dir.follow;
            if self.watches.recursive()
                && let Some(key) = self.watches.cover(&path, follow)
            {
                if !self.poll_dir(&path, None) {
                    self.held_promotion |= self.held_listings.contains(&path);
                    continue;
                }
                if let Some(entry) = self.watches.dirs.get_mut(&path)
                    && entry.lists_entries()
                {
                    entry.how = How::Covered(key);
                    self.watches.polled.remove(&path);
                    self.watches.polled_changed = true;
                }
                continue;
            }
            if full || self.watches.keys.len() >= self.watches.budget {
                if self.watches.recursive() {
                    continue;
                }
                return;
            }
            let key = match self.watches.watcher.add(&path, follow) {
                Ok(key) => key,
                Err(AddError::NoRoom) => {
                    self.watches.warn_kernel_full();
                    full = true;
                    continue;
                }
                Err(_) => continue,
            };
            // Counted before the last listing, which may take in new directories under the budget.
            self.watches.record_watch(key, &path);
            if !self.poll_dir(&path, None) {
                self.held_promotion |= self.held_listings.contains(&path);
                self.watches.unwatch(key, &path);
                continue;
            }
            match self.watches.dirs.get_mut(&path) {
                Some(entry) if entry.lists_entries() => {
                    entry.how = How::Watched(key);
                    self.watches.polled.remove(&path);
                    self.watches.polled_changed = true;
                }
                _ => self.watches.unwatch(key, &path),
            }
        }
        if !candidates.is_empty() {
            self.poll_work = Some(PollWork::Promote { candidates, full });
        }
    }

    fn polls_anything(&self) -> bool {
        self.probes.values().any(|ids| self.any_shown(ids))
            || self
                .watches
                .polled
                .union(&self.watches.retry)
                .any(|path| self.polls(path))
    }

    fn polls(&self, path: &Path) -> bool {
        self.watches
            .dirs
            .get(path)
            .is_some_and(|dir| self.any_shown(&dir.users) && !self.watches.is_paused(path))
    }

    fn any_shown(&self, users: &[u64]) -> bool {
        users
            .iter()
            .any(|id| self.subs.get(id).is_some_and(|sub| sub.shown && !sub.dropped()))
    }

    fn start_poll(&mut self) {
        let now = self.clock.now();
        for id in self.probes.values().flatten() {
            if let Some(sub) = self.subs.get_mut(id).filter(|sub| sub.shown) {
                sub.pending.rescan(now);
            }
        }
        let due = self
            .watches
            .polled
            .union(&self.watches.retry)
            .filter(|path| self.polls(path))
            .cloned()
            .collect();
        self.poll_work = Some(PollWork::List {
            due,
            parents: Vec::new(),
        });
    }

    /// A failed walk kept its old watches. Check again once it can list the directory.
    fn retry_walk(&mut self, path: &Path) {
        let dir = &self.watches.dirs[path];
        if directory_id(path, dir.follow)
            .and_then(|_| fs::read_dir(path))
            .is_err_and(|err| !tree::missing(&err))
        {
            return;
        }
        self.watches.retry.remove(path);
        self.scan_users(path);
    }

    fn scan_users(&mut self, path: &Path) {
        let now = self.clock.now();
        for id in &self.watches.dirs[path].users {
            if let Some(sub) = self.subs.get_mut(id) {
                sub.pending.scan(path, now);
            }
        }
    }

    fn poll_batch(&mut self) {
        match self.poll_work.take() {
            Some(PollWork::List { mut due, mut parents }) => {
                for _ in 0..POLL_BATCH {
                    if self.live.commands.load(Ordering::SeqCst) != 0 {
                        break;
                    }
                    let Some(path) = due.pop_front() else {
                        break;
                    };
                    if !self.polls(&path) {
                        continue;
                    }
                    if self.watches.retry.contains(&path) {
                        self.retry_walk(&path);
                    }
                    while parents.last().is_some_and(|parent| !path.starts_with(parent)) {
                        parents.pop();
                    }
                    let observed = parents.last().and_then(|parent| {
                        if path.parent()? != parent {
                            return None;
                        }
                        let How::Polled(Some(list)) = &self.watches.dirs.get(parent)?.how else {
                            return None;
                        };
                        list.directory(path.file_name()?)
                    });
                    if self.poll_dir(&path, observed) {
                        parents.push(path);
                    }
                }
                if due.is_empty() {
                    self.promote();
                } else {
                    self.poll_work = Some(PollWork::List { due, parents });
                }
            }
            Some(PollWork::Promote { candidates, full }) => self.promote_batch(candidates, full),
            None => {}
        }
    }

    /// A failed or deferred listing must leave the directory polled.
    fn poll_dir(&mut self, path: &Path, observed: Option<CreationId>) -> bool {
        let Some(dir) = self.watches.dirs.get(path) else {
            return false;
        };
        let How::Polled(last) = &dir.how else {
            return false;
        };
        if self.watches.is_paused(path) {
            return false;
        }
        let checked = observed.map_or_else(|| directory_id(path, dir.follow), |id| Ok(Some(id)));
        let read = checked.and_then(|id| Listing::read(path).map(|list| (id, list)));
        let (current, listing) = match read {
            Ok((id, listing)) => (id, Some(listing)),
            Err(err) if tree::missing(&err) => (None, None),
            Err(_) => return false,
        };
        let (before, after) = (!dir.waiting_for_directory(), listing.is_some());
        let replaced = before && after && dir.changed(current);
        let recovered = before && after && last.is_none();
        let changes = match (last, &listing) {
            (Some(last), Some(listing)) if !replaced => last.changes_to(listing),
            _ => Vec::new(),
        };
        // A busy child changes its timestamp often. Wait only if its watch will be released.
        let mut gone = HashSet::new();
        for (name, kind, is_dir) in &changes {
            if !*is_dir || !matches!(kind, ChangeKind::Removed | ChangeKind::Modified) {
                continue;
            }
            let child = path.join(name);
            if *kind == ChangeKind::Modified {
                let current = listing.as_ref().and_then(|list| list.directory(name));
                let displaced = match (self.watches.dirs.get(&child), current) {
                    (Some(dir), Some(id)) => dir.changed(Some(id)),
                    _ => self.watches.displaced(&child),
                };
                if !displaced {
                    continue;
                }
            }
            gone.insert(child);
        }
        if before && (!after || replaced) {
            gone.insert(path.to_path_buf());
        }
        if (before != after || replaced || !changes.is_empty()) && self.listing_waits(path, &gone) {
            self.held_listings.insert(path.to_path_buf());
            return false;
        }
        if replaced || (!before && after) {
            // A promotion must release its provisional key before the new directory takes a watch.
            self.watches.replaced.insert(path.to_owned());
            return false;
        }
        if before && !after {
            self.dir_vanished(path);
            return false;
        }
        if let Some(dir) = self.watches.dirs.get_mut(path) {
            dir.how = How::Polled(listing);
        }
        if recovered {
            self.watches.polled_changed = true;
            self.scan_users(path);
        }
        for (name, kind, is_dir) in changes {
            let child = path.join(name);
            // The OS may still hold the child's own removal.
            if is_dir && kind == ChangeKind::Removed && self.watches.is_watched(&child) {
                self.dir_vanished(&child);
            } else {
                if is_dir && kind == ChangeKind::Modified && gone.contains(&child) {
                    self.replace_dir(&child);
                }
                self.entry_changed(path, &child, kind, is_dir);
            }
        }
        true
    }

    /// Dispatch earlier events before dropping the watches that identify their paths.
    /// A pending rename of an ancestor could otherwise look like a removal.
    fn listing_waits(&mut self, path: &Path, gone: &HashSet<PathBuf>) -> bool {
        self.watches.watcher.drain(&mut self.watches.stash);
        if self.moves_until.is_some() {
            self.deferred.append(&mut self.watches.stash);
        }
        let mut keys = HashSet::new();
        for event in self.deferred.iter().chain(&self.watches.stash) {
            let source = match event {
                RawEvent::Entry {
                    key,
                    name,
                    change: EntryChange::MovedFrom,
                    ..
                } => Some((key, Path::new(name))),
                RawEvent::Path {
                    key,
                    rel,
                    change: EntryChange::MovedFrom,
                    ..
                } => Some((key, rel.as_path())),
                _ => None,
            };
            if let Some((key, rel)) = source
                && self.watches.keys.get(key).is_some_and(|dirs| {
                    dirs.iter()
                        .any(|dir| path.strip_prefix(dir).is_ok_and(|below| below.starts_with(rel)))
                })
            {
                return true;
            }
            keys.extend(event.key());
        }
        !keys.is_empty()
            && gone
                .iter()
                .any(|dir| self.watches.any_reports_below(dir, |key| keys.contains(&key)))
    }

    fn entry_changed(&mut self, parent: &Path, path: &Path, kind: ChangeKind, is_dir: bool) {
        let (created, removed) = (kind == ChangeKind::Created, kind == ChangeKind::Removed);
        self.emit(
            &[parent],
            FsChange {
                path: path.to_path_buf(),
                kind,
            },
            is_dir,
        );
        if is_dir && created {
            self.dir_appeared(path);
        } else if is_dir && removed {
            self.dir_gone(path);
        }
    }

    fn os_events(&mut self, events: Vec<RawEvent<W::Key>>) {
        if self.moves_until.is_some() {
            self.deferred.extend(events);
        } else {
            self.dispatch_events(events, 0);
        }
    }

    /// Dispatches events in order up to the first unresolved move. An unpaired source in the first
    /// `expired` events has had its full wait and is a removal at that position in the stream.
    fn dispatch_events(&mut self, mut events: Vec<RawEvent<W::Key>>, expired: usize) {
        let mut destinations = HashSet::new();
        let mut wait_from = events.len();
        for (i, event) in events.iter_mut().enumerate().rev() {
            let (scope, change, cookie) = match event {
                RawEvent::Entry { change, cookie, .. } => (None, change, *cookie),
                RawEvent::Path {
                    key, change, cookie, ..
                } => (Some(*key), change, *cookie),
                RawEvent::Overflow => {
                    destinations.clear();
                    continue;
                }
                RawEvent::Rescan { key, .. } => {
                    destinations.retain(|(scope, _)| *scope != Some(*key));
                    continue;
                }
                _ => continue,
            };
            match change {
                EntryChange::MovedTo => {
                    destinations.insert((scope, cookie));
                }
                EntryChange::MovedFrom if !destinations.remove(&(scope, cookie)) => {
                    if i < expired {
                        *change = EntryChange::Removed;
                    } else {
                        wait_from = i;
                    }
                }
                _ => {}
            }
        }
        if wait_from < events.len() {
            self.deferred = events.split_off(wait_from);
            self.moves_until = Some((self.clock.now() + MOVE_WAIT, self.deferred.len()));
        }
        for event in events {
            match event {
                RawEvent::Entry {
                    key,
                    name,
                    change,
                    is_dir,
                    cookie,
                } => {
                    for parent in self.watches.paths_of(key) {
                        self.entry_event(&parent, &name, change, is_dir, (None, cookie));
                    }
                }
                RawEvent::Path {
                    key,
                    rel,
                    change,
                    is_dir,
                    cookie,
                } => self.path_event(key, &rel, change, is_dir, cookie),
                RawEvent::Gone { key } => {
                    for path in self.watches.paths_of(key) {
                        self.dir_vanished(&path);
                    }
                }
                RawEvent::MovedSelf { key } => {
                    for path in self.watches.paths_of(key) {
                        // inotify can report `MovedSelf` after the new watch starts.
                        let Some(dir) = self.watches.dirs.get(&path) else {
                            continue;
                        };
                        match dir.displaced(directory_id(&path, dir.follow)) {
                            Ok(false) => {}
                            Ok(true) => {
                                self.own_change(&path, ChangeKind::Removed);
                                self.replace_dir(&path);
                            }
                            // The watch may now report changes from another path.
                            Err(_) => self.replace_dir(&path),
                        }
                    }
                }
                RawEvent::OwnMetadata { key } => {
                    for path in self.watches.paths_of(key) {
                        self.own_change(&path, ChangeKind::Metadata);
                    }
                }
                RawEvent::Dropped { key } => {
                    for path in self.watches.paths_of(key) {
                        self.watches.unwatch(key, &path);
                        self.dir_vanished(&path);
                    }
                }
                RawEvent::Rescan { key, rel } => {
                    // The watch may number its moves from the start again.
                    self.moves_left(Some(key));
                    let roots = self.watches.roots_of(key);
                    if roots.is_empty() {
                        // It stopped too long ago to know what it covered.
                        self.lost_events(None);
                    }
                    for (root, physical) in roots {
                        self.lost_events(Some((&root.join(&rel), &physical.join(&rel))));
                    }
                }
                RawEvent::Overflow => {
                    self.moves_left(None);
                    self.lost_events(None);
                }
            }
        }
        if self.deferred.is_empty() {
            self.moves_left(None);
        }
    }

    /// Overlapping watches may see the same change. Only the parent's assigned watch reports
    /// the entry change. A separate watch on the directory still reports its own disappearance.
    fn path_event(&mut self, key: W::Key, rel: &Path, change: EntryChange, is_dir: bool, cookie: u32) {
        let below = rel.components().next().is_some()
            && rel
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)));
        if !below {
            return;
        }
        for root in self.watches.paths_of(key) {
            let path = root.join(rel);
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                continue;
            };
            let physical = self.watches.physical.get(&key).map(|base| base.join(rel));
            let event = physical.as_deref().unwrap_or(&path);
            if let Some(users) = event.parent().and_then(|at| self.probes.get(at)) {
                for id in users {
                    if let Some(sub) = self.subs.get_mut(id)
                        && sub.spec.filter.as_ref().is_none_or(|accept| accept(event))
                    {
                        sub.pending.rescan(self.clock.now());
                    }
                }
            }
            let in_parent = self.watches.reporter(parent) == Some(key);
            let own = is_dir && self.watches.reporter(&path) == Some(key);
            match change {
                EntryChange::Metadata if own => self.own_change(&path, ChangeKind::Metadata),
                EntryChange::Removed | EntryChange::MovedFrom if own && !in_parent => {
                    self.dir_vanished(&path)
                }
                _ if in_parent => self.entry_event(parent, name, change, is_dir, (Some(key), cookie)),
                // A direct subscription can cover a separate root several levels below it.
                EntryChange::Created | EntryChange::MovedTo
                    if is_dir && self.watches.any_reports_below(&path, |by| by == key) =>
                {
                    self.dir_appeared(&path);
                }
                EntryChange::Removed | EntryChange::MovedFrom
                    if is_dir && self.watches.any_reports_below(&path, |by| by == key) =>
                {
                    self.dir_gone(&path);
                }
                _ => {}
            }
        }
    }

    /// A source can have more watched paths than its destination, for example through a symlink.
    fn moves_left(&mut self, key: Option<W::Key>) {
        let (left, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.moves)
            .into_iter()
            .partition(|held| key.is_none() || held.cookie.0 == key);
        self.moves = kept;
        for gone in left {
            self.emit(
                &[&gone.parent],
                FsChange {
                    path: gone.from,
                    kind: ChangeKind::Removed,
                },
                gone.is_dir,
            );
        }
    }

    fn entry_event(
        &mut self,
        parent: &Path,
        name: &OsStr,
        change: EntryChange,
        is_dir: bool,
        cookie: (Option<W::Key>, u32),
    ) {
        let path = parent.join(name);
        match change {
            EntryChange::Created => self.entry_changed(parent, &path, ChangeKind::Created, is_dir),
            EntryChange::Removed => self.entry_changed(parent, &path, ChangeKind::Removed, is_dir),
            EntryChange::Modified => self.entry_changed(parent, &path, ChangeKind::Modified, is_dir),
            EntryChange::Metadata => self.entry_changed(parent, &path, ChangeKind::Metadata, is_dir),
            EntryChange::MovedFrom => {
                if is_dir {
                    // Its watches would follow it to wherever it went, under the old names.
                    self.dir_gone(&path);
                }
                self.moves.push(Move {
                    cookie,
                    from: path,
                    parent: parent.to_path_buf(),
                    is_dir,
                });
            }
            EntryChange::MovedTo => {
                let first = self
                    .moves
                    .iter()
                    .position(|m| m.cookie == cookie)
                    .map(|at| self.moves.remove(at));
                let (kind, old_parent) = match first {
                    Some(first) => (ChangeKind::Renamed { from: first.from }, Some(first.parent)),
                    None => (ChangeKind::Created, None),
                };
                let mut dirs = vec![parent];
                dirs.extend(old_parent.as_deref());
                self.emit(
                    &dirs,
                    FsChange {
                        path: path.clone(),
                        kind,
                    },
                    is_dir,
                );
                if is_dir {
                    self.dir_appeared(&path);
                }
            }
        }
    }

    fn own_change(&mut self, path: &Path, kind: ChangeKind) {
        let mut dirs = vec![path];
        dirs.extend(path.parent());
        self.emit(
            &dirs,
            FsChange {
                path: path.to_path_buf(),
                kind,
            },
            true,
        );
    }

    fn dir_vanished(&mut self, path: &Path) {
        self.own_change(path, ChangeKind::Removed);
        self.dir_gone(path);
    }

    fn emit(&mut self, dirs: &[&Path], change: FsChange, is_dir: bool) {
        let mut users: Vec<u64> = dirs
            .iter()
            .filter_map(|dir| self.watches.dirs.get(*dir))
            .flat_map(|dir| dir.users.iter().copied())
            .collect();
        users.sort_unstable();
        users.dedup();
        let now = self.clock.now();
        for id in users {
            let Some(sub) = self.subs.get_mut(&id) else {
                continue;
            };
            // An ignore file can hide itself from the subscriber.
            if change.kind != ChangeKind::Metadata
                && (sub.reads_ignore_file(&change.path)
                    || matches!(&change.kind, ChangeKind::Renamed { from } if sub.reads_ignore_file(from)))
            {
                self.ignore_changed.insert(id);
            }
            if sub.concerns(&change, is_dir) {
                sub.pending.push(change.clone(), now);
            }
            for touched in sub.spec.subdirs_touched(&change) {
                sub.pending.push(touched, now);
            }
        }
    }

    fn follow_replacements(&mut self) {
        for path in std::mem::take(&mut self.watches.replaced) {
            if self.watches.displaced(&path) {
                self.replace_dir(&path);
            }
        }
    }

    /// An arrival alone can stand for a removal and a new directory under the same name.
    fn dir_appeared(&mut self, path: &Path) {
        if self.watches.displaced(path) {
            self.replace_dir(path);
        } else {
            self.follow_dir(path);
        }
    }

    /// A fresh walk cannot name files that vanished with the old directory.
    fn replace_dir(&mut self, path: &Path) {
        let now = self.clock.now();
        for id in self.watches.users(path) {
            if let Some(sub) = self.subs.get_mut(&id) {
                sub.pending.rescan(now);
            }
        }
        self.dir_gone(path);
        self.follow_dir(path);
    }

    /// Report existing contents as created because they may predate the new watch.
    fn follow_dir(&mut self, path: &Path) {
        let Some(parent) = path.parent() else {
            return;
        };
        let now = self.clock.now();
        for id in self.watches.users(parent) {
            let Some(sub) = self.subs.get_mut(&id) else {
                continue;
            };
            if sub.dropped() {
                continue;
            }
            sub.rules.reload_expired(&sub.spec.root);
            if sub.root_missing || sub.dirs.contains(path) || !sub.rules.takes_dir(&sub.spec.root, path) {
                continue;
            }
            let Ok(walk) = self.watches.walk(id, sub, path, Some(now)) else {
                continue;
            };
            sub.dirs.extend(walk.dirs);
            if sub.dropped() {
                self.detach(id);
            }
        }
    }

    fn dir_gone(&mut self, path: &Path) {
        let affected: Vec<(PathBuf, u64)> = self
            .watches
            .dirs
            .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
            .take_while(|(dir, _)| dir.starts_with(path))
            .flat_map(|(dir, entry)| entry.users.iter().map(move |id| (dir.clone(), *id)))
            .collect();
        let mut rootless = Vec::new();
        let now = self.clock.now();
        for (dir, id) in affected.into_iter().rev() {
            let Some(sub) = self.subs.get_mut(&id) else {
                continue;
            };
            if sub.spec.root == dir {
                // A file filter never sees the removal of its directory or an ancestor.
                if !sub.root_missing {
                    sub.pending.rescan(now);
                }
                rootless.push(id);
            } else if !sub.spec.root.starts_with(path) {
                sub.dirs.remove(&dir);
                sub.rules.expire();
                self.watches.release(&dir, id);
            }
        }
        rootless.sort_unstable();
        self.restart(&rootless);
    }

    fn reload_ignore_rules(&mut self) {
        if self.ignore_changed.is_empty() {
            return;
        }
        let now = self.clock.now();
        for id in std::mem::take(&mut self.ignore_changed) {
            let Some(sub) = self.subs.get_mut(&id) else {
                continue;
            };
            if !sub.rules.uses_ignore_files() || sub.dropped() {
                continue;
            }
            sub.rules.reload(&sub.spec.root);
            self.resync(id, None);
            if let Some(sub) = self.subs.get_mut(&id) {
                sub.pending.rescan(now);
            }
        }
    }

    /// Only a loss with no known path requires rescanning unrelated subscriptions.
    fn lost_events(&mut self, paths: Option<(&Path, &Path)>) {
        self.overflows += 1;
        let now = self.clock.now();
        let mut affected = false;
        for sub in self.subs.values_mut() {
            if let Some((path, physical)) = paths {
                affected |= sub.request_scan(path, physical, now);
            } else {
                sub.pending.scan(&sub.spec.root, now);
                affected = true;
            }
        }
        if affected && starts_burst(&mut self.last_overflow, now) {
            tracing::warn!(target: "ned_platform", "checking folders again for file changes we may have missed");
        }
    }

    fn deliver(&mut self, now: Instant) {
        let due: Vec<u64> = self
            .subs
            .iter()
            .filter(|(_, sub)| sub.due().is_some_and(|at| at <= now))
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            let Some(sub) = self.subs.get_mut(&id) else {
                continue;
            };
            let scans = sub.pending.take_scans();
            if !scans.is_empty() && !sub.dropped() {
                // The lost events can include an edit of an ignore file, at the root or below it.
                sub.rules.reload(&sub.spec.root);
                for path in scans {
                    self.resync(id, Some(&path));
                }
                self.follow_replacements();
            }
            let Some(sub) = self.subs.get_mut(&id) else {
                continue;
            };
            let batch = sub.pending.take();
            if sub.dropped() {
                continue;
            }
            let sink = Arc::clone(&sub.sink);
            if let Err(panic) = trace::catch(|| sink(batch)) {
                tracing::error!(target: "ned_platform", "a watch subscriber panicked: {panic}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::sync::mpsc;
    use std::time::Duration;

    use ned_base::ManualClock;

    use super::*;
    use crate::watch::sub::IgnoreFiles;

    #[derive(Default)]
    struct FakeWatcher {
        keys: RefCell<HashMap<PathBuf, u32>>,
        drop_on_add: Cell<Option<crate::watch::WatchSub>>,
        queue: RefCell<Vec<RawEvent<u32>>>,
        held: RefCell<Vec<RawEvent<u32>>>,
        recursive: bool,
    }

    impl Watcher for FakeWatcher {
        type Key = u32;

        fn shape(&self) -> Shape {
            if self.recursive {
                Shape::RecursiveRoot
            } else {
                Shape::PerDir
            }
        }

        fn add(&self, dir: &Path, follow: bool) -> Result<u32, AddError> {
            drop(self.drop_on_add.take());
            if !dir.is_dir() || (!follow && dir.is_symlink()) {
                return Err(AddError::Missing);
            }
            let mut keys = self.keys.borrow_mut();
            let next = u32::try_from(keys.len()).unwrap();
            Ok(*keys.entry(dir.to_path_buf()).or_insert(next))
        }

        fn remove(&self, _: u32) {}

        fn drain(&self, out: &mut Vec<RawEvent<u32>>) {
            out.append(&mut self.queue.borrow_mut());
        }

        fn flush(&self) {
            self.queue.borrow_mut().append(&mut self.held.borrow_mut());
        }
    }

    struct Bench {
        hub: Hub<FakeWatcher>,
        clock: ManualClock,
        batches: mpsc::Receiver<FsBatch>,
        root: PathBuf,
    }

    const DEBOUNCE: Duration = Duration::from_millis(50);

    impl Bench {
        fn new(name: &str, depth: Depth, dirs: &[&str]) -> Self {
            Self::with(FakeWatcher::default(), name, depth, dirs)
        }

        fn with(watcher: FakeWatcher, name: &str, depth: Depth, dirs: &[&str]) -> Self {
            let root = std::env::temp_dir().join(format!("ned-engine-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            for dir in dirs {
                fs::create_dir_all(root.join(dir)).unwrap();
            }
            fs::create_dir_all(&root).unwrap();
            let clock = ManualClock::new();
            let shared: Arc<dyn Clock> = Arc::new(clock.clone());
            let live = Arc::new(LiveState::new(Arc::clone(&shared)));
            let mut hub = Hub::new(watcher, shared, live);
            let (tx, batches) = mpsc::channel();
            let sink: FsSink = Arc::new(move |batch| tx.send(batch).unwrap());
            hub.live.commands.fetch_add(1, Ordering::SeqCst);
            hub.command(Command::Subscribe {
                id: 1,
                spec: WatchSpec {
                    root: root.clone(),
                    depth,
                    filter: None,
                    debounce: DEBOUNCE,
                    max_latency: Duration::from_millis(500),
                },
                sink,
                flags: Arc::new(SubFlags::default()),
            });
            let mut bench = Self {
                hub,
                clock,
                batches,
                root,
            };
            let first = bench.batch();
            assert!(first.rescan && first.changes.is_empty(), "{first:?}");
            bench
        }

        fn key(&self, dir: &str) -> u32 {
            let path = if dir.is_empty() {
                self.root.clone()
            } else {
                self.root.join(dir)
            };
            self.hub.watches.watcher.keys.borrow()[&path]
        }

        fn batch(&mut self) -> FsBatch {
            for _ in 0..20 {
                self.clock.advance(DEBOUNCE);
                self.hub.finish_turn();
                if let Ok(batch) = self.batches.try_recv() {
                    return batch;
                }
            }
            panic!("no batch was delivered");
        }

        fn settle(&mut self) {
            for _ in 0..4 {
                self.clock.advance(DEBOUNCE);
                self.hub.finish_turn();
            }
        }

        fn turn(&mut self) {
            self.hub.finish_turn();
            while !self.hub.watches.stash.is_empty() {
                let stashed = std::mem::take(&mut self.hub.watches.stash);
                self.hub.os_events(stashed);
                self.hub.finish_turn();
            }
        }

        fn subscribe_tree(&mut self, id: u64, dir: &str) -> mpsc::Receiver<FsBatch> {
            self.subscribe_at(id, dir, TREE)
        }

        fn subscribe_at(&mut self, id: u64, dir: &str, depth: Depth) -> mpsc::Receiver<FsBatch> {
            let (tx, batches) = mpsc::channel();
            self.hub.live.commands.fetch_add(1, Ordering::SeqCst);
            self.hub.command(Command::Subscribe {
                id,
                spec: WatchSpec {
                    root: self.root.join(dir),
                    depth,
                    filter: None,
                    debounce: DEBOUNCE,
                    max_latency: Duration::from_millis(500),
                },
                sink: Arc::new(move |batch| tx.send(batch).unwrap()),
                flags: Arc::new(SubFlags::default()),
            });
            self.clock.advance(DEBOUNCE);
            self.hub.finish_turn();
            assert!(batches.try_recv().unwrap().rescan, "its first batch");
            batches
        }

        fn unsubscribe(&mut self, id: u64) {
            self.hub.live.commands.fetch_add(1, Ordering::SeqCst);
            self.hub.command(Command::Unsubscribe(id));
            self.hub.finish_turn();
        }

        fn path(
            &self,
            dir: &str,
            rel: &str,
            change: EntryChange,
            is_dir: bool,
            cookie: u32,
        ) -> RawEvent<u32> {
            RawEvent::Path {
                key: self.key(dir),
                rel: PathBuf::from(rel),
                change,
                is_dir,
                cookie,
            }
        }

        fn watched(&self) -> Vec<String> {
            let mut watched: Vec<String> = self
                .hub
                .watches
                .keys
                .values()
                .flatten()
                .map(|path| crate::path::relative(&self.root, path))
                .collect();
            watched.sort();
            watched
        }

        fn entry(&self, dir: &str, name: &str, change: EntryChange, cookie: u32) -> RawEvent<u32> {
            RawEvent::Entry {
                key: self.key(dir),
                name: OsString::from(name),
                change,
                is_dir: false,
                cookie,
            }
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    const TREE: Depth = Depth::Tree {
        ignore: IgnoreFiles::None,
        exclude_git_dir: true,
    };

    const IGNORING_TREE: Depth = Depth::Tree {
        ignore: IgnoreFiles::Standard,
        exclude_git_dir: true,
    };

    const EXTRA_TREE: Depth = Depth::Tree {
        ignore: IgnoreFiles::StandardAnd(".extra"),
        exclude_git_dir: true,
    };

    fn recursive() -> FakeWatcher {
        FakeWatcher {
            recursive: true,
            ..FakeWatcher::default()
        }
    }

    fn kinds(batch: &FsBatch, path: &Path) -> Vec<ChangeKind> {
        batch
            .changes
            .iter()
            .filter(|c| c.path == path)
            .map(|c| c.kind.clone())
            .collect()
    }

    #[test]
    fn a_flush_takes_in_a_held_removal_before_it_polls_the_parent() {
        let mut bench = Bench::new("flush-gone", Depth::Dir, &["p/c"]);
        bench.unsubscribe(1);
        bench.hub.set_budget(1);
        let child = bench.subscribe_at(2, "p/c", Depth::Dir);
        let _parent = bench.subscribe_at(3, "p", Depth::Dir);
        let gone = bench.root.join("p/c");
        assert!(
            bench.hub.watches.polled.contains(&bench.root.join("p")),
            "the parent is polled"
        );
        fs::remove_dir(&gone).unwrap();
        let held = RawEvent::Gone {
            key: bench.key("p/c"),
        };
        bench.hub.watches.watcher.held.borrow_mut().push(held);
        bench.hub.begin();
        bench.hub.live.commands.fetch_add(1, Ordering::SeqCst);
        bench.hub.command(Command::Flush);
        bench.settle();
        let batches: Vec<FsBatch> = child.try_iter().collect();
        assert!(
            batches
                .iter()
                .any(|batch| kinds(batch, &gone).contains(&ChangeKind::Removed)),
            "the child's subscriber hears of its removal: {batches:?}"
        );
    }

    #[test]
    fn polls_go_on_while_files_are_deleted_without_a_pause() {
        let mut bench = Bench::with(recursive(), "poll-deletions", TREE, &["one", "two", "three"]);
        bench.unsubscribe(1);
        bench.hub.set_budget(1);
        let _busy = bench.subscribe_tree(2, "one");
        let polled = bench.subscribe_at(3, "two", Depth::Dir);
        let probe = bench.subscribe_at(4, "three", Depth::Shallow);
        assert_eq!(bench.watched(), ["one"]);
        let step = MOVE_WAIT / 2;
        let mut cookie = 0;
        for round in 0..4 {
            let made = bench.root.join(format!("two/{round}"));
            fs::write(&made, "").unwrap();
            let end = bench.clock.now() + POLL_INTERVAL + 2 * MOVE_WAIT + 2 * DEBOUNCE;
            while bench.clock.now() < end {
                cookie += 1;
                let gone = bench.path(
                    "one",
                    &format!("f{cookie}"),
                    EntryChange::MovedFrom,
                    false,
                    cookie,
                );
                bench.hub.os_events(vec![gone]);
                bench.hub.finish_turn();
                bench.clock.advance(step);
                bench.hub.finish_turn();
            }
            assert!(
                polled
                    .try_iter()
                    .any(|batch| kinds(&batch, &made) == [ChangeKind::Created]),
                "round {round}: the polled directory was listed"
            );
            assert!(
                probe.try_iter().any(|batch| batch.rescan),
                "round {round}: the probe was checked"
            );
        }
    }

    #[test]
    fn activity_in_a_watched_child_does_not_hold_its_parents_listing() {
        let mut b = Bench::new("busy-child", Depth::Dir, &["p/c"]);
        b.unsubscribe(1);
        b.hub.set_budget(1);
        let _child = b.subscribe_at(2, "p/c", Depth::Dir);
        let parent = b.subscribe_at(3, "p", Depth::Dir);
        let child = b.root.join("p/c");
        let sibling = b.root.join("p/file");
        fs::write(&sibling, "new").unwrap();
        let stamp = fs::metadata(&child).unwrap().modified().unwrap();
        crate::test_tools::set_modified(&child, stamp + Duration::from_secs(10)).unwrap();
        let busy = b.entry("p/c", "build", EntryChange::Modified, 0);
        b.hub.watches.watcher.queue.borrow_mut().push(busy);
        b.clock.advance(POLL_INTERVAL);
        b.hub.finish_turn();
        assert!(b.hub.held_listings.is_empty());
        b.settle();
        let batch = parent.try_recv().unwrap();
        assert_eq!(kinds(&batch, &sibling), [ChangeKind::Created]);
        assert_eq!(kinds(&batch, &child), [ChangeKind::Modified]);
    }

    #[test]
    fn a_child_move_survives_a_new_or_promoted_parent_watch() {
        for (queued, parent_first) in [(false, true), (true, true), (false, false), (true, false)] {
            let mut bench = Bench::new("promote-replaced", Depth::Dir, &["p/c", "other"]);
            bench.unsubscribe(1);
            bench.hub.set_budget(2);
            let child = bench.subscribe_at(2, "p/c", Depth::Dir);
            let _other = bench.subscribe_at(3, "other", Depth::Dir);
            let subscribe_parent = |bench: &mut Bench| {
                let spec = WatchSpec {
                    root: bench.root.join("p"),
                    depth: Depth::Dir,
                    filter: None,
                    debounce: DEBOUNCE,
                    max_latency: DEBOUNCE,
                };
                let (tx, batches) = mpsc::channel();
                let sink = Arc::new(move |batch| tx.send(batch).unwrap());
                bench.hub.subscribe(4, spec, sink, Arc::new(SubFlags::default()));
                batches
            };
            let early = parent_first.then(|| subscribe_parent(&mut bench));
            bench.settle();
            if let Some(batches) = &early {
                assert!(batches.try_recv().unwrap().rescan);
            }
            assert_eq!(bench.watched(), ["other", "p/c"]);

            let replaced = bench.root.join("p/c");
            fs::rename(&replaced, bench.root.join("away")).unwrap();
            fs::create_dir(&replaced).unwrap();
            fs::write(replaced.join("new"), "").unwrap();
            let moved = RawEvent::MovedSelf {
                key: bench.key("p/c"),
            };
            if queued {
                bench.hub.watches.watcher.queue.borrow_mut().push(moved);
            } else {
                let unrelated = bench.entry("other", "a", EntryChange::MovedFrom, 7);
                bench.hub.os_events(vec![unrelated, moved]);
            }
            if queued && !parent_first {
                bench.hub.set_budget(3);
            }
            let parent = early.unwrap_or_else(|| subscribe_parent(&mut bench));
            bench.hub.next_poll = Some(bench.clock.now());
            bench.hub.set_budget(3);
            bench.turn();
            bench.hub.drain_events();
            bench.settle();
            let case = format!("queued: {queued}, parent first: {parent_first}");
            assert_eq!(bench.watched(), ["other", "p", "p/c"], "{case}");
            assert!(
                child.try_iter().any(|batch| batch.rescan),
                "{case}: the child's subscriber reads the new directory"
            );
            if parent_first {
                let batches: Vec<_> = parent.try_iter().collect();
                let heard: Vec<_> = batches.iter().flat_map(|batch| kinds(batch, &replaced)).collect();
                assert_eq!(heard, [ChangeKind::Removed, ChangeKind::Modified], "{case}");
            }
        }
    }

    #[test]
    fn a_file_moved_out_and_made_again_is_removed_before_it_is_created() {
        let mut bench = Bench::new("move-out", Depth::Dir, &[]);
        let file = bench.root.join("a.txt");
        let events = vec![
            bench.entry("", "a.txt", EntryChange::MovedFrom, 7),
            bench.entry("", "a.txt", EntryChange::Created, 0),
            bench.entry("", "a.txt", EntryChange::Modified, 0),
        ];
        bench.hub.os_events(events);
        let batch = bench.batch();
        assert_eq!(
            kinds(&batch, &file),
            [ChangeKind::Removed, ChangeKind::Created, ChangeKind::Modified]
        );

        let events = vec![
            bench.entry("", ".b.tmp", EntryChange::MovedFrom, 9),
            bench.entry("", "b.txt", EntryChange::MovedTo, 9),
            bench.entry("", ".d.tmp", EntryChange::MovedFrom, 10),
        ];
        bench.hub.os_events(events);
        bench.hub.finish_turn();
        let events = vec![
            bench.entry("", "d.txt", EntryChange::MovedTo, 10),
            bench.entry("", "c.txt", EntryChange::MovedFrom, 11),
        ];
        bench.hub.os_events(events);
        let batch = bench.batch();
        let renamed = |from: &str, to: &str| {
            let from = bench.root.join(from);
            (
                kinds(&batch, &bench.root.join(to)),
                [ChangeKind::Renamed { from }],
            )
        };
        let (b, expected) = renamed(".b.tmp", "b.txt");
        assert_eq!(b, expected);
        let (d, expected) = renamed(".d.tmp", "d.txt");
        assert_eq!(d, expected);
        assert_eq!(kinds(&batch, &bench.root.join("c.txt")), [ChangeKind::Removed]);
    }

    #[test]
    fn a_delay_between_consecutive_windows_reads_keeps_a_rename_delivered_in_one_turn() {
        use crate::watch::windows::{Pairing, tests::split_rename, translate};

        let mut bench = Bench::with(recursive(), "windows-rename", TREE, &[]);
        let key = bench.key("");
        let [old, new] = split_rename("old.png", "new.png");
        let mut events = Vec::new();
        let mut pairing = Pairing::default();
        translate(key, &old, &mut pairing, bench.clock.now(), &mut events);
        bench.clock.advance(MOVE_WAIT * 2);
        translate(key, &new, &mut pairing, bench.clock.now(), &mut events);
        bench.hub.os_events(events);
        let batch = bench.batch();
        let from = bench.root.join("old.png");
        assert!(kinds(&batch, &from).is_empty());
        assert_eq!(
            kinds(&batch, &bench.root.join("new.png")),
            [ChangeKind::Renamed { from }]
        );
    }

    #[test]
    fn a_split_directory_rename_pairs_across_other_events_and_a_late_wake() {
        let mut bench = Bench::new("split-rename", TREE, &["old"]);
        let old = bench.root.join("old");
        let new = bench.root.join("new");
        fs::rename(&old, &new).unwrap();
        let key = bench.key("");
        let half = |name: &str, change| RawEvent::Entry {
            key,
            name: OsString::from(name),
            change,
            is_dir: true,
            cookie: 7,
        };
        let unrelated = bench.entry("", "other", EntryChange::Created, 0);
        bench
            .hub
            .os_events(vec![half("old", EntryChange::MovedFrom), unrelated]);
        bench.hub.finish_turn();
        bench
            .hub
            .watches
            .watcher
            .queue
            .borrow_mut()
            .push(half("new", EntryChange::MovedTo));
        bench.clock.advance(MOVE_WAIT);
        bench.hub.finish_turn();
        let batch = bench.batch();
        assert!(kinds(&batch, &old).is_empty());
        assert_eq!(kinds(&batch, &new), [ChangeKind::Renamed { from: old }]);
        assert_eq!(kinds(&batch, &bench.root.join("other")), [ChangeKind::Created]);
        assert_eq!(bench.watched(), ["", "new"]);
    }

    #[test]
    fn dropping_a_tree_during_setup_releases_only_its_own_watches() {
        let mut bench = Bench::new("dropped-walk", Depth::Dir, &["a/deep", "b/deep"]);
        let flags = Arc::new(SubFlags::default());
        let spec = WatchSpec {
            depth: TREE,
            ..bench.hub.subs[&1].spec.clone()
        };
        let handle = crate::watch::WatchSub {
            hub: std::sync::Weak::new(),
            id: 2,
            flags: Arc::clone(&flags),
        };
        // The root is shared, so the first child triggers the drop.
        bench.hub.watches.watcher.drop_on_add.set(Some(handle));
        bench.hub.subscribe(2, spec, Arc::new(|_| {}), flags);
        assert_eq!(bench.hub.watches.watcher.keys.borrow().len(), 2);
        assert_eq!(bench.watched(), [""]);
        assert_eq!(bench.hub.watches.users(&bench.root), [1]);
        bench.unsubscribe(2);
        assert_eq!(bench.watched(), [""]);
    }

    #[test]
    fn identical_listings_do_not_hide_a_new_root_on_poll_or_promotion() {
        for promote in [false, true] {
            let mut b = Bench::new("polled-root", Depth::Dir, &["sub"]);
            b.unsubscribe(1);
            b.hub.set_budget(0);
            let batches = b.subscribe_tree(2, "sub");
            let sub = b.root.join("sub");
            fs::rename(&sub, b.root.join("away")).unwrap();
            fs::create_dir(&sub).unwrap();
            if promote {
                b.hub.set_budget(1);
            } else {
                b.clock.advance(POLL_INTERVAL);
            }
            b.settle();
            assert!(batches.try_recv().unwrap().rescan);
            assert_eq!(b.hub.watches.is_watched(&sub), promote);
        }
    }

    #[test]
    fn a_lower_budget_checks_changes_already_in_the_first_poll() {
        let mut b = Bench::new("lower-budget", TREE, &["deep"]);
        let top = b.subscribe_at(2, "", Depth::Dir);
        let first = b.entry("deep", "first", EntryChange::MovedFrom, 1);
        b.hub.os_events(vec![first]);
        let second = b.entry("deep", "second", EntryChange::MovedFrom, 2);
        let queued = b.entry("deep", "file", EntryChange::Modified, 0);
        let file = b.root.join("deep/file");
        fs::write(&file, "changed").unwrap();
        b.hub.watches.watcher.held.borrow_mut().extend([second, queued]);
        let child = b.root.join("deep/new");
        fs::create_dir(&child).unwrap();
        b.hub.set_budget(1);
        let batch = b.batch();
        assert_eq!(kinds(&batch, &file), [ChangeKind::Modified]);
        assert!(batch.rescan);
        assert!(b.hub.subs[&1].flags.missed_writes.load(Ordering::Relaxed));
        assert!(!b.hub.subs[&2].flags.missed_writes.load(Ordering::Relaxed));
        assert!(b.hub.watches.polled.contains(&child));
        assert!(top.try_recv().is_err(), "the root kept its watch");
    }

    #[test]
    fn a_failed_reader_rescans_missed_changes_and_polls_new_subtrees() {
        let mut b = Bench::new("failed-reader", TREE, &[]);
        let child = b.root.join("new/sub");
        fs::write(b.root.join("missed"), "x").unwrap();
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("inside"), "x").unwrap();
        b.hub.reader_failed();
        assert!(b.batch().rescan);
        assert!(b.hub.watches.polled.contains(&child));
        let later = child.join("later");
        fs::write(&later, "y").unwrap();
        b.clock.advance(POLL_INTERVAL);
        assert!(b.batch().changes.iter().any(|change| change.path == later));
    }

    #[test]
    fn a_failed_lookup_keeps_descendants_until_a_poll_can_walk_them() {
        use crate::test_tools::{mode, set_mode};

        for switch_to_polling in [false, true] {
            let mut b = Bench::new("walk-denied", TREE, &["p/c/deep"]);
            let parent = b.root.join("p");
            let child = parent.join("c");
            let Some(original) = mode(&parent).unwrap() else {
                return;
            };
            // Names can be listed but looking up a child requires search permission.
            set_mode(&parent, 0o400).unwrap();
            let denied = fs::symlink_metadata(&child).is_err();
            b.hub.os_events(vec![RawEvent::Overflow]);
            b.settle();
            if switch_to_polling {
                b.hub.set_budget(1);
                b.settle();
            }
            set_mode(&parent, original).unwrap();
            if !denied {
                return;
            }
            let deep = child.join("deep");
            assert!(b.hub.watches.dirs.contains_key(&deep));
            assert_eq!(b.hub.watches.is_watched(&deep), !switch_to_polling);
            let missed = child.join("missed");
            fs::create_dir(&missed).unwrap();
            b.hub.set_budget(DEFAULT_MAX_WATCHES);
            b.clock.advance(POLL_INTERVAL);
            b.settle();
            assert!(b.hub.watches.is_watched(&missed));
            assert!(b.hub.watches.retry.is_empty());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_move_with_an_unreadable_parent_stops_reporting_under_the_old_name() {
        let mut b = Bench::new("move-denied", Depth::Dir, &["p/c"]);
        b.unsubscribe(1);
        let batches = b.subscribe_tree(2, "p/c");
        let parent = b.root.join("p");
        let child = parent.join("c");
        fs::rename(&parent, b.root.join("away")).unwrap();
        // A link loop makes the lookup fail even for a privileged test process.
        if !crate::test_tools::symlink_or_skip("p", &parent) {
            return;
        }
        let moved = RawEvent::MovedSelf { key: b.key("p/c") };
        let stale = b.entry("p/c", "old", EntryChange::Created, 0);
        b.hub.os_events(vec![moved, stale]);
        b.settle();
        assert!(b.hub.watches.polled.contains(&child));
        assert!(batches.try_iter().all(|batch| batch.changes.is_empty()));
        fs::remove_file(&parent).unwrap();
        fs::create_dir_all(child.join("new")).unwrap();
        b.clock.advance(POLL_INTERVAL);
        b.settle();
        assert!(batches.try_recv().unwrap().rescan);
        assert!(b.hub.watches.is_watched(&child.join("new")));
    }

    #[test]
    fn a_failed_poll_keeps_the_last_listing_and_follows_new_subdirectories() {
        use crate::test_tools::{mode, set_mode};

        let mut bench = Bench::new("poll-retry", TREE, &["child"]);
        let child = bench.root.join("child");
        let Some(original) = mode(&child).unwrap() else {
            return;
        };
        let file = child.join("file");
        fs::write(&file, "old").unwrap();
        bench.hub.set_budget(1);
        assert!(bench.batch().rescan);

        fs::write(&file, "longer").unwrap();
        fs::create_dir(child.join("new")).unwrap();
        set_mode(&child, 0).unwrap();
        let denied = fs::read_dir(&child).is_err();
        bench.clock.advance(POLL_INTERVAL);
        bench.hub.finish_turn();
        bench.hub.set_budget(2);
        set_mode(&child, original).unwrap();
        if !denied {
            return;
        }
        assert!(bench.hub.watches.polled.contains(&child));
        assert!(!bench.hub.held_promotion, "retry on the next poll");
        bench.hub.set_budget(1);
        bench.settle();
        assert!(bench.batches.try_recv().is_err(), "no false removal");
        bench.clock.advance(POLL_INTERVAL);
        let batch = bench.batch();
        assert_eq!(kinds(&batch, &file), [ChangeKind::Modified]);
        assert_eq!(kinds(&batch, &child.join("new")), [ChangeKind::Created]);

        let later = child.join("new/later");
        fs::write(&later, "").unwrap();
        bench.clock.advance(POLL_INTERVAL);
        assert_eq!(kinds(&bench.batch(), &later), [ChangeKind::Created]);
    }

    #[test]
    fn a_polled_tree_reloads_an_extra_ignore_file_even_when_it_hides_itself() {
        let mut bench = Bench::new("polled-extra", EXTRA_TREE, &["gen/deep"]);
        bench.hub.set_budget(0);
        assert!(bench.batch().rescan);
        let deep = bench.root.join("gen/deep");
        let rules = bench.root.join(".extra");
        assert!(bench.hub.watches.polled.contains(&deep));

        fs::write(&rules, ".extra\ngen/\n").unwrap();
        bench.clock.advance(POLL_INTERVAL);
        assert!(bench.batch().rescan);
        assert!(!bench.hub.watches.dirs.contains_key(&deep));

        fs::write(&rules, "").unwrap();
        bench.clock.advance(POLL_INTERVAL);
        assert!(bench.batch().rescan);
        assert!(bench.hub.watches.polled.contains(&deep));
    }

    #[test]
    fn a_loss_still_queued_when_its_watch_ends_reaches_the_directories_it_covered() {
        let mut bench = Bench::with(
            recursive(),
            "rescan-ended",
            Depth::Dir,
            &["one/src", "one/docs", "two"],
        );
        bench.unsubscribe(1);
        let one = bench.subscribe_tree(2, "one");
        let src = bench.subscribe_at(3, "one/src", Depth::Dir);
        let docs = bench.subscribe_at(4, "one/docs", Depth::Dir);
        let two = bench.subscribe_tree(5, "two");
        assert_eq!(bench.watched(), ["one", "two"], "`one` covers `src` and `docs`");
        let key = bench.key("one");
        let lost = |rel: &str| RawEvent::Rescan {
            key,
            rel: PathBuf::from(rel),
        };
        bench.unsubscribe(2);
        assert_eq!(bench.watched(), ["one/docs", "one/src", "two"]);
        for (rel, reaches_docs) in [("", true), ("src", false)] {
            bench.hub.os_events(vec![lost(rel)]);
            bench.settle();
            assert!(src.try_recv().unwrap().rescan, "{rel}");
            assert!(src.try_recv().is_err(), "{rel}");
            assert_eq!(docs.try_recv().is_ok(), reaches_docs, "{rel}");
            assert!(two.try_recv().is_err(), "{rel}: another tree lost nothing");
        }
        assert!(one.try_recv().is_err());

        bench.hub.watches.retired.clear();
        bench.hub.os_events(vec![lost("")]);
        bench.settle();
        for batches in [&src, &docs, &two] {
            assert!(batches.try_recv().unwrap().rescan);
        }
    }

    #[test]
    fn a_move_before_lost_events_never_pairs_with_one_after_them() {
        let mut bench = Bench::with(recursive(), "rescan-move", TREE, &["kept", ".git"]);
        // The watch reuses cookie 1 after losing events.
        bench.hub.os_events(vec![
            bench.path("", "kept/old", EntryChange::MovedFrom, false, 1),
            bench.path("", ".git/old", EntryChange::MovedTo, false, 1),
            RawEvent::Rescan {
                key: bench.key(""),
                rel: PathBuf::new(),
            },
            bench.path("", "kept/a", EntryChange::MovedFrom, false, 1),
            bench.path("", "kept/b", EntryChange::MovedTo, false, 1),
        ]);
        let batch = bench.batch();
        assert!(batch.rescan);
        assert_eq!(kinds(&batch, &bench.root.join("kept/old")), [ChangeKind::Removed]);
        assert_eq!(
            kinds(&batch, &bench.root.join("kept/b")),
            [ChangeKind::Renamed {
                from: bench.root.join("kept/a")
            }]
        );
    }

    #[test]
    fn all_subscriptions_of_a_root_that_moved_away_take_in_its_replacement() {
        for lost in [false, true] {
            let mut bench = Bench::new("shared-root", TREE, &["src"]);
            let second = bench.subscribe_at(2, "", Depth::Dir);
            let below = bench.subscribe_at(3, "src", Depth::Dir);
            let away = bench.root.with_extension("away");
            let _ = fs::remove_dir_all(&away);
            fs::rename(&bench.root, &away).unwrap();
            let event = if lost {
                RawEvent::Overflow
            } else {
                RawEvent::MovedSelf { key: bench.key("") }
            };
            bench.hub.os_events(vec![event]);
            bench.settle();
            assert!(bench.watched().is_empty(), "lost: {lost}: {:?}", bench.watched());
            for batches in [&bench.batches, &second, &below] {
                batches.try_iter().for_each(drop);
            }
            fs::create_dir_all(bench.root.join("src")).unwrap();
            bench.clock.advance(POLL_INTERVAL);
            bench.settle();
            fs::remove_dir_all(&away).unwrap();
            assert_eq!(bench.watched(), ["", "src"], "lost: {lost}");
            for batches in [&bench.batches, &second, &below] {
                assert!(batches.try_recv().unwrap().rescan, "lost: {lost}");
            }
        }
    }

    #[test]
    fn a_departure_above_a_covered_root_rescans_its_files() {
        for change in [EntryChange::Removed, EntryChange::MovedFrom] {
            let mut b = Bench::with(recursive(), "departure-gap", Depth::Dir, &["a/b/src"]);
            let nested = b.subscribe_at(2, "a/b/src", Depth::Dir);
            assert_eq!(b.watched(), [""]);
            fs::rename(b.root.join("a/b"), b.root.join("away")).unwrap();
            let departure = b.path("", "a/b", change, true, 0);
            b.hub.os_events(vec![departure]);
            b.settle();
            assert!(nested.try_recv().unwrap().rescan);
            assert!(b.batches.try_recv().is_err());
        }
    }

    #[test]
    fn an_arrival_above_a_covered_root_crosses_untracked_directories() {
        let mut b = Bench::with(recursive(), "arrival-gap", Depth::Dir, &["a/b/src/old"]);
        let nested = b.subscribe_tree(2, "a/b/src");
        assert_eq!(b.watched(), [""]);
        fs::rename(b.root.join("a/b"), b.root.join("away")).unwrap();
        let new = b.root.join("a/b/src/new");
        fs::create_dir_all(&new).unwrap();
        let arrival = b.path("", "a/b", EntryChange::Created, true, 0);
        b.hub.os_events(vec![arrival]);
        b.settle();
        assert!(nested.try_recv().unwrap().rescan);
        assert!(!b.hub.watches.dirs.contains_key(&b.root.join("a/b/src/old")));
        assert_eq!(b.hub.watches.reporter(&new), Some(b.key("")));
        assert!(b.batches.try_recv().is_err());
    }

    #[test]
    fn a_coalesced_arrival_invalidates_old_descendants_for_every_tree() {
        for change in [EntryChange::Created, EntryChange::MovedTo] {
            let mut b = Bench::with(recursive(), "arrival", TREE, &["sub/old", ".git"]);
            let nested = b.subscribe_tree(2, "sub");
            let sub = b.root.join("sub");
            fs::write(sub.join("old/gone.rs"), "").unwrap();
            fs::rename(&sub, b.root.join(".git/away")).unwrap();
            fs::create_dir_all(sub.join("new")).unwrap();
            let added = sub.join("new/added.rs");
            fs::write(&added, "").unwrap();
            let arrival = b.path("", "sub", change, true, 9);
            b.hub.os_events(vec![arrival.clone()]);
            let batch = b.batch();
            assert!(batch.rescan && nested.try_recv().unwrap().rescan);
            assert_eq!(kinds(&batch, &added), [ChangeKind::Created]);
            assert!(!b.hub.watches.dirs.contains_key(&sub.join("old")));
            assert!(b.hub.watches.is_watched(&sub.join("new")));

            b.hub.os_events(vec![arrival]);
            assert!(!b.batch().rescan, "the same directory is still there");
        }
    }

    #[test]
    fn a_directory_moved_into_anothers_place_brings_its_own_ignore_rules() {
        let mut bench = Bench::new("dir-replaced", IGNORING_TREE, &["sub/gen"]);
        fs::write(bench.root.join("sub/.ignore"), "gen/\n").unwrap();
        let written = bench.entry("sub", ".ignore", EntryChange::Created, 0);
        bench.hub.os_events(vec![written]);
        assert!(bench.batch().rescan);
        assert!(!bench.hub.watches.dirs.contains_key(&bench.root.join("sub/gen")));
        fs::remove_dir_all(bench.root.join("sub")).unwrap();
        fs::create_dir_all(bench.root.join("sub/gen")).unwrap();
        let key = bench.key("");
        let half = |change, cookie| RawEvent::Entry {
            key,
            name: OsString::from("sub"),
            change,
            is_dir: true,
            cookie,
        };
        // Different cookies model two moves, one out of the tree and another in.
        bench.hub.os_events(vec![
            half(EntryChange::MovedFrom, 1),
            half(EntryChange::MovedTo, 2),
        ]);
        bench.settle();
        assert!(bench.hub.watches.dirs.contains_key(&bench.root.join("sub/gen")));
    }
}
