// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Visible scopes refresh immediately unless a slow scan needs a pause between changes.
//! Hidden status can refresh after a quiet period. Other hidden scopes stay stale until shown.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ned_platform::fs::Stat;
use ned_platform::fs::local::stat_of;
use ned_platform::watch::{ChangeKind, FsChange};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct Scopes: u16 {
        /// Includes the branch's upstream and push target.
        const HEAD = 1;
        /// `git status`: the files, the branch's ahead/behind counts, the number of stashes.
        const STATUS = 1 << 1;
        const UNSTAGED = 1 << 2;
        const STAGED = 1 << 3;
        const HEADER_REFS = 1 << 4;
        /// Commits ahead of the upstream, or recent commits when that range is empty.
        const LOCAL_COMMITS = 1 << 5;
        const STASHES = 1 << 6;
        const SEQUENCE = 1 << 7;
        const TAGS = 1 << 8;
        const UPSTREAM_IN = 1 << 9;
        const PUSH_OUT = 1 << 10;
        const PUSH_IN = 1 << 11;
    }
}

impl Scopes {
    pub(crate) const COUNT: usize = Self::all().bits().count_ones() as usize;
    pub const REFS: Self = Self::HEADER_REFS.union(Self::TAGS);
    pub const LOGS: Self = Self::LOCAL_COMMITS
        .union(Self::UPSTREAM_IN)
        .union(Self::PUSH_OUT)
        .union(Self::PUSH_IN);

    pub const STATUS_BUFFER: Scopes = Scopes::all();

    pub const STAGING_BUFFER: Scopes = Scopes::HEAD
        .union(Scopes::STATUS)
        .union(Scopes::UNSTAGED)
        .union(Scopes::STAGED)
        .union(Scopes::REFS);

    pub const MODE_LINE: Scopes = Scopes::HEAD;

    pub const LOG_BUFFER: Scopes = Scopes::HEAD.union(Scopes::REFS);

    /// A config change can also hide or reveal a dirty submodule in the worktree diff.
    pub(super) const CONFIG_CHANGE: Scopes = Scopes::HEAD
        .union(Scopes::STATUS)
        .union(Scopes::UNSTAGED)
        .union(Scopes::REFS)
        .union(Scopes::LOGS);

    /// Requires a single scope. Only the lowest set bit counts.
    pub(super) fn slot(self) -> usize {
        self.bits().trailing_zeros() as usize
    }
}

pub(super) const WORKTREE: Scopes = Scopes::STATUS.union(Scopes::UNSTAGED);

/// Bound the wait for a local write or another process's `index.lock`.
pub(crate) const BUSY_HOLD: Duration = Duration::from_secs(1);

const HIDDEN_QUIET: Duration = Duration::from_millis(1500);

/// A section without rows yet shows progress sooner than a refresh of existing rows.
const INITIAL_INDICATOR_DELAY: Duration = Duration::from_millis(100);
pub(crate) const REFRESH_INDICATOR_DELAY: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Meaning {
    pub scopes: Scopes,
    /// `index.lock` appeared (`Some(true)`) or went away (`Some(false)`).
    pub lock: Option<bool>,
    /// Tag changes invalidate `describe` even when `HEAD` stays put.
    pub tags: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PathMap {
    worktree: PathBuf,
    git_dir: PathBuf,
    common_dir: PathBuf,
}

impl PathMap {
    pub fn new(worktree: PathBuf, git_dir: PathBuf, common_dir: PathBuf) -> Self {
        Self {
            worktree,
            git_dir,
            common_dir,
        }
    }

    pub fn meaning(&self, change: &FsChange) -> Meaning {
        let mut meaning = self.path_meaning(&change.path, &change.kind);
        if let ChangeKind::Renamed { from } = &change.kind {
            let old = self.path_meaning(from, &ChangeKind::Removed);
            meaning.scopes |= old.scopes;
            meaning.lock = meaning.lock.or(old.lock);
            meaning.tags |= old.tags;
        }
        meaning
    }

    pub fn path_meaning(&self, path: &Path, kind: &ChangeKind) -> Meaning {
        if let Ok(rest) = path.strip_prefix(&self.git_dir) {
            if rest == Path::new("index.lock") {
                return Meaning {
                    lock: Some(!matches!(kind, ChangeKind::Removed)),
                    ..Meaning::default()
                };
            }
            let scopes = git_dir_scopes(rest);
            if !scopes.is_empty() || self.git_dir != self.common_dir {
                return Meaning {
                    scopes,
                    ..Meaning::default()
                };
            }
        }
        if let Ok(rest) = path.strip_prefix(&self.common_dir) {
            return Meaning {
                scopes: common_dir_scopes(rest),
                lock: None,
                tags: rest.starts_with("refs/tags") || rest == Path::new("packed-refs"),
            };
        }
        if path.starts_with(&self.worktree) {
            return Meaning {
                scopes: WORKTREE,
                ..Meaning::default()
            };
        }
        Meaning::default()
    }
}

fn git_dir_scopes(rest: &Path) -> Scopes {
    let Some(first) = rest.components().next().and_then(|c| c.as_os_str().to_str()) else {
        return Scopes::empty();
    };
    if is_lock(rest) {
        return Scopes::empty();
    }
    match first {
        // Rebase progress moves the index and `HEAD`, so sequencer directories need no watches.
        "index" => Scopes::STATUS | Scopes::UNSTAGED | Scopes::STAGED | Scopes::SEQUENCE,
        "HEAD" => {
            Scopes::HEAD | Scopes::STATUS | Scopes::STAGED | Scopes::REFS | Scopes::LOGS | Scopes::SEQUENCE
        }
        "FETCH_HEAD" => Scopes::STATUS | Scopes::REFS | Scopes::LOGS,
        "MERGE_HEAD" | "CHERRY_PICK_HEAD" | "REVERT_HEAD" | "BISECT_LOG" | "AUTO_MERGE" | "rebase-merge"
        | "rebase-apply" | "sequencer" => Scopes::SEQUENCE | Scopes::STATUS,
        _ => Scopes::empty(),
    }
}

fn common_dir_scopes(rest: &Path) -> Scopes {
    if is_lock(rest) {
        return Scopes::empty();
    }
    let mut parts = rest.components().filter_map(|c| c.as_os_str().to_str());
    let branch_moved = Scopes::HEAD | Scopes::STATUS | Scopes::STAGED | Scopes::REFS | Scopes::LOGS;
    match (parts.next(), parts.next()) {
        (Some("packed-refs"), _) => branch_moved | Scopes::STASHES,
        (Some("config"), None) => Scopes::CONFIG_CHANGE,
        (Some("FETCH_HEAD"), None) => Scopes::STATUS | Scopes::REFS | Scopes::LOGS,
        (Some("refs"), Some("heads")) => branch_moved,
        (Some("refs"), Some("remotes")) => Scopes::STATUS | Scopes::REFS | Scopes::LOGS,
        (Some("refs"), Some("tags")) => Scopes::HEAD | Scopes::REFS,
        (Some("refs"), Some("stash")) | (Some("logs"), Some("refs")) if rest.ends_with("stash") => {
            Scopes::STASHES | Scopes::STATUS
        }
        _ => Scopes::empty(),
    }
}

fn is_lock(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "lock")
}

pub(crate) fn stamp(path: &Path) -> Option<Stat> {
    std::fs::symlink_metadata(path).ok().map(|m| stat_of(&m))
}

/// Ignore watch events whose metadata matches a published or running read of the same scopes.
#[derive(Debug, Default)]
pub(crate) struct Stamps {
    seen: HashMap<PathBuf, (Option<Stat>, Scopes)>,
    running: HashMap<u64, Started>,
}

#[derive(Debug)]
struct Started {
    scopes: Scopes,
    files: Vec<(PathBuf, Option<Stat>)>,
}

impl Stamps {
    fn record(
        seen: &mut HashMap<PathBuf, (Option<Stat>, Scopes)>,
        path: &Path,
        stat: &Option<Stat>,
        scopes: Scopes,
    ) {
        match seen.get_mut(path) {
            Some((old, covered)) if old == stat => *covered |= scopes,
            _ => {
                seen.insert(path.to_owned(), (stat.clone(), scopes));
            }
        }
    }

    /// The read's initial stamps replace any provisional index stamp from the write lane.
    pub fn started(&mut self, ticket: u64, scopes: Scopes, files: Vec<(PathBuf, Option<Stat>)>) {
        self.running.insert(ticket, Started { scopes, files });
    }

    /// Keep the initial stamps when resolving HEAD reveals additional refs.
    pub fn add_refs(&mut self, ticket: u64, files: Vec<(PathBuf, Option<Stat>)>) {
        if let Some(started) = self.running.get_mut(&ticket) {
            started.files.extend(files);
        }
    }

    /// Release the finished scopes of a shared read. Only successful outputs explain subsequent changes.
    pub fn finished(&mut self, ticket: u64, finished: Scopes, published: Scopes) {
        if let Some(started) = self.running.get_mut(&ticket) {
            started.scopes -= finished;
            if !published.is_empty() {
                for (path, stat) in &started.files {
                    Self::record(&mut self.seen, path, stat, published);
                }
            }
            if started.scopes.is_empty() {
                self.running.remove(&ticket);
            }
        }
    }

    pub fn forget(&mut self, ticket: u64) {
        self.running.remove(&ticket);
    }

    /// The parts that already reflect `path` as it is now (`now`), or that a running refresh will.
    pub fn explained(&self, path: &Path, now: &Option<Stat>) -> Scopes {
        let published = match self.seen.get(path) {
            Some((seen, scopes)) if seen == now => *scopes,
            _ => Scopes::empty(),
        };
        // A path can return to its previous state (for example, a loose ref added
        // then removed). The running read will replace the published one.
        self.running.values().fold(published, |all, started| {
            match started.files.iter().find(|(p, _)| p == path) {
                Some((_, stat)) if stat == now => all | started.scopes,
                Some(_) => all - started.scopes,
                None => all,
            }
        })
    }
}

#[derive(Debug, Default)]
pub(crate) struct Planner {
    interest: [u32; Scopes::COUNT],
    hidden_status_count: usize,
    hidden_due: Scopes,
    hidden_after: Option<Instant>,
    scan_after: Option<Instant>,
    stale: Scopes,
    dirty: Scopes,
    /// Explicit requests keep their place even when the last window goes away.
    requested: Scopes,
    running: Scopes,
    /// Read these scopes together before the rest of a write's refresh.
    first: Scopes,
    mark_at: [Option<Instant>; Scopes::COUNT],
    changed_while_running: Scopes,
    busy_since: Option<Instant>,
    /// The Write lane is occupied. Its reads resume at this deadline, upkeep only on exit.
    writing: Option<Instant>,
    held_until: Option<Instant>,
}

impl Planner {
    pub fn interested(&self) -> Scopes {
        Scopes::all()
            .iter()
            .filter(|s| self.interest[s.slot()] > 0)
            .fold(Scopes::empty(), |all, s| all | s)
    }

    pub fn follows_hidden_status(&self) -> bool {
        self.hidden_status_count != 0
    }

    pub fn want_hidden_status(&mut self, now: Instant) {
        self.hidden_status_count += 1;
        if self.hidden_status_count == 1 {
            self.defer_hidden(self.stale - self.interested(), now);
        }
    }

    pub fn unwant_hidden_status(&mut self) {
        self.hidden_status_count -= 1;
        if !self.follows_hidden_status() {
            self.hidden_due = Scopes::empty();
            self.hidden_after = None;
        }
    }

    fn defer_hidden(&mut self, scopes: Scopes, now: Instant) {
        if self.follows_hidden_status() && !scopes.is_empty() {
            self.hidden_due |= scopes;
            self.hidden_after = Some(now + HIDDEN_QUIET);
        }
    }

    pub fn stale(&self) -> Scopes {
        self.stale
    }

    pub fn want(&mut self, scopes: Scopes) {
        self.expedite(scopes);
        for scope in scopes.iter() {
            self.interest[scope.slot()] += 1;
        }
        self.hidden_due -= scopes;
        // A running read already covers new subscribers unless the part changed after it started.
        self.dirty |= (self.stale & scopes) - (self.running - self.changed_while_running);
    }

    pub fn unwant(&mut self, scopes: Scopes) {
        for scope in scopes.iter() {
            let count = &mut self.interest[scope.slot()];
            *count = count.saturating_sub(1);
        }
    }

    /// Changes during a read stay stale past its completion. Returns newly stale scopes.
    pub fn changed(&mut self, scopes: Scopes, now: Instant) -> Scopes {
        let shown = scopes & self.interested();
        self.dirty |= shown;
        let hidden = scopes - shown;
        self.defer_hidden(hidden, now);
        self.changed_while_running |= scopes & self.running;
        let newly_stale = hidden - self.stale;
        self.stale |= newly_stale;
        newly_stale
    }

    pub fn request(&mut self, scopes: Scopes) {
        self.expedite(scopes);
        self.requested |= scopes;
        self.hidden_due -= scopes;
        self.dirty |= scopes;
    }

    pub fn take_requests(&mut self, scopes: Scopes) -> Scopes {
        let requested = self.requested & scopes;
        self.requested -= scopes;
        requested
    }

    pub fn defer_unshown(&mut self) -> Scopes {
        let hidden = self.dirty - self.requested - self.interested();
        self.dirty -= hidden;
        self.first -= hidden;
        hidden
    }

    pub fn prioritize(&mut self, scopes: Scopes) {
        let shown = scopes & self.dirty;
        if !shown.is_empty() {
            self.first = shown;
        }
    }

    pub fn dirty(&self) -> Scopes {
        self.dirty
    }

    /// Includes work deferred until the worktree is quiet.
    pub fn queued(&self) -> Scopes {
        self.dirty | self.hidden_due
    }

    pub fn pending(&self) -> Scopes {
        self.dirty | self.running
    }

    pub fn slow(&self, now: Instant) -> Scopes {
        self.running
            .iter()
            .filter(|s| self.mark_at[s.slot()].is_some_and(|at| at <= now))
            .collect()
    }

    pub fn next_mark(&self, marked: Scopes) -> Option<Instant> {
        (self.running - marked)
            .iter()
            .filter_map(|s| self.mark_at[s.slot()])
            .min()
    }

    /// Leave as much time idle as a slow worktree read took. File events can
    /// arrive throughout the read, even before the hidden buffer's timer expires.
    pub fn scanned(&mut self, elapsed: Duration, now: Instant) {
        if elapsed >= REFRESH_INDICATOR_DELAY {
            self.scan_after = Some(now + elapsed);
        }
    }

    /// A visit, save or write needn't wait for the next automatic scan.
    pub fn expedite(&mut self, scopes: Scopes) {
        if scopes.intersects(WORKTREE) {
            self.scan_after = None;
        }
    }

    fn due(&self) -> Scopes {
        let due = self.dirty - self.running;
        if self.first.is_empty() {
            due
        } else {
            due & self.first
        }
    }

    pub fn take(&mut self, now: Instant, answered: Scopes) -> Option<Scopes> {
        if self.writing.is_some_and(|until| now < until) || self.waits_at(now) {
            return None;
        }
        let mut due = self.due();
        // Status and the unstaged diff publish separately. Keep a burst of file
        // events together even when one of the two reads finishes early.
        if !self.requested.intersects(WORKTREE)
            && (self.running.intersects(WORKTREE) || self.scan_after.is_some_and(|at| now < at))
        {
            due -= WORKTREE;
        }
        if due.is_empty() {
            return None;
        }
        self.hidden_due -= due;
        self.dirty -= due;
        self.running |= due;
        for scope in due.iter() {
            let delay = if answered.contains(scope) {
                REFRESH_INDICATOR_DELAY
            } else {
                INITIAL_INDICATOR_DELAY
            };
            self.mark_at[scope.slot()] = Some(now + delay);
        }
        Some(due)
    }

    fn hidden_waiting(&self) -> bool {
        !self.hidden_due.is_empty() && self.pending().is_empty()
    }

    pub fn hidden_ready(&self, now: Instant) -> bool {
        self.hidden_waiting()
            && !self.is_writing()
            && !self.waits_at(now)
            && (!self.hidden_due.intersects(WORKTREE) || self.scan_after.is_none_or(|at| now >= at))
            && self.hidden_after.is_some_and(|at| at <= now)
    }

    /// Start the hidden read once the actor has a permit and `hidden_ready` holds.
    pub fn take_hidden(&mut self) -> Scopes {
        self.mark_at.fill(None);
        self.running = std::mem::take(&mut self.hidden_due);
        self.running
    }

    /// Keep the last deadline so a preempted read can resume as soon as foreground work ends.
    pub fn yield_hidden(&mut self, scopes: Scopes) {
        self.running -= scopes;
        self.changed_while_running -= scopes;
        if self.follows_hidden_status() {
            self.hidden_due |= scopes & self.stale;
        }
    }

    fn waits_at(&self, now: Instant) -> bool {
        self.busy_since.is_some_and(|since| now < since + BUSY_HOLD)
            || self.held_until.is_some_and(|until| now < until)
    }

    /// Leave failures stale until the next change or request to avoid polling a broken repository.
    pub fn finished(&mut self, scopes: Scopes, fresh: bool) {
        self.running -= scopes;
        // Limit priority to one round so continuous changes cannot starve other scopes.
        self.first -= scopes;
        if fresh {
            let fresh = scopes - (self.changed_while_running | self.dirty);
            self.stale -= fresh;
            self.hidden_due -= fresh;
            self.stale |= scopes & self.changed_while_running;
        } else {
            self.stale |= scopes;
        }
        self.changed_while_running -= scopes;
    }

    pub fn superseded(&mut self, scopes: Scopes) {
        self.running -= scopes;
        self.changed_while_running -= scopes;
        self.dirty |= scopes;
    }

    pub fn set_busy(&mut self, busy: bool, now: Instant) {
        self.busy_since = busy.then(|| self.busy_since.unwrap_or(now));
    }

    pub fn hold(&mut self, until: Instant) {
        self.held_until = Some(until);
    }

    pub fn release(&mut self) {
        self.held_until = None;
    }

    /// When a delayed refresh becomes due. A slow writer also releases snapshot waiters.
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        if let Some(until) = self.writing.filter(|at| *at > now) {
            return Some(until);
        }
        let busy = self.busy_since.map(|since| since + BUSY_HOLD);
        let due = self.due();
        let (hidden, scan) = if !due.is_empty() {
            let delayed = WORKTREE.contains(due) && !self.requested.intersects(WORKTREE);
            (None, self.scan_after.filter(|_| delayed))
        } else if self.hidden_waiting() && !self.is_writing() {
            let scan = self.scan_after.filter(|_| self.hidden_due.intersects(WORKTREE));
            (self.hidden_after, scan)
        } else {
            return None;
        };
        [busy, self.held_until, hidden, scan]
            .into_iter()
            .flatten()
            .filter(|at| *at > now)
            .max()
    }

    pub fn is_busy(&self) -> bool {
        self.busy_since.is_some()
    }

    /// Defer reads briefly to coalesce them with the refresh at the end of a write.
    pub fn set_writing(&mut self, started: Option<Instant>) {
        self.writing = started.map(|at| at + BUSY_HOLD);
    }

    pub fn slow_write(&self, now: Instant) -> bool {
        self.writing.is_some_and(|until| now >= until)
    }

    pub fn is_writing(&self) -> bool {
        self.writing.is_some()
    }

    pub fn is_idle(&self) -> bool {
        self.running.is_empty() && self.queued().is_empty()
    }
}

/// A write is reconciled once a later refresh has read or failed each affected visible scope.
/// Hidden scopes do not delay reconciliation.
/// Writes are numbered in completion order.
#[derive(Debug, Default)]
pub(crate) struct Reconciler {
    pending: Vec<PendingWrite>,
    done: BTreeSet<u64>,
    prefix: u64,
}

#[derive(Debug)]
struct PendingWrite {
    write: u64,
    remaining: Scopes,
    /// The first refresh that can reflect it.
    after: u64,
}

impl Reconciler {
    pub fn wrote(&mut self, write: u64, shown: Scopes, after: u64) {
        if shown.is_empty() {
            self.done(write);
        } else {
            self.pending.push(PendingWrite {
                write,
                remaining: shown,
                after,
            });
        }
    }

    pub fn refreshed(&mut self, ticket: u64, scopes: Scopes) {
        self.settle(|write| {
            if ticket >= write.after {
                write.remaining -= scopes;
            }
        });
    }

    pub fn hidden(&mut self, scopes: Scopes) {
        self.settle(|write| write.remaining -= scopes);
    }

    pub fn awaiting(&self, scopes: Scopes) -> bool {
        self.pending.iter().any(|w| w.remaining.intersects(scopes))
    }

    /// Every write up to this number is reconciled.
    pub fn reconciled(&self) -> u64 {
        self.prefix
    }

    fn settle(&mut self, mut update: impl FnMut(&mut PendingWrite)) {
        let mut reconciled = Vec::new();
        self.pending.retain_mut(|write| {
            update(write);
            let left = !write.remaining.is_empty();
            if !left {
                reconciled.push(write.write);
            }
            left
        });
        for write in reconciled {
            self.done(write);
        }
    }

    fn done(&mut self, write: u64) {
        self.done.insert(write);
        while self.done.remove(&(self.prefix + 1)) {
            self.prefix += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, kind: ChangeKind) -> FsChange {
        FsChange {
            path: PathBuf::from(path),
            kind,
        }
    }

    #[test]
    fn linked_worktrees_split_their_git_directories() {
        let map = PathMap::new(
            "/wt".into(),
            "/main/.git/worktrees/wt".into(),
            "/main/.git".into(),
        );
        let scopes = |path: &str| map.meaning(&change(path, ChangeKind::Modified)).scopes;
        assert!(scopes("/main/.git/worktrees/wt/HEAD").contains(Scopes::HEAD));
        assert!(scopes("/main/.git/worktrees/wt/index").contains(Scopes::STAGED));
        assert!(scopes("/main/.git/refs/heads/main").contains(Scopes::REFS));
        assert_eq!(scopes("/main/.git/worktrees/wt/logs/HEAD"), Scopes::empty());
    }

    #[test]
    fn hidden_status_waits_for_the_last_save_and_for_foreground_work() {
        let mut planner = Planner::default();
        let mut now = Instant::now();
        let files = Scopes::STATUS | Scopes::UNSTAGED;
        planner.want_hidden_status(now);
        planner.want(Scopes::REFS);
        for _ in 0..50 {
            planner.changed(files, now);
            now += Duration::from_millis(100);
            assert!(!planner.hidden_ready(now));
        }
        let due = now - Duration::from_millis(100) + HIDDEN_QUIET;
        assert_eq!(planner.deadline(now), Some(due));
        assert!(!planner.hidden_ready(due - Duration::from_millis(1)));
        planner.changed(Scopes::REFS, due);
        assert!(!planner.hidden_ready(due));
        assert_eq!(planner.take(due, Scopes::all()), Some(Scopes::REFS));
        assert!(!planner.hidden_ready(due));
        planner.finished(Scopes::REFS, true);
        planner.set_writing(Some(due));
        assert!(!planner.hidden_ready(due));
        planner.set_writing(None);
        assert!(planner.hidden_ready(due));
        assert_eq!(planner.take_hidden(), files);
        planner.finished(files, true);
        planner.want(files);
        assert_eq!(planner.take(due, Scopes::all()), None);
        assert!(planner.is_idle());
    }

    #[test]
    fn a_failed_hidden_read_waits_for_another_change_or_a_visit() {
        let mut planner = Planner::default();
        let now = Instant::now();
        planner.want_hidden_status(now);
        planner.changed(Scopes::STATUS, now);
        let due = now + HIDDEN_QUIET;
        assert!(planner.hidden_ready(due));
        assert_eq!(planner.take_hidden(), Scopes::STATUS);
        planner.finished(Scopes::STATUS, false);
        assert!(planner.is_idle());
        assert!(!planner.hidden_ready(due + HIDDEN_QUIET));
        planner.want(Scopes::STATUS);
        assert_eq!(planner.take(due, Scopes::all()), Some(Scopes::STATUS));
    }

    #[test]
    fn changes_while_running_queue_one_more_refresh() {
        let now = Instant::now();
        let mut planner = Planner::default();
        planner.want(Scopes::STATUS_BUFFER);
        planner.changed(Scopes::STATUS | Scopes::UNSTAGED, now);
        let first = planner.take(now, Scopes::all()).unwrap();
        planner.changed(Scopes::UNSTAGED | Scopes::STAGED, now);
        assert_eq!(planner.pending(), first | Scopes::STAGED);
        assert_eq!(
            planner.take(now, Scopes::all()),
            Some(Scopes::STAGED),
            "UNSTAGED waits for its running refresh"
        );
        planner.finished(first, true);
        assert_eq!(planner.take(now, Scopes::all()), Some(Scopes::UNSTAGED));
        planner.superseded(Scopes::UNSTAGED);
        assert_eq!(
            planner.take(now, Scopes::all()),
            Some(Scopes::UNSTAGED),
            "a killed refresh runs again"
        );
        planner.finished(Scopes::STAGED, true);
        for _ in 0..3 {
            planner.changed(WORKTREE, now);
        }
        assert_eq!(planner.take(now, Scopes::all()), None);
        let elapsed = Duration::from_secs(2);
        let end = now + elapsed;
        planner.scanned(elapsed, end);
        planner.finished(Scopes::UNSTAGED, true);
        assert_eq!(planner.deadline(end), Some(end + elapsed));
        assert_eq!(planner.take(end, Scopes::all()), None);
        assert_eq!(planner.take(end + elapsed, Scopes::all()), Some(WORKTREE));
        planner.finished(WORKTREE, true);
        assert!(planner.is_idle());
    }

    #[test]
    fn a_log_request_leaves_the_worktree_scan_pending() {
        let now = Instant::now();
        let mut planner = Planner::default();
        planner.changed(Scopes::all(), now);
        planner.want(Scopes::LOG_BUFFER);
        planner.request(Scopes::LOGS);
        assert!(
            planner.stale().contains(Scopes::LOGS),
            "the requested logs are still stale"
        );
        assert_eq!(
            planner.take(now, Scopes::all()),
            Some(Scopes::LOG_BUFFER | Scopes::LOGS),
            "reading commits does not require a worktree scan"
        );
        planner.finished(Scopes::LOG_BUFFER | Scopes::LOGS, true);
        planner.request(Scopes::LOGS);
        assert_eq!(
            planner.take(now, Scopes::all()),
            Some(Scopes::LOGS),
            "only the requested parts run"
        );
    }

    #[test]
    fn a_deadline_lies_in_the_future_and_names_what_waits_for_time_only() {
        let now = Instant::now();
        let mut planner = Planner::default();
        planner.want(Scopes::STATUS_BUFFER);
        planner.set_busy(true, now);
        assert_eq!(planner.deadline(now), None, "nothing is due");
        planner.changed(Scopes::REFS, now);
        assert_eq!(planner.deadline(now), Some(now + BUSY_HOLD));
        let later = now + BUSY_HOLD + Duration::from_millis(1);
        assert_eq!(
            planner.deadline(later),
            None,
            "a passed deadline wakes nobody (the actor would spin)"
        );
        planner.set_writing(Some(now));
        assert_eq!(
            planner.deadline(now),
            Some(now + BUSY_HOLD),
            "a slow write releases readers"
        );
        assert!(planner.slow_write(later));
        assert!(planner.is_writing());
        planner.set_writing(None);
        planner.set_busy(false, now);
        planner.hold(now + Duration::from_millis(300));
        assert_eq!(planner.take(now, Scopes::all()), None, "held");
        assert_eq!(planner.deadline(now), Some(now + Duration::from_millis(300)));
        planner.release();
        assert_eq!(planner.take(now, Scopes::all()), Some(Scopes::REFS));
    }

    #[test]
    fn a_part_hidden_and_changed_during_its_refresh_stays_stale() {
        let now = Instant::now();
        let mut planner = Planner::default();
        planner.want(Scopes::STATUS_BUFFER);
        planner.changed(Scopes::STATUS | Scopes::UNSTAGED, now);
        let running = planner.take(now, Scopes::all()).unwrap();
        planner.unwant(Scopes::STATUS_BUFFER);
        assert_eq!(
            planner.changed(Scopes::UNSTAGED, now),
            Scopes::UNSTAGED,
            "hidden while its refresh runs"
        );
        planner.finished(running, true);
        assert_eq!(
            planner.stale(),
            Scopes::UNSTAGED,
            "the refresh may have read it before the change"
        );
        planner.want(Scopes::STATUS_BUFFER);
        assert_eq!(
            planner.take(now, Scopes::all()),
            Some(Scopes::UNSTAGED),
            "it refreshes when shown again"
        );
        planner.finished(Scopes::UNSTAGED, true);
        assert!(planner.stale().is_empty() && planner.is_idle());
    }

    #[test]
    fn a_write_is_reconciled_once_every_shown_part_it_changed_was_read_after_it() {
        let mut writes = Reconciler::default();
        let by_file = Scopes::STATUS | Scopes::UNSTAGED | Scopes::STAGED;
        writes.wrote(1, by_file, 5);
        writes.refreshed(4, by_file);
        assert_eq!(
            writes.reconciled(),
            0,
            "a refresh started before the write does not count"
        );
        writes.refreshed(5, Scopes::SEQUENCE);
        assert_eq!(writes.reconciled(), 0, "nor one of other parts");
        writes.refreshed(6, Scopes::STATUS | Scopes::UNSTAGED);
        assert_eq!(writes.reconciled(), 0);
        writes.refreshed(7, Scopes::STAGED);
        assert_eq!(writes.reconciled(), 1);
        writes.wrote(3, Scopes::REFS, 8);
        writes.wrote(2, Scopes::empty(), 8);
        assert_eq!(
            writes.reconciled(),
            2,
            "writes ending out of order count in order"
        );
        writes.hidden(Scopes::REFS);
        assert_eq!(writes.reconciled(), 3, "a part nobody shows holds nothing back");
    }

    #[test]
    fn a_running_refresh_explains_what_it_saw_when_it_started() {
        let mut stamps = Stamps::default();
        let old = Some(Stat {
            len: 3,
            ..Stat::default()
        });
        let new = Some(Stat {
            len: 4,
            ..Stat::default()
        });
        let index = Path::new("/w/.git/index");
        Stamps::record(&mut stamps.seen, index, &old, Scopes::STAGED);
        stamps.started(7, Scopes::STAGED, vec![(index.into(), old.clone())]);
        stamps.started(7, Scopes::STAGED, vec![(index.into(), new.clone())]);
        let branch = Path::new("/w/.git/refs/heads/topic");
        stamps.add_refs(7, vec![(branch.into(), new.clone())]);
        assert_eq!(stamps.explained(branch, &new), Scopes::STAGED);
        assert_eq!(stamps.explained(index, &new), Scopes::STAGED);
        assert_eq!(stamps.explained(index, &old), Scopes::empty());
        stamps.forget(7);
        assert_eq!(stamps.explained(index, &old), Scopes::STAGED);
        assert_eq!(stamps.explained(index, &new), Scopes::empty(), "superseded");
        stamps.started(
            8,
            Scopes::STAGED | Scopes::STATUS | Scopes::UNSTAGED,
            vec![(index.into(), new.clone())],
        );
        stamps.finished(8, Scopes::STAGED, Scopes::STAGED);
        assert_eq!(
            stamps.explained(index, &new),
            Scopes::STAGED | Scopes::STATUS | Scopes::UNSTAGED
        );
        stamps.finished(8, Scopes::UNSTAGED, Scopes::empty());
        stamps.finished(8, Scopes::STATUS, Scopes::STATUS);
        assert_eq!(
            stamps.explained(index, &new),
            Scopes::STAGED | Scopes::STATUS,
            "recorded with what it published"
        );
    }
}
