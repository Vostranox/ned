// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! One actor per worktree schedules refreshes and publishes snapshots.
//! Even a failed write can invalidate reads in flight. Limit the next read to the
//! written paths only if the index still matches and all other entries stayed unchanged.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{StreamExt, stream::FuturesUnordered};
use gix::bstr::ByteSlice as _;
use ned_base::{CancelToken, CpuPool, Generation, Prio};
use ned_platform::fs::{SaveRequest, Stat, Vfs};
use ned_platform::watch::{ChangeKind, Depth, FsBatch, FsChange, FsSink, IgnoreFiles, WatchSpec, WatchSub};
use tokio::sync::{OnceCell, mpsc, oneshot, watch};
use tokio_util::bytes::Bytes;

use super::lanes::{self, LaneMsg};
use super::refresh::{self, PathMap, Planner, Reconciler, Scopes, WORKTREE};
use super::snapshot::{self, Head, ModuleStatus, Parts, Pathspecs, Refs, RepoSnapshot};
use super::upkeep::Upkeep;
use super::{Demand, RepoCtx, RepoEvent, RepoPaths};
use crate::cli::{GitOutput, Invocation};
use crate::error::GitError;
use crate::gix_reads;
use crate::parse::diff::{self, DiffSet};
use crate::parse::log::{self, StashEntry};
use crate::parse::quoted_path::RepoPath;
use crate::parse::refs;
use crate::parse::sequencer::{self, Sequence, SequenceCommit, SequenceKind};
use crate::parse::status_v2::{self, Change, Code, Status};
use crate::repo::class::Classes;
use crate::service::RefreshPermit;

const DEBOUNCE: Duration = Duration::from_millis(100);

/// Measured from the first change.
const MAX_LATENCY: Duration = Duration::from_millis(500);

/// How long a new actor's refreshes wait at most for its watches' first rescans.
/// Otherwise the initial rescans can trigger a second read of the same changes.
const INITIAL_WAIT: Duration = Duration::from_secs(1);

const SAVE_EVERY: Duration = Duration::from_secs(10);

/// The most files a targeted read names; past them a full read is as cheap.
const TARGETED_FILES: usize = 256;

pub(crate) const BY_FILE: Scopes = WORKTREE.union(Scopes::STAGED);

#[derive(Default)]
struct SavedFiles {
    paths: BTreeSet<RepoPath>,
    running: Option<CancelToken>,
}

impl SavedFiles {
    fn idle(&self) -> bool {
        self.running.is_none()
    }

    fn cancel(&mut self) {
        if let Some(cancel) = &self.running {
            cancel.cancel();
        }
        self.paths.clear();
    }
}

pub(crate) enum StatusRows {
    Modules(Arc<Vec<ModuleStatus>>),
    ModuleError(GitError),
    Untracked(Arc<Status>),
    DirectoryContents(Bytes),
    Porcelain(Arc<Status>),
}

pub(crate) enum Command {
    Want(Demand),
    Unwant(Demand),
    Refresh {
        scopes: Scopes,
        done: Option<oneshot::Sender<Arc<RepoSnapshot>>>,
    },
    /// A manual refresh must also see changes to tags on hosts without watches.
    UserRefresh(Scopes, oneshot::Sender<Arc<RepoSnapshot>>),
    RemovedUntracked(Vec<RepoPath>, oneshot::Sender<Generation>),
    FileChanged(RepoPath),
    FileReloaded(PathBuf),
    FilesRead(Option<(Status, DiffSet)>),
    Check,
    Checked(Vec<(PathBuf, Option<Stat>)>),
    Fs(Root, FsBatch),
    /// A hidden refresh yielded its place to a foreground refresh.
    Yielded(u64),
    StatusRows {
        ticket: u64,
        rows: StatusRows,
        host_index: Option<Bytes>,
    },
    Finished {
        ticket: u64,
        scopes: Scopes,
        result: Result<Box<Read>, GitError>,
    },
    LaneBusy,
    /// The Write lane is free, even when it could not observe the index.
    LaneFree(Option<IndexObservation>),
    Wrote {
        write: u64,
        affected: Scopes,
        first: Scopes,
        dropped: Option<(usize, String)>,
        files: Vec<RepoPath>,
        index: Option<Box<IndexChange>>,
    },
    IndexChecked {
        stale: bool,
        index: Option<Stat>,
    },
    Idle(oneshot::Sender<(bool, u64)>),
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Root {
    Worktree,
    GitDir,
    Refs,
    CommonDir,
}

/// A missing index is a successful observation with no stamp.
#[derive(Debug)]
pub(crate) struct IndexObservation {
    pub stamp: Option<Stat>,
    pub lock: bool,
}

/// Other index entries stayed unchanged across this write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IndexChange {
    pub before: Option<Stat>,
    pub after: Option<Stat>,
}

#[derive(Debug, Default)]
pub(crate) struct Read {
    parts: Parts,
    describe: Option<Describing>,
    targeted: bool,
}

/// Reuse `describe` output until `HEAD` or the tags move.
#[derive(Clone, Debug)]
pub(crate) struct Describing {
    oid: String,
    tags: u64,
    raw: [Bytes; 3],
}

/// `Clean` and `Full` both read everything, but only `Clean` can narrow the next read to named files.
#[derive(Debug, Default)]
enum Plan {
    #[default]
    Clean,
    Files {
        files: BTreeSet<RepoPath>,
        index: Option<Stat>,
    },
    Full,
}

impl Plan {
    fn take(&mut self) -> Option<Targeted> {
        match std::mem::take(self) {
            Plan::Files { files, index } => Some(Targeted {
                files: files.into_iter().collect(),
                index,
            }),
            Plan::Clean | Plan::Full => None,
        }
    }

    fn add(&mut self, new: impl IntoIterator<Item = RepoPath>, index: Option<Stat>) {
        match self {
            Plan::Clean => {
                *self = Plan::Files {
                    files: new.into_iter().collect(),
                    index,
                }
            }
            Plan::Files { files, index: now } => {
                files.extend(new);
                *now = index;
            }
            Plan::Full => {}
        }
        if matches!(self, Plan::Files { files, .. } if files.len() > TARGETED_FILES || !crate::ops::paths_fit(files.iter()))
        {
            *self = Plan::Full;
        }
    }
}

#[derive(Clone, Debug)]
struct Targeted {
    files: Vec<RepoPath>,
    index: Option<Stat>,
}

struct Ticket {
    started: Instant,
    scopes: Scopes,
    requested: Scopes,
    wanted: watch::Sender<Scopes>,
    porcelain: bool,
    cancel: CancelToken,
    targeted: Option<Targeted>,
    /// A replacement refresh inherits these paths to stamp.
    touched: BTreeSet<PathBuf>,
}

struct Waiter {
    remaining: Scopes,
    after: u64,
    done: oneshot::Sender<Arc<RepoSnapshot>>,
}

pub(crate) async fn run(ctx: Arc<RepoCtx>, inbox: mpsc::UnboundedReceiver<Command>) {
    let mut actor = Actor::new(ctx);
    actor.subscribe();
    actor
        .planner
        .changed(Scopes::all() - Scopes::HEAD, actor.ctx.core.clock.now());
    actor.update_visibility();
    actor.serve(inbox).await;
    actor.shutdown();
}

struct Actor {
    ctx: Arc<RepoCtx>,
    planner: Planner,
    plan: Plan,
    saved_files: SavedFiles,
    map: PathMap,
    tickets: HashMap<u64, Ticket>,
    hidden_ticket: Option<u64>,
    next_ticket: u64,
    generation: Generation,
    reconciler: Reconciler,
    pending_drop: Option<u64>,
    checks: usize,
    /// Visible listings whose own query failed after their snapshot succeeded.
    retries: Vec<Scopes>,
    /// Keep a refresh error visible until its scopes have recovered, including across partial reads.
    failures: Vec<(Scopes, GitError)>,
    /// A module configuration error does not invalidate the porcelain rows.
    module_error: Option<GitError>,
    waiters: Vec<Waiter>,
    describe: Option<Describing>,
    tags: u64,
    touched: BTreeSet<PathBuf>,
    released_index: Option<(PathBuf, Option<Stat>)>,
    subs: Vec<(Root, WatchSub)>,
    unheard: Vec<Root>,
    visible: bool,
    saved: Option<Instant>,
    status_read: bool,
    /// Parts last refreshed by a targeted read: their raw outputs lag what was merged.
    merged: Scopes,
    upkeep: Upkeep,
}

impl Actor {
    fn new(ctx: Arc<RepoCtx>) -> Self {
        let paths = &ctx.paths;
        let map = PathMap::new(
            paths.worktree.clone(),
            paths.git_dir.clone(),
            paths.common_dir.clone(),
        );
        let generation = ctx.snapshot.load().generation;
        let now = ctx.core.clock.now();
        let upkeep = Upkeep::new(ctx.core.config.index_quiet, now);
        Self {
            ctx,
            planner: Planner::default(),
            plan: Plan::Full,
            saved_files: SavedFiles::default(),
            map,
            tickets: HashMap::new(),
            hidden_ticket: None,
            next_ticket: 0,
            generation,
            reconciler: Reconciler::default(),
            pending_drop: None,
            checks: 0,
            retries: Vec::new(),
            failures: Vec::new(),
            module_error: None,
            waiters: Vec::new(),
            describe: None,
            tags: 0,
            touched: BTreeSet::new(),
            released_index: None,
            subs: Vec::new(),
            unheard: Vec::new(),
            visible: true,
            saved: None,
            status_read: false,
            merged: Scopes::empty(),
            upkeep,
        }
    }

    fn subscribe(&mut self) {
        let paths = &self.ctx.paths;
        // Host repositories rely on the metadata check and notifications from our own writes.
        if crate::remote::is_remote(&paths.worktree) {
            return;
        }
        let spec = |root: PathBuf, depth: Depth| WatchSpec {
            root,
            depth,
            filter: None,
            debounce: DEBOUNCE,
            max_latency: MAX_LATENCY,
        };
        let mut specs = vec![
            (
                Root::Worktree,
                spec(
                    paths.worktree.clone(),
                    Depth::Tree {
                        // Even a Git exclude can match a tracked file.
                        ignore: IgnoreFiles::None,
                        exclude_git_dir: true,
                    },
                ),
            ),
            (Root::GitDir, spec(paths.git_dir.clone(), Depth::Dir)),
            (
                Root::Refs,
                spec(
                    paths.common_dir.join("refs"),
                    Depth::Tree {
                        ignore: IgnoreFiles::None,
                        exclude_git_dir: false,
                    },
                ),
            ),
        ];
        if paths.common_dir != paths.git_dir {
            specs.push((Root::CommonDir, spec(paths.common_dir.clone(), Depth::Dir)));
        }
        for (root, spec) in specs {
            let commands = self.ctx.commands.clone();
            let sink: FsSink = Arc::new(move |batch| {
                let _ = commands.send(Command::Fs(root, batch));
            });
            self.subs.push((root, self.ctx.core.watch.subscribe(spec, sink)));
            self.unheard.push(root);
        }
        self.planner.hold(self.ctx.core.clock.now() + INITIAL_WAIT);
    }

    async fn serve(&mut self, mut inbox: mpsc::UnboundedReceiver<Command>) {
        let core = Arc::clone(&self.ctx.core);
        let mut idle_reply: Option<oneshot::Sender<(bool, u64)>> = None;
        loop {
            // Use one instant so a deadline cannot pass between scheduling and setting the alarm.
            let now = core.clock.now();
            self.schedule(now);
            if let Some(answer) = idle_reply.take() {
                // A due index check can still queue a write that takes index.lock.
                let idle = self.checks == 0
                    && self.planner.is_idle()
                    && self.tickets.is_empty()
                    && self.saved_files.idle()
                    && !self.upkeep.checking();
                let _ = answer.send((idle, self.reconciler.reconciled()));
            }
            let deadline = [
                self.planner.deadline(now),
                self.planner.next_mark(self.ctx.snapshot.load().updating),
                self.upkeep.deadline().filter(|at| *at > now),
            ]
            .into_iter()
            .flatten()
            .min();
            let clock = Arc::clone(&self.ctx.core.clock);
            let wake = async move {
                match deadline {
                    Some(at) => clock.sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            let command = tokio::select! {
                biased;
                command = inbox.recv() => command,
                () = wake => continue,
                permit = core.hidden_permit(), if self.planner.hidden_ready(now) => {
                    let Ok(permit) = permit else { return };
                    let scopes = self.planner.take_hidden();
                    self.start(scopes, Some(permit));
                    continue;
                }
            };
            match command {
                None | Some(Command::Shutdown) => return,
                Some(command) => idle_reply = self.handle(command).await,
            }
        }
    }

    /// An idle query needs its answer after the next scheduling pass.
    async fn handle(&mut self, command: Command) -> Option<oneshot::Sender<(bool, u64)>> {
        match command {
            Command::Want(Demand::HiddenStatus) => {
                self.planner.want_hidden_status(self.ctx.core.clock.now());
                self.update_visibility();
            }
            Command::Unwant(Demand::HiddenStatus) => {
                self.planner.unwant_hidden_status();
                self.update_visibility();
            }
            Command::Want(Demand::Shown(scopes)) => {
                if self.planner.stale().intersects(scopes & BY_FILE) {
                    self.plan = Plan::Full;
                }
                if let Some(id) = self.hidden_ticket
                    && self.tickets[&id].scopes.intersects(scopes)
                {
                    self.cancel_ticket(id);
                }
                self.planner.want(scopes);
                self.update_visibility();
            }
            Command::Unwant(Demand::Shown(scopes)) => self.hide(scopes),
            Command::Want(Demand::Retry(scopes)) => self.retries.push(scopes),
            Command::Unwant(Demand::Retry(scopes)) => {
                if let Some(i) = self.retries.iter().position(|&s| s == scopes) {
                    self.retries.swap_remove(i);
                }
            }
            Command::Refresh { scopes, done } => self.request(scopes, done),
            Command::UserRefresh(scopes, done) => {
                if scopes.contains(Scopes::TAGS) {
                    self.tags += 1;
                }
                self.request(scopes, Some(done));
            }
            Command::RemovedUntracked(mut paths, done) => {
                self.supersede(Scopes::STATUS);
                self.request(Scopes::STATUS, None);
                paths.sort_unstable();
                let mut next = (*self.ctx.snapshot.load_full()).clone();
                Arc::make_mut(&mut next.status)
                    .entries
                    .retain(|e| e.change != Change::Untracked || paths.binary_search(&e.path).is_err());
                self.generation = self.generation.next();
                next.generation = self.generation;
                next.untracked_removal = self.generation;
                self.merged |= Scopes::STATUS;
                self.publish(next, Scopes::STATUS);
                let _ = done.send(self.generation);
            }
            Command::FileChanged(path) => self.file_changed(path),
            Command::FileReloaded(path) => {
                if let Some((_, watch)) = self.subs.iter().find(|(root, _)| *root == Root::Worktree) {
                    watch.modified_if_unwatched(path);
                } else {
                    // Remote worktrees have only the file poll.
                    self.apply_changes(Filtered {
                        other_scopes: WORKTREE,
                        ..Filtered::default()
                    });
                }
            }
            Command::FilesRead(rows) => self.files_read(rows),
            Command::Check => self.check(),
            Command::Checked(files) => {
                self.checks -= 1;
                let mut changes = Filtered::default();
                for (path, stat) in files {
                    changes.check(&self.ctx, &self.map, &path, &stat);
                }
                // Invalidate hidden dependants along with a visible header.
                if !changes.scopes().intersects(self.planner.interested()) {
                    changes.index_scopes = Scopes::empty();
                    changes.other_scopes = Scopes::empty();
                }
                changes.other_scopes |= self.retry_failed();
                self.apply_changes(changes);
            }
            Command::Fs(root, batch) => self.changed(root, batch).await,
            Command::Yielded(id) => self.cancel_ticket(id),
            Command::StatusRows {
                ticket,
                rows,
                host_index,
            } => {
                if let Some(read) = self
                    .tickets
                    .get_mut(&ticket)
                    .filter(|t| t.scopes.contains(Scopes::STATUS))
                {
                    let mut next = (*self.ctx.snapshot.load_full()).clone();
                    self.generation = self.generation.next();
                    next.generation = self.generation;
                    let status = match rows {
                        StatusRows::Modules(modules) => {
                            self.module_error = None;
                            next.modules = Some(modules);
                            None
                        }
                        StatusRows::ModuleError(err) => {
                            self.module_error = Some(err);
                            None
                        }
                        StatusRows::Untracked(status) => Some(status),
                        StatusRows::DirectoryContents(leaves) => {
                            next.show_host_leaves(leaves);
                            None
                        }
                        StatusRows::Porcelain(status) => {
                            read.porcelain = true;
                            Some(status)
                        }
                    };
                    if let Some(status) = status {
                        next.show_file_rows(status, host_index);
                        self.merged |= Scopes::STATUS;
                    }
                    self.publish(next, Scopes::empty());
                }
            }
            Command::Finished {
                ticket,
                scopes,
                result,
            } => self.finished(ticket, scopes, result),
            Command::LaneBusy => {
                self.planner.set_writing(Some(self.ctx.core.clock.now()));
            }
            Command::LaneFree(observed) => {
                self.planner.set_writing(None);
                let affected = Classes::INDEX.affected();
                self.released_index = None;
                if let Some(IndexObservation { stamp, lock }) = observed {
                    if self.planner.dirty().intersects(affected) {
                        self.released_index = Some((self.ctx.paths.git_dir.join("index"), stamp));
                    }
                    if lock != self.planner.is_busy() {
                        self.planner.set_busy(lock, self.ctx.core.clock.now());
                        self.publish_state();
                    }
                } else {
                    // The index may have changed unobserved while the writer held the lane.
                    self.planner.set_busy(false, self.ctx.core.clock.now());
                    self.supersede(affected);
                    self.plan = Plan::Full;
                    self.invalidate(affected);
                    self.publish_state();
                }
            }
            Command::Wrote {
                write,
                affected,
                first,
                dropped,
                files,
                index,
            } => {
                self.wrote(write, affected, files, index.map(|change| *change));
                self.planner.prioritize(first);
                if let Some((slot, oid)) = dropped {
                    self.stash_dropped(write, slot, &oid);
                }
            }
            Command::IndexChecked { stale, index } => {
                let mut changes = Filtered::default();
                changes.check(
                    &self.ctx,
                    &self.map,
                    &self.ctx.paths.git_dir.join("index"),
                    &index,
                );
                changes.index_scopes -= self.planner.stale();
                // An unchanged sample can still have no baseline for scopes never read.
                // Only a newly invalidated scope proves the check saw another index.
                if !changes.index_scopes.is_empty() {
                    self.apply_changes(changes);
                }
                if self.upkeep.checked(stale, self.ctx.core.clock.now()) {
                    lanes::refresh_index(&self.ctx);
                }
            }
            Command::Idle(answer) => return Some(answer),
            Command::Shutdown => {}
        }
        None
    }

    fn request(&mut self, scopes: Scopes, done: Option<oneshot::Sender<Arc<RepoSnapshot>>>) {
        if scopes.intersects(BY_FILE) {
            self.plan = Plan::Full;
        }
        self.planner.request(scopes);
        if let Some(done) = done {
            if scopes.is_empty() {
                let _ = done.send(self.ctx.snapshot.load_full());
            } else {
                self.waiters.push(Waiter {
                    remaining: scopes,
                    after: self.next_ticket,
                    done,
                });
            }
        }
    }

    /// Other views may still need part of a running refresh.
    fn hide(&mut self, scopes: Scopes) {
        self.planner.unwant(scopes);
        self.update_visibility();
        let shown = self.planner.interested();
        let hidden = scopes - shown;
        if hidden.is_empty() {
            return;
        }
        if hidden.intersects(WORKTREE) && !shown.intersects(WORKTREE) {
            self.saved_files.cancel();
        }
        let background = self.hidden_ticket;
        self.cancel_matching(|id, ticket| {
            if Some(id) == background || !ticket.scopes.intersects(hidden) {
                return false;
            }
            let keep = shown | ticket.requested;
            ticket.wanted.send_modify(|wanted| *wanted &= keep);
            !ticket.wanted.borrow().intersects(ticket.scopes)
        });
        let deferred = self.planner.defer_unshown();
        let reconciled = self.reconciler.reconciled();
        self.reconciler.hidden(hidden);
        if self.invalidate(deferred) || self.reconciler.reconciled() != reconciled {
            self.publish_state();
        }
    }

    /// Keep the watch hub polling over-budget directories while any buffer depends on their changes.
    fn update_visibility(&mut self) {
        let visible = self.planner.follows_hidden_status() || !self.planner.interested().is_empty();
        if visible != self.visible {
            for (_, sub) in &self.subs {
                sub.set_visible(visible);
            }
            self.visible = visible;
        }
    }

    fn check(&mut self) {
        self.checks += 1;
        let ctx = Arc::clone(&self.ctx);
        self.ctx.core.rt.spawn(async move {
            let mut files = full_stamps(&ctx, &ctx.snapshot.load().head);
            files.push(ctx.paths.git_dir.join("index.lock"));
            let stamps = if crate::remote::is_remote(&ctx.paths.worktree) {
                host_stamps(files).await
            } else {
                ctx.core
                    .cpu
                    .run(Prio::Io, CancelToken::detached(), move |_| {
                        files
                            .into_iter()
                            .map(|path| {
                                let stat = refresh::stamp(&path);
                                (path, stat)
                            })
                            .collect()
                    })
                    .await
                    .unwrap_or_default()
            };
            ctx.tell(Command::Checked(stamps));
        });
    }

    async fn changed(&mut self, root: Root, batch: FsBatch) {
        if let Some(at) = self.unheard.iter().position(|r| *r == root) {
            self.unheard.swap_remove(at);
            if self.unheard.is_empty() {
                self.planner.release();
            }
        }
        let ctx = Arc::clone(&self.ctx);
        let map = self.map.clone();
        let head = self.ctx.snapshot.load().head.clone();
        let filtered = self
            .ctx
            .core
            .cpu
            .run(Prio::Io, CancelToken::detached(), move |_| {
                filter(&ctx, &map, root, &batch, &head)
            })
            .await;
        let Ok(filtered) = filtered else {
            return;
        };
        self.apply_changes(filtered);
    }

    fn apply_changes(&mut self, filtered: Filtered) {
        let now = self.ctx.core.clock.now();
        if filtered.index {
            self.upkeep.touched(now);
            self.ctx.emit(RepoEvent::IndexChanged);
        }
        if filtered.rules {
            self.ctx.emit(RepoEvent::RulesChanged);
        }
        let mut state_changed = false;
        // Our own write can hold `index.lock`. The lane reports its state on release.
        if let Some(busy) = filtered.lock.filter(|_| !self.planner.is_writing())
            && busy != self.planner.is_busy()
        {
            self.planner.set_busy(busy, now);
            state_changed = true;
        }
        if filtered.tags {
            self.tags += 1;
        }
        // An index replacement can arrive before the writer's digest and stamps explain it.
        // Other changes in the batch still force a full read.
        let changed = filtered.scopes();
        let unguarded = if self.planner.is_writing() {
            filtered.other_scopes
        } else {
            changed
        };
        if unguarded.intersects(BY_FILE) {
            self.plan = Plan::Full;
        }
        if self.invalidate(changed) || state_changed {
            self.publish_state();
        }
    }

    fn retry_failed(&self) -> Scopes {
        let mut failed = self
            .retries
            .iter()
            .fold(self.ctx.snapshot.load().failed, |parts, &s| parts | s);
        if self.module_error.is_some() {
            failed |= Scopes::STATUS;
        }
        (failed & self.planner.interested()) - self.planner.pending()
    }

    fn invalidate(&mut self, scopes: Scopes) -> bool {
        if scopes.is_empty() {
            return false;
        }
        // Any new change is a chance to recover, even if it affects different parts.
        let scopes = scopes | self.retry_failed();
        let stale = self.planner.changed(scopes, self.ctx.core.clock.now());
        if !stale.is_empty() {
            self.ctx.emit(RepoEvent::Stale { scopes: stale });
        }
        !stale.is_empty()
    }

    fn finished(&mut self, id: u64, scopes: Scopes, result: Result<Box<Read>, GitError>) {
        let Some(ticket) = self.tickets.get_mut(&id) else {
            self.ctx.stamps.lock().forget(id);
            return;
        };
        // A stop covers the whole ticket, but some sections may already have published.
        let scopes = scopes & ticket.scopes;
        let hidden = self.hidden_ticket == Some(id);
        let skipped =
            matches!(result, Err(GitError::Cancelled)) && !ticket.wanted.borrow().intersects(scopes);
        ticket.scopes -= scopes;
        ticket.requested -= scopes;
        let complete = ticket.scopes.is_empty();
        if scopes.intersects(WORKTREE) && ticket.targeted.is_none() && !skipped {
            self.planner
                .scanned(ticket.started.elapsed(), self.ctx.core.clock.now());
        }
        if skipped && scopes.intersects(BY_FILE) {
            self.plan = Plan::Full;
            self.touched.extend(ticket.touched.iter().cloned());
        }
        if complete {
            self.tickets.remove(&id);
            if hidden {
                self.hidden_ticket = None;
            }
        }
        // A query dropped on hide may already have a new viewer. Requeue it at the current priority.
        if skipped {
            self.ctx.stamps.lock().finished(id, scopes, Scopes::empty());
            self.planner.superseded(scopes);
            let deferred = self.planner.defer_unshown();
            if self.invalidate(deferred) {
                self.publish_state();
            }
            return;
        }
        self.reconciler.refreshed(id, scopes);
        let current = self.ctx.snapshot.load_full();
        self.generation = self.generation.next();
        self.failures.retain_mut(|(failed, _)| {
            *failed -= scopes;
            !failed.is_empty()
        });
        let (mut next, refreshed) = match result {
            Ok(read) => {
                let Read {
                    parts,
                    describe,
                    targeted,
                } = *read;
                if describe.is_some() {
                    self.describe = describe;
                }
                self.planner.finished(scopes, true);
                let refreshed = parts.scopes();
                if targeted {
                    self.merged |= refreshed & BY_FILE;
                } else {
                    self.merged -= refreshed;
                }
                if refreshed.contains(Scopes::STATUS) {
                    self.status_read = true;
                    if !hidden && !crate::remote::is_remote(&self.ctx.paths.worktree) {
                        self.upkeep.read_status();
                    }
                    if parts.modules.is_some() {
                        self.module_error = None;
                    }
                }
                let mut next = current.with_parts(parts, self.generation).with_state(
                    self.generation,
                    self.planner.stale(),
                    self.planner.is_busy(),
                    None,
                );
                if refreshed.contains(Scopes::STASHES)
                    && let Some(write) = self.pending_drop.take()
                {
                    next.stash_drop = write;
                    if current.stash_drop != write || !Arc::ptr_eq(&next.stashes, &current.stashes) {
                        next.stash_correction = write;
                    }
                }
                (next, refreshed)
            }
            Err(err) => {
                self.planner.finished(scopes, false);
                self.failures.push((scopes, err.clone()));
                if scopes.intersects(BY_FILE) {
                    self.plan = Plan::Full;
                }
                if err != GitError::Cancelled {
                    tracing::debug!(target: "ned_git", worktree = %self.ctx.paths.worktree.display(), %err, "refresh failed");
                }
                let next = current.with_state(
                    self.generation,
                    self.planner.stale(),
                    self.planner.is_busy(),
                    Some(err),
                );
                (next, Scopes::empty())
            }
        };
        self.ctx.stamps.lock().finished(id, scopes, refreshed);
        next.answered |= scopes;
        next.writes = self.reconciler.reconciled();
        self.publish(next, refreshed);
        self.full_file_status_read(refreshed);
        self.answer_waiters(id, scopes);
        if complete {
            self.save_cache(false);
        }
    }

    /// Count failed reads too, but never a read that started before the request.
    fn answer_waiters(&mut self, id: u64, scopes: Scopes) {
        let snapshot = self.ctx.snapshot.load_full();
        let mut kept = Vec::with_capacity(self.waiters.len());
        for mut waiter in self.waiters.drain(..) {
            let concerned = id >= waiter.after && waiter.remaining.intersects(scopes);
            if concerned {
                waiter.remaining -= scopes;
            }
            if waiter.remaining.is_empty() {
                let _ = waiter.done.send(Arc::clone(&snapshot));
            } else {
                kept.push(waiter);
            }
        }
        self.waiters = kept;
    }

    fn file_changed(&mut self, path: RepoPath) {
        self.touched.insert(path.under(&self.ctx.paths.worktree));
        self.plan = Plan::Full;
        if !self.planner.interested().contains(WORKTREE) {
            if self.invalidate(WORKTREE) {
                self.publish_state();
            }
            return;
        }
        self.supersede(WORKTREE);
        self.invalidate(WORKTREE);
        self.saved_files.paths.insert(path);
        if let Some(cancel) = &self.saved_files.running {
            // Coalesce overlapping saves. Only the latest read may publish their rows.
            cancel.cancel();
        } else {
            self.start_file_read();
        }
    }

    fn start_file_read(&mut self) {
        let cancel = CancelToken::detached();
        self.saved_files.running = Some(cancel.clone());
        let ctx = Arc::clone(&self.ctx);
        let prev = ctx.snapshot.load_full();
        let paths = self.saved_files.paths.iter().cloned().collect();
        self.ctx.core.rt.spawn(async move {
            let rows = tokio::select! {
                rows = read_files(&ctx, prev, paths, &cancel) => rows,
                () = cancel.cancelled() => Err(GitError::Cancelled),
            };
            if let Err(err) = &rows
                && *err != GitError::Cancelled
            {
                tracing::debug!(target: "ned_git", %err, "saved file status read failed");
            }
            ctx.tell(Command::FilesRead(rows.ok().flatten()));
        });
    }

    fn files_read(&mut self, rows: Option<(Status, DiffSet)>) {
        let Some(cancel) = self.saved_files.running.take() else {
            return;
        };
        if cancel.is_cancelled() {
            if !self.saved_files.paths.is_empty() {
                self.start_file_read();
            }
            return;
        }
        if let Some((status, diff)) = rows {
            self.saved_files.paths.clear();
            let mut next = (**self.ctx.snapshot.load()).clone();
            next.status = Arc::new(status);
            self.generation = self.generation.next();
            next.generation = self.generation;
            next.set_unstaged(diff, self.generation);
            // The cache, refresh waiters and write reconciliation need the whole worktree.
            self.merged |= WORKTREE;
            self.ctx.snapshot.store(Arc::new(next));
            self.ctx.emit(RepoEvent::FileStatus);
        }
    }

    fn full_file_status_read(&mut self, refreshed: Scopes) {
        if refreshed.contains(WORKTREE) && !self.saved_files.paths.is_empty() {
            self.saved_files.cancel();
            self.ctx.emit(RepoEvent::FileStatus);
        }
    }

    fn supersede(&mut self, affected: Scopes) {
        self.cancel_matching(|_, ticket| ticket.scopes.intersects(affected));
        self.planner.expedite(affected);
    }

    fn cancel_matching(&mut self, matches: impl Fn(u64, &Ticket) -> bool) {
        let superseded: Vec<u64> = self
            .tickets
            .iter()
            .filter(|(id, ticket)| matches(**id, ticket))
            .map(|(id, _)| *id)
            .collect();
        for id in superseded {
            self.cancel_ticket(id);
        }
    }

    fn cancel_ticket(&mut self, id: u64) {
        let Some(ticket) = self.tickets.remove(&id) else {
            self.ctx.stamps.lock().forget(id);
            return;
        };
        ticket.cancel.cancel();
        self.ctx.stamps.lock().forget(id);
        if self.hidden_ticket == Some(id) {
            self.hidden_ticket = None;
            self.planner.yield_hidden(ticket.scopes);
        } else {
            self.planner.superseded(ticket.scopes);
            self.planner.request(ticket.requested);
        }
        self.touched.extend(ticket.touched);
        if ticket.scopes.intersects(BY_FILE) {
            match ticket.targeted {
                Some(again) => self.plan.add(again.files, again.index),
                None => self.plan = Plan::Full,
            }
        }
    }

    fn wrote(&mut self, write: u64, affected: Scopes, files: Vec<RepoPath>, index: Option<IndexChange>) {
        if affected.contains(Scopes::TAGS) {
            self.tags += 1;
        }
        if affected.intersects(BY_FILE) {
            self.saved_files.cancel();
            self.upkeep.touched(self.ctx.core.clock.now());
        }
        self.supersede(affected);
        if affected.intersects(BY_FILE) {
            match index.filter(|change| self.targetable(affected, &files) && self.continues(change)) {
                Some(change) => self.plan.add(files.iter().cloned(), change.after),
                None => self.plan = Plan::Full,
            }
        }
        self.touched
            .extend(files.iter().map(|file| file.under(&self.ctx.paths.worktree)));
        let reconciled = self.reconciler.reconciled();
        self.reconciler
            .wrote(write, affected & self.planner.interested(), self.next_ticket);
        if self.invalidate(affected) || self.reconciler.reconciled() != reconciled {
            self.publish_state();
        }
    }

    /// A provisional drop must match slot and commit and leave the cache and stamps untouched.
    fn stash_dropped(&mut self, write: u64, slot: usize, oid: &str) {
        let current = self.ctx.snapshot.load_full();
        let matches = current.stashes.get(slot).is_some_and(|entry| entry.oid == oid);
        self.pending_drop = Some(write);
        if !matches {
            return;
        }
        let mut next = (*current).clone();
        let entries = Arc::make_mut(&mut next.stashes);
        entries.remove(slot);
        for (index, entry) in entries.iter_mut().enumerate().skip(slot) {
            entry.selector = format!("stash@{{{index}}}");
        }
        next.stash_drop = write;
        self.generation = self.generation.next();
        next.generation = self.generation;
        self.publish(next, Scopes::empty());
    }

    /// A limited read can miss the other half of a rename or expand an untracked directory.
    fn targetable(&self, affected: Scopes, files: &[RepoPath]) -> bool {
        if files.is_empty()
            || !(BY_FILE | Scopes::SEQUENCE).contains(affected)
            || !self.planner.interested().contains(affected & BY_FILE)
            || self.planner.stale().intersects(BY_FILE)
        {
            return false;
        }
        let snapshot = self.ctx.snapshot.load();
        let specs = Pathspecs::new(files);
        let renamed = snapshot.status.entries.iter().any(|entry| match &entry.change {
            Change::Tracked {
                rename: Some(rename), ..
            } => specs.covers(entry.path.as_bytes()) || specs.covers(rename.from.as_bytes()),
            _ => false,
        });
        let untracked_dirs: Vec<&[u8]> = snapshot
            .status
            .untracked()
            .filter(|dir| dir.is_dir())
            .map(RepoPath::as_bytes)
            .collect();
        let in_untracked_dir = files
            .iter()
            .any(|file| untracked_dirs.iter().any(|dir| file.as_bytes().starts_with(dir)));
        !renamed && !in_untracked_dir
    }

    /// Each write must start from the last read's index or the preceding write's result.
    fn continues(&self, change: &IndexChange) -> bool {
        match &self.plan {
            Plan::Clean => {
                let index = self.ctx.paths.git_dir.join("index");
                self.ctx
                    .stamps
                    .lock()
                    .explained(&index, &change.before)
                    .contains(BY_FILE)
            }
            Plan::Files { index, .. } => *index == change.before,
            Plan::Full => false,
        }
    }

    fn schedule(&mut self, now: Instant) {
        if let Some(id) = self.hidden_ticket
            && (!self.planner.follows_hidden_status()
                || !self.planner.dirty().is_empty()
                || self.planner.is_writing())
        {
            self.cancel_ticket(id);
        }
        if self.planner.slow_write(now) {
            // A hook or editor can wait indefinitely. Release callers but keep the refresh pending.
            for waiter in self.waiters.drain(..) {
                let _ = waiter.done.send(self.ctx.snapshot.load_full());
            }
        }
        let snapshot = self.ctx.snapshot.load();
        if snapshot.updating != self.planner.slow(now)
            || snapshot.pending != self.planner.pending()
            || snapshot.porcelain != self.has_porcelain()
        {
            self.publish_state();
        }
        if let Some(scopes) = self.planner.take(now, snapshot.live_answers()) {
            self.start(scopes, None);
        }
        let quiet = self.planner.is_idle()
            && self.tickets.is_empty()
            && !self.planner.is_writing()
            && !self.planner.is_busy()
            && self.ctx.lanes.writes_idle()
            && self.ctx.lanes.writing.lock().is_empty();
        if quiet && self.upkeep.start(now) {
            self.check_index();
        }
    }

    fn start(&mut self, scopes: Scopes, hidden_permit: Option<RefreshPermit>) {
        let id = self.next_ticket;
        self.next_ticket += 1;
        // The index rename can reach the watch before the refresh gets a permit to read it.
        // Cover the version the write left until local_reads installs the stamps it actually sees.
        if scopes.intersects(Classes::INDEX.affected())
            && let Some(index) = self.released_index.take()
        {
            self.ctx.stamps.lock().started(id, scopes, vec![index]);
        }
        let (cancel, stop, priority) = match hidden_permit.as_ref().and_then(|p| p.hidden.as_ref()) {
            Some(hidden) => {
                self.hidden_ticket = Some(id);
                (hidden.cancel.clone(), hidden.stop.clone(), Prio::Background)
            }
            None => {
                let cancel = CancelToken::detached();
                (cancel.clone(), cancel, Prio::Interactive)
            }
        };
        let targeted = if scopes.intersects(BY_FILE) {
            self.plan.take()
        } else {
            None
        };
        let touched = if !scopes.intersects(BY_FILE) {
            BTreeSet::new()
        } else if self.planner.queued().intersects(BY_FILE) {
            if let Some(read) = &targeted {
                self.plan.add(read.files.iter().cloned(), read.index.clone());
            }
            self.touched.clone()
        } else {
            std::mem::take(&mut self.touched)
        };
        let (wanted, demand) = watch::channel(scopes);
        self.tickets.insert(
            id,
            Ticket {
                // Measure Git's wall time independently of advances to the display clock.
                started: Instant::now(),
                scopes,
                wanted,
                requested: self.planner.take_requests(scopes),
                porcelain: false,
                cancel: cancel.clone(),
                targeted: targeted.clone(),
                touched: touched.clone(),
            },
        );
        let input = RefreshInput {
            ticket: id,
            scopes,
            demand,
            // Skip separate previews when no one can see them.
            group_files: hidden_permit.is_some()
                || targeted.is_some()
                || !self.saved_files.paths.is_empty()
                || self.reconciler.awaiting(BY_FILE),
            prev: self.ctx.snapshot.load_full(),
            touched,
            describe: self.describe.clone(),
            tags: self.tags,
            targeted,
        };
        let ctx = Arc::clone(&self.ctx);
        let foreground = hidden_permit.is_none().then(|| ctx.core.foreground_refresh());
        self.ctx.core.rt.spawn(async move {
            let task = ReadTask {
                cancel: &cancel,
                stop: &stop,
                priority,
            };
            // A stop must also interrupt the wait for a refresh permit.
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(GitError::Cancelled),
                result = run_refresh(&ctx, input, task, hidden_permit) => result,
            };
            // The last reply can immediately start another foreground request. Release
            // this one's demand first so it cannot displace a hidden read twice.
            drop(foreground);
            ctx.tell(task.last_reply(id, scopes, result));
        });
    }

    fn check_index(&self) {
        let ctx = Arc::clone(&self.ctx);
        let snapshot = self.ctx.snapshot.load_full();
        self.ctx.core.rt.spawn(async move {
            let worktree = ctx.paths.worktree.clone();
            let index = ctx.paths.git_dir.join("index");
            let Ok((stale, index)) = ctx
                .core
                .cpu
                .run(Prio::Io, CancelToken::detached(), move |_| {
                    let changed = worktree_changes(&snapshot.status);
                    let stale = gix_reads::index_needs_refresh(&worktree, &index, &Pathspecs::new(&changed));
                    (stale.unwrap_or(false), refresh::stamp(&index))
                })
                .await
            else {
                return;
            };
            ctx.tell(Command::IndexChecked { stale, index });
        });
    }

    fn has_porcelain(&self) -> bool {
        !self.planner.dirty().contains(Scopes::STATUS)
            && self
                .tickets
                .values()
                .any(|t| t.scopes.contains(Scopes::STATUS) && t.porcelain)
    }

    fn publish(&self, mut next: RepoSnapshot, scopes: Scopes) {
        next.pending = self.planner.pending();
        next.left_out = crate::service::left_out(&self.ctx.runner);
        next.failures.clone_from(&self.failures);
        if let Some(error) = &self.module_error {
            next.failures.insert(0, (Scopes::STATUS, error.clone()));
        }
        next.failed = self
            .failures
            .iter()
            .fold(Scopes::empty(), |all, (scopes, _)| all | *scopes);
        next.error = self
            .failures
            .last()
            .map(|(_, err)| err.clone())
            .or_else(|| self.module_error.clone());
        next.porcelain = self.has_porcelain();
        next.updating = self.planner.slow(self.ctx.core.clock.now());
        let generation = next.generation;
        let pending = next.pending;
        self.ctx.snapshot.store(Arc::new(next));
        self.ctx.emit(RepoEvent::Snapshot {
            generation,
            scopes,
            pending,
        });
    }

    fn publish_state(&mut self) {
        let current = self.ctx.snapshot.load_full();
        self.generation = self.generation.next();
        let mut next = current.with_state(
            self.generation,
            self.planner.stale(),
            self.planner.is_busy(),
            current.error.clone(),
        );
        next.writes = self.reconciler.reconciled();
        self.publish(next, Scopes::empty());
    }

    /// After a targeted merge the raw output no longer matches the snapshot.
    /// Until this session reads status, an empty snapshot could overwrite a useful cache.
    fn save_cache(&mut self, now: bool) {
        let Some(file) = self.ctx.core.cache_file(&self.ctx.paths.worktree) else {
            return;
        };
        let clock_now = self.ctx.core.clock.now();
        let due = now
            || self
                .saved
                .is_none_or(|at| clock_now.duration_since(at) >= SAVE_EVERY);
        if !self.status_read || !self.merged.is_empty() || !due {
            return;
        }
        self.saved = Some(clock_now);
        let snapshot = self.ctx.snapshot.load_full();
        let worktree = self.ctx.paths.worktree.clone();
        let save = self.ctx.core.hidden_io.run(Prio::Io, CancelToken::detached(), move |_| {
            let data = snapshot::encode(&worktree, snapshot.raw());
            let request = SaveRequest {
                create_parents: true,
                new_file_mode: Some(0o600),
                replace_protected: true,
                ..SaveRequest::default()
            };
            if let Err(err) = ned_platform::fs::atomic::save_named(&file, &data, &request) {
                tracing::debug!(target: "ned_git", file = %file.display(), %err, "cannot cache the snapshot");
            }
        });
        self.ctx.core.rt.spawn(save);
    }

    fn shutdown(&mut self) {
        self.saved_files.cancel();
        for (id, ticket) in self.tickets.drain() {
            ticket.cancel.cancel();
            self.ctx.stamps.lock().forget(id);
        }
        self.subs.clear();
        let _ = self.ctx.lanes.write.send(LaneMsg::Close);
        self.save_cache(true);
    }
}

/// Changed files legitimately differ from the index's cached stat data.
fn worktree_changes(status: &Status) -> Vec<RepoPath> {
    status
        .entries
        .iter()
        .filter(|entry| match &entry.change {
            Change::Tracked { worktree, .. } => *worktree != Code::Unmodified,
            Change::Unmerged { .. } => true,
            Change::Untracked | Change::Ignored => false,
        })
        .map(|entry| entry.path.clone())
        .collect()
}

#[derive(Debug, Default)]
struct Filtered {
    index_scopes: Scopes,
    other_scopes: Scopes,
    lock: Option<bool>,
    tags: bool,
    index: bool,
    rules: bool,
}

fn changes_rules(paths: &RepoPaths, root: Root, change: &FsChange) -> bool {
    let decides = |path: &Path| match root {
        Root::Worktree => path.file_name().is_some_and(|name| name == ".gitattributes"),
        Root::GitDir | Root::CommonDir => {
            path == paths.common_dir.join("config") || path == paths.git_dir.join("config.worktree")
        }
        Root::Refs => false,
    };
    decides(&change.path) || matches!(&change.kind, ChangeKind::Renamed { from } if decides(from))
}

/// Periodic rescans name no path and do not imply a change to line-ending rules.
fn rule_files_moved(ctx: &RepoCtx) -> bool {
    let paths = &ctx.paths;
    let now = [
        paths.common_dir.join("config"),
        paths.git_dir.join("config.worktree"),
        paths.worktree.join(".gitattributes"),
    ]
    .map(|file| refresh::stamp(&file));
    let mut seen = ctx.rule_files.lock();
    let moved = seen.as_ref().is_some_and(|before| *before != now);
    *seen = Some(now);
    moved
}

impl Filtered {
    fn scopes(&self) -> Scopes {
        self.index_scopes | self.other_scopes
    }

    fn check(&mut self, ctx: &RepoCtx, map: &PathMap, path: &Path, now: &Option<Stat>) {
        let mut meaning = map.path_meaning(path, &ChangeKind::Modified);
        if meaning.lock.is_some() {
            self.lock = Some(now.is_some());
        }
        // A directory change can alter the refs list without moving any individually stamped ref.
        if let Ok(dir) = path.strip_prefix(&ctx.paths.common_dir)
            && (dir == Path::new("refs/heads") || dir == Path::new("refs/remotes"))
        {
            meaning.scopes = Scopes::REFS;
        }
        self.include(ctx, path, now, meaning, path == ctx.paths.git_dir.join("index"));
    }

    fn include(
        &mut self,
        ctx: &RepoCtx,
        path: &Path,
        now: &Option<Stat>,
        meaning: refresh::Meaning,
        index_only: bool,
    ) {
        let unexplained = meaning.scopes - ctx.stamps.lock().explained(path, now);
        if unexplained.is_empty() {
            return;
        }
        self.tags |= meaning.tags;
        if index_only {
            self.index = true;
            self.index_scopes |= unexplained;
        } else {
            self.other_scopes |= unexplained;
        }
    }
}

/// A directory event may stand for a tracked descendant. Check both ends of moves, and
/// open the index only if the entire batch would otherwise disappear.
fn ignored_batch(root: &Path, batch: &FsBatch, local_config_only: bool) -> bool {
    let mut ignored = WatchSpec::git_ignored(root, !local_config_only);
    let mut paths = Vec::new();
    for change in &batch.changes {
        let from = match &change.kind {
            ChangeKind::Renamed { from } => Some(from),
            _ => None,
        };
        for path in from.into_iter().chain([&change.path]) {
            if path
                .file_name()
                .is_some_and(|name| name == ".gitignore" || name == ".gitattributes")
                || !ignored(path)
            {
                return false;
            }
            let Some(relative) = path
                .strip_prefix(root)
                .ok()
                .and_then(|p| crate::blobs::repo_path(p).ok())
            else {
                return false;
            };
            paths.push(relative);
        }
    }
    gix_reads::untracked_paths(root, local_config_only, paths).unwrap_or(false)
}

/// Check `index.lock` on disk because the batch orders paths by their first change.
/// Run these blocking metadata checks on the I/O pool.
fn filter(ctx: &RepoCtx, map: &PathMap, root: Root, batch: &FsBatch, head: &Head) -> Filtered {
    let mut out = Filtered::default();
    if root == Root::Worktree
        && !batch.rescan
        && ignored_batch(&ctx.paths.worktree, batch, ctx.core.config.local_config_only)
    {
        return out;
    }
    let index = ctx.paths.git_dir.join("index");
    let mut lock_changed = false;
    if batch.rescan {
        rescan(ctx, map, root, head, &mut out);
        lock_changed |= root == Root::GitDir;
    }
    out.rules = batch
        .changes
        .iter()
        .any(|change| changes_rules(&ctx.paths, root, change));
    if batch.rescan && root != Root::Refs || out.rules {
        out.rules |= rule_files_moved(ctx);
    }
    for change in &batch.changes {
        // Worktree batches exclude Git directories. No remaining path can add scopes.
        if root == Root::Worktree && out.other_scopes.contains(WORKTREE) {
            break;
        }
        let meaning = map.meaning(change);
        lock_changed |= meaning.lock.is_some();
        let is_index = change.path == index;
        out.index |= meaning.lock.is_some() || is_index;
        out.tags |= meaning.tags;
        if !meaning.scopes.is_empty() {
            // Only the rename from index.lock is entirely accounted for by an index write.
            let other_rename = matches!(change.kind, ChangeKind::Renamed { .. }) && meaning.lock.is_none();
            let now = refresh::stamp(&change.path);
            out.include(ctx, &change.path, &now, meaning, is_index && !other_rename);
        }
    }
    if lock_changed {
        out.lock = Some(ctx.paths.git_dir.join("index.lock").exists());
    }
    out
}

/// Sequencer files and loose tags have no stamps, so a rescan must include them.
fn rescan(ctx: &RepoCtx, map: &PathMap, root: Root, head: &Head, out: &mut Filtered) {
    let paths = &ctx.paths;
    let under = |file: &PathBuf| match root {
        Root::Worktree => false,
        Root::GitDir => file.parent() == Some(paths.git_dir.as_path()),
        Root::Refs => file.starts_with(paths.common_dir.join("refs")),
        Root::CommonDir => file.parent() == Some(paths.common_dir.as_path()),
    };
    match root {
        Root::Worktree => out.other_scopes |= WORKTREE,
        Root::GitDir => {
            out.other_scopes |= Scopes::SEQUENCE;
            out.index = true;
        }
        Root::Refs => {
            out.other_scopes |= Scopes::HEAD | Scopes::REFS;
            out.tags = true;
        }
        Root::CommonDir => {}
    }
    for file in full_stamps(ctx, head).iter().filter(|file| under(file)) {
        out.check(ctx, map, file, &refresh::stamp(file));
    }
}

struct RefreshInput {
    group_files: bool,
    ticket: u64,
    scopes: Scopes,
    demand: watch::Receiver<Scopes>,
    prev: Arc<RepoSnapshot>,
    touched: BTreeSet<PathBuf>,
    describe: Option<Describing>,
    tags: u64,
    targeted: Option<Targeted>,
}

#[derive(Clone, Copy)]
struct ReadTask<'a> {
    cancel: &'a CancelToken,
    stop: &'a CancelToken,
    priority: Prio,
}

impl ReadTask<'_> {
    fn last_reply(self, ticket: u64, scopes: Scopes, result: Result<Command, GitError>) -> Command {
        match result {
            // A foreground request can claim the slot after the last group finished.
            Ok(reply) => reply,
            Err(_) if self.cancel.is_cancelled() && !self.stop.is_cancelled() => Command::Yielded(ticket),
            Err(err) => Command::Finished {
                ticket,
                scopes,
                result: Err(err),
            },
        }
    }

    fn io(self, ctx: &RepoCtx) -> &CpuPool {
        if self.priority == Prio::Background {
            &ctx.core.hidden_io
        } else {
            &ctx.core.cpu
        }
    }

    async fn read(self, ctx: &RepoCtx, inv: &Invocation) -> Result<GitOutput, GitError> {
        lanes::refresh_read(ctx, inv, self.cancel, self.stop).await
    }

    async fn compute<T: Send + 'static>(
        self,
        ctx: &RepoCtx,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, GitError> {
        ctx.core
            .cpu
            .run(self.priority, self.cancel.clone(), move |_| work())
            .await
            .map_err(|_| GitError::Cancelled)
    }
}

#[test]
fn preempting_a_hidden_status_after_it_finishes_keeps_the_reply() {
    let stop = CancelToken::detached();
    let cancel = stop.child();
    let task = ReadTask {
        cancel: &cancel,
        stop: &stop,
        priority: Prio::Background,
    };
    let reply = Command::Finished {
        ticket: 1,
        scopes: Scopes::STATUS,
        result: Ok(Box::default()),
    };
    cancel.cancel();
    assert!(matches!(
        task.last_reply(1, WORKTREE, Ok(reply)),
        Command::Finished {
            ticket: 1,
            scopes: Scopes::STATUS,
            result: Ok(_)
        }
    ));
    assert!(matches!(
        task.last_reply(1, WORKTREE, Err(GitError::Cancelled)),
        Command::Yielded(1)
    ));
    stop.cancel();
    assert!(matches!(
        task.last_reply(1, WORKTREE, Err(GitError::Cancelled)),
        Command::Finished {
            ticket: 1,
            scopes: WORKTREE,
            result: Err(GitError::Cancelled)
        }
    ));
}

/// Run one refresh, returning the last reply so the permit drops before publication.
async fn run_refresh(
    ctx: &Arc<RepoCtx>,
    input: RefreshInput,
    task: ReadTask<'_>,
    hidden_permit: Option<RefreshPermit>,
) -> Result<Command, GitError> {
    let host = if hidden_permit.is_some()
        && let Some((conn, _)) = ned_platform::remote::connection_of(&ctx.paths.worktree)
    {
        Some(
            ned_platform::remote::host::info(&conn)
                .await
                .map_err(|err| GitError::io(&ctx.paths.worktree, &err))?,
        )
    } else {
        None
    };
    let _background = host.as_ref().map(|host| host.background(task.cancel));
    let _permit = match hidden_permit {
        Some(permit) => permit,
        None => ctx.core.refresh_permit().await?,
    };
    ctx.counters
        .refreshes
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let read = refresh_parts(ctx, input, task);
    if host.is_some() {
        ned_platform::fs::ssh::background_read(task.cancel, read).await
    } else {
        read.await
    }
}

async fn refresh_parts(
    ctx: &Arc<RepoCtx>,
    input: RefreshInput,
    task: ReadTask<'_>,
) -> Result<Command, GitError> {
    let scopes = input.scopes;
    let finished = |scopes, result: Result<Read, GitError>| Command::Finished {
        ticket: input.ticket,
        scopes,
        result: result.map(Box::new),
    };
    if input.scopes == Scopes::STASHES {
        let common_dir = &ctx.paths.common_dir;
        let files = [
            common_dir.join("refs/stash"),
            common_dir.join("logs/refs/stash"),
            common_dir.join("packed-refs"),
        ];
        if crate::remote::is_remote(&ctx.paths.worktree) {
            let stamps = host_stamps(files.into()).await;
            start_stamps(ctx, input.ticket, scopes, stamps, task.cancel)?;
        } else {
            let repo = Arc::clone(ctx);
            task.io(ctx)
                .run(Prio::Io, task.cancel.clone(), move |cancel| {
                    let stamps = local_stamps(files, cancel)?;
                    start_stamps(&repo, input.ticket, scopes, stamps, cancel)
                })
                .await??;
        }
        let list = stash_list(ctx, task).await?;
        return Ok(finished(
            Scopes::STASHES,
            Ok(Read {
                parts: Parts {
                    stashes: Some(list),
                    ..Parts::default()
                },
                ..Read::default()
            }),
        ));
    }
    let local = local_reads(ctx, &input, task).await?;
    if local.targeted.is_some() {
        ctx.counters
            .targeted
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    let files = input.scopes & BY_FILE;
    let group = async |scope| {
        let mut demand = input.demand.clone();
        // Reads grouped after a write stay together while any of their rows are needed.
        let result = tokio::select! {
            biased;
            _ = demand.wait_for(|wanted| !wanted.intersects(scope)) => Err(GitError::Cancelled),
            result = read_group(ctx, &input, &local, scope, task) => result,
        };
        (scope, result)
    };
    let mut groups = input.scopes;
    let mut reads = FuturesUnordered::new();
    if input.group_files && !files.is_empty() {
        groups -= files;
        reads.push(group(files));
    }
    for scope in groups.iter() {
        reads.push(group(scope));
    }
    loop {
        let (scope, result) = reads.next().await.ok_or(GitError::Cancelled)?;
        // A stop or preemption during this poll applies to all remaining groups.
        if task.cancel.is_cancelled() {
            return Err(result.err().unwrap_or(GitError::Cancelled));
        }
        let reply = finished(scope, result);
        if reads.is_empty() {
            return Ok(reply);
        }
        ctx.tell(reply);
    }
}

struct LocalReads {
    /// Status and truncated diffs must use the same file list even when published separately.
    rows: OnceCell<(Arc<Status>, Bytes)>,
    host_index: Option<Bytes>,
    head: Head,
    untracked: &'static str,
    sequence: Option<Option<Sequence>>,
    targeted: Option<Vec<RepoPath>>,
    /// Known paths, or `None` when a host has a configuration file to read.
    modules: Option<Arc<Vec<ModuleStatus>>>,
    host_checkouts: BTreeSet<String>,
}

async fn read_group(
    ctx: &RepoCtx,
    input: &RefreshInput,
    local: &LocalReads,
    scope: Scopes,
    task: ReadTask<'_>,
) -> Result<Read, GitError> {
    let mut read = Read {
        targeted: local.targeted.is_some(),
        ..Read::default()
    };
    let parts = &mut read.parts;
    let head = &local.head;
    if scope.intersects(BY_FILE) {
        *parts = file_parts(ctx, input, local, scope, task).await?;
    } else if scope == Scopes::HEAD {
        parts.head = Some(head.clone());
    } else if scope == Scopes::SEQUENCE {
        parts.sequence = match local.sequence.clone() {
            Some(Some(s)) => Some(Some(rebase_commits(ctx, s, task).await?)),
            other => other,
        };
    } else if scope == Scopes::HEADER_REFS {
        parts.refs = Some(header_refs(ctx, head, task).await?);
    } else if scope == Scopes::TAGS {
        let (raw, describe) = header_tags(ctx, head, input, task).await?;
        parts.tags = Some(snapshot::tags_from(raw));
        read.describe = describe;
    } else if scope == Scopes::STASHES {
        parts.stashes = Some(stash_list(ctx, task).await?);
    } else {
        read_log(ctx, head, scope, parts, task).await?;
    }
    Ok(read)
}

/// Publish both lists together because a write can move a file between them.
async fn file_parts(
    ctx: &RepoCtx,
    input: &RefreshInput,
    local: &LocalReads,
    scopes: Scopes,
    task: ReadTask<'_>,
) -> Result<Parts, GitError> {
    let files = local.targeted.as_deref();
    let side = |scope, cached| async move {
        if scopes.contains(scope) {
            let (mut set, raw) = diff(ctx, cached, files, &input.prev, task).await?;
            if set.truncated {
                let (rows, _) = shared_rows(ctx, input, local, task).await?;
                set.add_status(&rows, cached);
            }
            Ok::<_, GitError>(Some((set, raw)))
        } else {
            Ok(None)
        }
    };
    let status = async {
        if !scopes.contains(Scopes::STATUS) {
            return Ok(Parts::default());
        }
        read_worktree_status(ctx, input, local, task).await
    };
    let (mut parts, unstaged, staged) =
        tokio::try_join!(status, side(Scopes::UNSTAGED, false), side(Scopes::STAGED, true))?;
    parts.unstaged = unstaged;
    parts.staged = staged;
    Ok(parts)
}

/// File rows can publish before the upstream count. The cache needs the full porcelain result.
async fn read_worktree_status(
    ctx: &RepoCtx,
    input: &RefreshInput,
    local: &LocalReads,
    task: ReadTask<'_>,
) -> Result<Parts, GitError> {
    let upstream = local.head.upstream.as_deref().filter(|_| !input.group_files);
    let counts = async {
        let Some(upstream) = upstream else {
            return Ok(Bytes::new());
        };
        let range = format!("HEAD...{upstream}");
        tolerant(
            ctx,
            Invocation::read(["rev-list", "--count", "--left-right", &range, "--"]),
            task,
        )
        .await
    };
    let files = async {
        let (rows, raw) = shared_rows(ctx, input, local, task).await?;
        let remote = crate::remote::is_remote(&ctx.paths.worktree);
        let list_directory = remote && rows.untracked().any(RepoPath::is_dir);
        let preview = |rows| {
            ctx.tell(Command::StatusRows {
                ticket: input.ticket,
                rows,
                host_index: local.host_index.clone(),
            });
        };
        let pending = upstream.is_some() || list_directory || local.modules.is_none();
        if !input.group_files && pending {
            preview(StatusRows::Porcelain(Arc::clone(&rows)));
        }
        let modules = async {
            let paths = match &local.modules {
                Some(paths) => Arc::clone(paths),
                None => match crate::remote::module_paths(&ctx.paths.worktree, &local.host_checkouts).await {
                    Ok(paths) => Arc::new(paths),
                    Err(err) => {
                        preview(StatusRows::ModuleError(err));
                        return Ok(None);
                    }
                },
            };
            let modules = if paths.is_empty() {
                Arc::default()
            } else {
                let status = Arc::clone(&rows);
                task.compute(ctx, move || Arc::new(snapshot::module_rows(&paths, &status)))
                    .await?
            };
            if (input.group_files || pending) && input.prev.modules.as_ref() != Some(&modules) {
                preview(StatusRows::Modules(Arc::clone(&modules)));
            }
            Ok::<_, GitError>(Some(modules))
        };
        let leaves = async {
            if !list_directory {
                return Ok(remote.then(Bytes::new));
            }
            let leaves = host_untracked(ctx, task).await?;
            if !input.group_files
                && let Some(leaves) = &leaves
            {
                preview(StatusRows::DirectoryContents(leaves.clone()));
            }
            Ok::<_, GitError>(leaves)
        };
        let (modules, leaves) = tokio::try_join!(modules, leaves)?;
        Ok::<_, GitError>((rows, raw, modules, leaves))
    };
    let (files, counts) = tokio::join!(files, counts);
    let (rows, raw, modules, host_untracked) = files?;
    let counts = counts?;
    let status = if let Some((ahead, behind)) = std::str::from_utf8(&counts).ok().and_then(refs::left_right)
        && rows.branch.ahead_behind != Some((ahead, behind))
    {
        task.compute(ctx, move || {
            let mut rows = rows;
            Arc::make_mut(&mut rows).branch.ahead_behind = Some((ahead, behind));
            let mut raw = raw.to_vec();
            raw.extend_from_slice(format!("# branch.ab +{ahead} -{behind}\0").as_bytes());
            (rows, Bytes::from(raw))
        })
        .await?
    } else {
        (rows, raw)
    };
    Ok(Parts {
        status: Some(status),
        host_untracked,
        host_index: local.host_index.clone(),
        modules,
        ..Parts::default()
    })
}

async fn shared_rows(
    ctx: &RepoCtx,
    input: &RefreshInput,
    local: &LocalReads,
    task: ReadTask<'_>,
) -> Result<(Arc<Status>, Bytes), GitError> {
    local
        .rows
        .get_or_try_init(|| async {
            let counts = input.group_files || local.head.upstream.is_none();
            let (rows, raw) = porcelain_rows(ctx, input, local, counts, task).await?;
            Ok((Arc::new(rows), raw))
        })
        .await
        .cloned()
}

/// A separate untracked listing can finish while Git is still inspecting submodules.
async fn porcelain_rows(
    ctx: &RepoCtx,
    input: &RefreshInput,
    local: &LocalReads,
    count_upstream: bool,
    task: ReadTask<'_>,
) -> Result<(Status, Bytes), GitError> {
    let porcelain = status(
        ctx,
        local.untracked,
        local.targeted.as_deref(),
        &input.prev,
        count_upstream,
        task,
    );
    let independent = !input.group_files
        && (input.scopes.contains(BY_FILE)
            || local.head.upstream.is_some()
            || local.modules.as_ref().is_none_or(|paths| !paths.is_empty()));
    if input.prev.modules.is_none() && local.modules.as_ref().is_some_and(|paths| paths.is_empty()) {
        ctx.tell(Command::StatusRows {
            ticket: input.ticket,
            rows: StatusRows::Modules(Arc::default()),
            host_index: None,
        });
    }
    if independent {
        tokio::pin!(porcelain);
        tokio::select! {
            rows = &mut porcelain => rows,
            preview = untracked_status(ctx, local.untracked, &input.prev, task) => {
                if let Ok(Some(status)) = preview {
                    ctx.tell(Command::StatusRows {
                        ticket: input.ticket,
                        rows: StatusRows::Untracked(Arc::new(status)),
                        host_index: local.host_index.clone(),
                    });
                }
                porcelain.await
            }
        }
    } else {
        porcelain.await
    }
}

async fn untracked_status(
    ctx: &RepoCtx,
    mode: &str,
    prev: &RepoSnapshot,
    task: ReadTask<'_>,
) -> Result<Option<Status>, GitError> {
    let previous = Arc::clone(&prev.status);
    let ready = prev.untracked_ready;
    let listing = if mode == "no" {
        Bytes::new()
    } else if ctx.runner.moving() {
        // Both status and ls-files --others enter the checkout. Keep the preview
        // available while those jobs wait for a move to finish.
        let worktree = ctx.paths.worktree.clone();
        let local = ctx.core.config.local_config_only;
        let collapse = mode != "all";
        task.io(ctx)
            .run(Prio::Io, task.cancel.clone(), move |_| {
                let repo = gix_reads::open(&worktree, local)?;
                let paths = gix_reads::untracked_preview(&repo, collapse)?;
                Ok::<_, GitError>(crate::ops::path_input(paths.iter()))
            })
            .await??
    } else {
        let mut args = vec!["ls-files", "-z", "--others", "--exclude-standard"];
        if mode != "all" {
            args.extend(["--directory", "--no-empty-directory"]);
        }
        let out = task
            .read(ctx, &Invocation::read(args))
            .await?
            .checked("ls-files")?;
        if out.truncated {
            return Ok(None);
        }
        out.stdout
    };
    task.compute(ctx, move || {
        let paths = listing.split(|&b| b == 0).filter(|p| !p.is_empty());
        if ready && previous.untracked().map(RepoPath::as_bytes).eq(paths.clone()) {
            return None;
        }
        let mut status = if ready {
            (*previous).clone()
        } else {
            Status::default()
        };
        status.entries.retain(|e| e.change != Change::Untracked);
        status.entries.extend(paths.map(|path| status_v2::StatusEntry {
            path: RepoPath::from_bytes(path),
            change: Change::Untracked,
        }));
        Some(status)
    })
    .await
}

async fn rebase_commits(
    ctx: &RepoCtx,
    mut sequence: Sequence,
    task: ReadTask<'_>,
) -> Result<Sequence, GitError> {
    let (SequenceKind::Rebase { interactive }, Some(onto)) = (sequence.kind, sequence.onto.clone()) else {
        return Ok(sequence);
    };
    let format = SequenceCommit::FORMAT;
    let range = format!("{onto}..HEAD");
    let one = |rev: Option<String>| async move {
        match rev {
            Some(rev) => tolerant(
                ctx,
                Invocation::read(["log", "-1", format, rev.as_str(), "--"]),
                task,
            )
            .await
            .map(|out| SequenceCommit::parse(&out).into_iter().next()),
            None => Ok(None),
        }
    };
    let (done, onto_commit, stopped_commit) = tokio::join!(
        async {
            // Before the first instruction, HEAD can still be the original branch tip.
            if interactive && sequence.done.is_empty() && sequence.stopped.is_none() {
                return Ok(Bytes::new());
            }
            tolerant(ctx, Invocation::read(["log", format, range.as_str(), "--"]), task).await
        },
        one(Some(onto)),
        one(sequence.stopped.clone()),
    );
    sequence.rewritten = SequenceCommit::parse(&done?);
    sequence.onto_commit = onto_commit?;
    sequence.stopped_commit = stopped_commit?;
    Ok(sequence)
}

/// The remote filesystem batches these paths into one round trip.
async fn host_stamps(files: Vec<PathBuf>) -> Vec<(PathBuf, Option<Stat>)> {
    let Some(hosts) = ned_platform::remote::hosts() else {
        return Vec::new();
    };
    let stats = hosts.stat_many(files.clone()).await;
    files.into_iter().zip(stats).collect()
}

fn local_stamps(
    files: impl IntoIterator<Item = PathBuf>,
    cancel: &CancelToken,
) -> Result<Vec<(PathBuf, Option<Stat>)>, GitError> {
    files
        .into_iter()
        .map(|file| {
            cancel.check()?;
            let stat = refresh::stamp(&file);
            Ok((file, stat))
        })
        .collect()
}

/// A cancelled ticket cannot put stamps back after the actor forgot it under the same lock.
fn start_stamps(
    ctx: &RepoCtx,
    ticket: u64,
    scopes: Scopes,
    stamps: Vec<(PathBuf, Option<Stat>)>,
    cancel: &CancelToken,
) -> Result<(), GitError> {
    let mut seen = ctx.stamps.lock();
    cancel.check()?;
    seen.started(ticket, scopes, stamps);
    Ok(())
}

async fn local_reads(
    ctx: &Arc<RepoCtx>,
    input: &RefreshInput,
    task: ReadTask<'_>,
) -> Result<LocalReads, GitError> {
    let (ticket, scopes) = (input.ticket, input.scopes);
    // Stamp before reading HEAD. A commit between the read and its stamps must not
    // look as though the read already included it.
    let files = full_stamps(ctx, &input.prev.head);
    if crate::remote::is_remote(&ctx.paths.worktree) {
        let stamps = host_stamps(files).await;
        start_stamps(ctx, ticket, scopes, stamps, task.cancel)?;
        let status = scopes.contains(Scopes::STATUS);
        let read = || crate::remote::reads(&ctx.paths.worktree, scopes, task.io(ctx), task.cancel);
        let mut found = read().await?;
        let extra = new_refs(ctx, &input.prev.head, &found.head);
        if !extra.is_empty() {
            let stamps = host_stamps(extra).await;
            ctx.stamps.lock().add_refs(ticket, stamps);
            found = read().await?;
        }
        if let Some((programs, guard)) = found.programs.take().zip(ctx.runner.guard()) {
            guard.found_on_host(programs);
        }
        return Ok(LocalReads {
            rows: OnceCell::new(),
            modules: (!found.has_modules).then(Arc::default),
            host_checkouts: found.populated,
            host_index: status.then_some(found.index_stamp),
            head: found.head,
            untracked: found.untracked,
            sequence: found.sequence,
            targeted: None,
        });
    }
    let task_ctx = Arc::clone(ctx);
    let previous = Arc::clone(&input.prev.head);
    let touched = input.touched.clone();
    let targeted = input.targeted.clone();
    task.io(ctx)
        .run(Prio::Io, task.cancel.clone(), move |cancel| {
            let ctx = task_ctx;
            cancel.check()?;
            let index = ctx.paths.git_dir.join("index");
            // Record the exact index we validated. A second stat could credit a later replacement
            // to a read restricted to the first writer's paths.
            let (targeted, mut stamps) = match targeted {
                Some(t) if refresh::stamp(&index) == t.index => (Some(t.files), vec![(index, t.index)]),
                _ => (None, local_stamps(files, cancel)?),
            };
            stamps.extend(local_stamps(touched, cancel)?);
            start_stamps(&ctx, ticket, scopes, stamps, cancel)?;
            let repo = gix_reads::open(&ctx.paths.worktree, ctx.core.config.local_config_only)?;
            cancel.check()?;
            let read_head = if scopes.contains(Scopes::HEAD) {
                gix_reads::head
            } else {
                gix_reads::branch_state
            };
            let mut head = read_head(&repo)?;
            if targeted.is_none() {
                let extra = new_refs(&ctx, &previous, &head);
                if !extra.is_empty() {
                    let stamps = local_stamps(extra, cancel)?;
                    ctx.stamps.lock().add_refs(ticket, stamps);
                    head = read_head(&repo)?;
                }
            }
            cancel.check()?;
            let untracked = gix_reads::untracked_files(&repo);
            let sequence = if scopes.contains(Scopes::SEQUENCE) {
                Some(sequencer::read(&ctx.paths.git_dir, cancel)?)
            } else {
                None
            };
            Ok(LocalReads {
                rows: OnceCell::new(),
                modules: scopes.contains(Scopes::STATUS).then(|| {
                    let text =
                        std::fs::read_to_string(ctx.paths.worktree.join(".gitmodules")).unwrap_or_default();
                    let config = repo.config_snapshot();
                    Arc::new(gix_reads::gitmodules(&text, |name, path| ModuleStatus {
                        populated: ctx.paths.worktree.join(&path).join(".git").try_exists().ok(),
                        registered: config.string(format!("submodule.{name}.url").as_str()).is_some(),
                        path,
                        state: None,
                    }))
                }),
                host_checkouts: BTreeSet::new(),
                host_index: None,
                head,
                untracked,
                sequence,
                targeted,
            })
        })
        .await
        .map_err(|_| GitError::Cancelled)?
}

/// A branch or tracking change reveals refs we could not stamp before reading HEAD.
/// Read HEAD again after stamping those refs so a racing commit cannot be missed.
fn new_refs(ctx: &RepoCtx, previous: &Head, head: &Head) -> Vec<PathBuf> {
    if previous.branch == head.branch && previous.upstream == head.upstream && previous.push == head.push {
        return Vec::new();
    }
    let old = full_stamps(ctx, previous);
    full_stamps(ctx, head)
        .into_iter()
        .filter(|path| !old.contains(path))
        .collect()
}

fn full_stamps(ctx: &RepoCtx, head: &Head) -> Vec<PathBuf> {
    let paths = &ctx.paths;
    let mut files = vec![
        paths.git_dir.join("index"),
        paths.git_dir.join("HEAD"),
        paths.git_dir.join("FETCH_HEAD"),
        paths.common_dir.join("packed-refs"),
        paths.common_dir.join("config"),
        paths.common_dir.join("refs/heads"),
        paths.common_dir.join("refs/remotes"),
        paths.common_dir.join("refs/tags"),
        paths.common_dir.join("refs/stash"),
        paths.common_dir.join("logs/refs/stash"),
    ];
    files.extend(
        [head.full_name(), head.upstream.clone(), head.push.clone()]
            .into_iter()
            .flatten()
            .map(|name| paths.common_dir.join(name)),
    );
    files
}

async fn call<T: Send + 'static>(
    ctx: &RepoCtx,
    inv: Invocation,
    task: ReadTask<'_>,
    parse: impl FnOnce(GitOutput) -> Result<T, GitError> + Send + 'static,
) -> Result<(T, Bytes), GitError> {
    let out = task.read(ctx, &inv).await?.checked(&inv.command())?;
    let raw = out.stdout.clone();
    let parsed = task.compute(ctx, move || parse(out)).await??;
    Ok((parsed, raw))
}

/// A missing tag or upstream counts as empty output.
async fn tolerant(ctx: &RepoCtx, inv: Invocation, task: ReadTask<'_>) -> Result<Bytes, GitError> {
    let out = task.read(ctx, &inv).await?;
    Ok(if out.success() { out.stdout } else { Bytes::new() })
}

fn with_files(mut args: Vec<std::ffi::OsString>, files: Option<&[RepoPath]>) -> Vec<std::ffi::OsString> {
    args.push("--".into());
    args.extend(files.unwrap_or_default().iter().map(RepoPath::to_os_string));
    args
}

async fn read_files(
    ctx: &RepoCtx,
    prev: Arc<RepoSnapshot>,
    mut files: Vec<RepoPath>,
    cancel: &CancelToken,
) -> Result<Option<(Status, DiffSet)>, GitError> {
    if !include_rename_partners(&prev.status, &mut files) {
        // The save already requested a full refresh. Skip only its speculative path-limited read.
        return Ok(None);
    }
    let status = Invocation::new(
        Classes::READ_INDEX,
        with_files(
            ["status", "-z", "--porcelain=v2"].map(Into::into).to_vec(),
            Some(&files),
        ),
    );
    let diff = diff_invocation(false, Some(&files));
    let (status, diff) = tokio::try_join!(
        lanes::read(ctx, &status, cancel.clone()),
        lanes::read(ctx, &diff, cancel.clone()),
    )?;
    let status = status.checked("status")?;
    let diff = diff.checked("diff")?;
    let root = ctx.paths.worktree.clone();
    let local_config = ctx.core.config.local_config_only;
    if status.truncated {
        return Ok(None);
    }
    // Grouping new untracked paths may need repository discovery and the full index.
    ctx.core
        .cpu
        .run(Prio::Io, cancel.clone(), move |_| {
            let mut partial = status_v2::parse(&status.stdout)?;
            let specs = Pathspecs::new(&files);
            let diff = diff::index_diff(&diff.stdout, diff.truncated, false);
            if snapshot::status_may_pair(&prev.status, &partial, &specs)
                || snapshot::diff_needs_full_read(&prev.unstaged, &diff, &specs)
                || !group_untracked(&mut partial, &prev.status, &root, local_config)?
            {
                return Ok(None);
            }
            partial.branch = prev.status.branch.clone();
            partial.stashes = prev.status.stashes;
            Ok(Some((
                snapshot::merge_status(&prev.status, partial, &specs),
                snapshot::merge_diff(&prev.unstaged, diff, &specs),
            )))
        })
        .await
        .map_err(|_| GitError::Cancelled)?
}

/// Both names let git preserve a staged rename's index column in a limited status.
fn include_rename_partners(prev: &Status, files: &mut Vec<RepoPath>) -> bool {
    let specs = Pathspecs::new(files);
    let renamed: Vec<_> = prev
        .entries
        .iter()
        .filter_map(|entry| {
            let Change::Tracked {
                rename: Some(rename), ..
            } = &entry.change
            else {
                return None;
            };
            if specs.covers(entry.path.as_bytes()) {
                Some(rename.from.clone())
            } else if specs.covers(rename.from.as_bytes()) {
                Some(entry.path.clone())
            } else {
                None
            }
        })
        .collect();
    files.extend(renamed);
    crate::ops::paths_fit(files.iter())
}

/// Git expands literal untracked paths even when status groups their directory into one row.
fn group_untracked(
    partial: &mut Status,
    prev: &Status,
    root: &Path,
    local_config: bool,
) -> Result<bool, GitError> {
    if !partial.untracked().any(|p| p.as_bytes().contains(&b'/')) {
        return Ok(true);
    }
    let mut directories: BTreeSet<_> = prev
        .untracked()
        .filter(|p| p.is_dir())
        .map(|p| p.as_bytes().to_vec())
        .collect();
    partial.entries.retain(|entry| {
        entry.change != Change::Untracked || !parents(&entry.path).any(|dir| directories.contains(dir))
    });
    if !partial
        .untracked()
        .any(|p| p.as_bytes().contains(&b'/') && !prev.untracked().any(|old| old == p))
    {
        return Ok(true);
    }
    if crate::remote::is_remote(root) {
        // Only the host can decide how far up a newly untracked directory extends.
        return Ok(false);
    }
    let repo = gix_reads::open(root, local_config)?;
    if gix_reads::untracked_files(&repo) == "normal" {
        let index = repo.index_or_empty().map_err(GitError::repository)?;
        partial.entries.retain_mut(|entry| {
            if entry.change == Change::Untracked {
                let directory =
                    parents(&entry.path).find(|dir| index.prefixed_entries(dir.as_bstr()).is_none());
                if let Some(dir) = directory {
                    entry.path = RepoPath::from_bytes(dir);
                    return directories.insert(entry.path.as_bytes().to_vec());
                }
            }
            true
        });
    }
    Ok(true)
}

fn parents(file: &RepoPath) -> impl Iterator<Item = &[u8]> {
    let path = file.as_bytes();
    memchr::memchr_iter(b'/', path).map(|end| &path[..=end])
}

fn parse_status(out: GitOutput) -> Result<Status, GitError> {
    status_v2::parse(&out.complete_stdout("status")?)
}

#[test]
fn a_capture_cut_at_a_record_boundary_is_still_an_incomplete_status() {
    let out = GitOutput {
        exit: ned_proc::ExitInfo {
            status: ned_proc::ExitStatus::Code(0),
            ..ned_proc::ExitInfo::NOT_STARTED
        },
        stdout: Bytes::from_static(b"? name\0"),
        stderr: Bytes::new(),
        truncated: true,
        edit_cancelled: false,
    };
    assert!(matches!(parse_status(out), Err(GitError::Parse { .. })));
}

/// Only a full status read collapses untracked directories in normal mode.
async fn status(
    ctx: &RepoCtx,
    untracked: &str,
    files: Option<&[RepoPath]>,
    prev: &Arc<RepoSnapshot>,
    count_upstream: bool,
    task: ReadTask<'_>,
) -> Result<(Status, Bytes), GitError> {
    let mut args: Vec<std::ffi::OsString> = [
        "status".to_owned(),
        "-z".into(),
        "--porcelain=v2".into(),
        "--branch".into(),
        "--show-stash".into(),
        format!("--untracked-files={untracked}"),
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    if !count_upstream {
        args.push("--no-ahead-behind".into());
    }
    let read = |files| {
        let inv = Invocation::new(Classes::READ_INDEX, with_files(args.clone(), files))
            .limit(crate::cli::BULK_LIMIT);
        call(ctx, inv, task, parse_status)
    };
    let Some(files) = files else {
        return read(None).await;
    };
    let (partial, _) = read(Some(files)).await?;
    if partial.untracked().next().is_some() {
        return read(None).await;
    }
    let (prev, files) = (Arc::clone(prev), files.to_vec());
    let merge = task.compute(ctx, move || {
        let specs = Pathspecs::new(&files);
        if snapshot::status_may_pair(&prev.status, &partial, &specs) {
            return None;
        }
        let raw = prev.raw().status.clone();
        Some((snapshot::merge_status(&prev.status, partial, &specs), raw))
    });
    match merge.await? {
        Some(status) => Ok(status),
        None => read(None).await,
    }
}

/// Keep the leaves under collapsed rows so deletion respects the host's ignore rules.
async fn host_untracked(ctx: &RepoCtx, task: ReadTask<'_>) -> Result<Option<Bytes>, GitError> {
    let inv = Invocation::read(["ls-files", "-z", "--others", "--exclude-standard"]);
    let out = task.read(ctx, &inv).await?.checked("ls-files")?;
    Ok((!out.truncated).then_some(out.stdout))
}

async fn diff(
    ctx: &RepoCtx,
    cached: bool,
    files: Option<&[RepoPath]>,
    prev: &Arc<RepoSnapshot>,
    task: ReadTask<'_>,
) -> Result<(DiffSet, Bytes), GitError> {
    let Some(files) = files else {
        return read_diff(ctx, cached, None, task).await;
    };
    let (read, _) = read_diff(ctx, cached, Some(files), task).await?;
    let (prev, targeted) = (Arc::clone(prev), files.to_vec());
    let merge = task.compute(ctx, move || {
        let specs = Pathspecs::new(&targeted);
        let (published, raw) = if cached {
            (&prev.staged, prev.raw().staged.clone())
        } else {
            (&prev.unstaged, prev.raw().unstaged.clone())
        };
        if snapshot::diff_needs_full_read(published, &read, &specs) {
            return None;
        }
        Some((snapshot::merge_diff(published, read, &specs), raw))
    });
    match merge.await? {
        Some(diff) => Ok(diff),
        // A rename may span paths inside and outside this read.
        None => read_diff(ctx, cached, None, task).await,
    }
}

async fn read_diff(
    ctx: &RepoCtx,
    cached: bool,
    files: Option<&[RepoPath]>,
    task: ReadTask<'_>,
) -> Result<(DiffSet, Bytes), GitError> {
    let inv = diff_invocation(cached, files);
    call(ctx, inv, task, move |out| {
        Ok(diff::index_diff(&out.stdout, out.truncated, cached))
    })
    .await
}

pub(crate) fn diff_invocation(cached: bool, files: Option<&[RepoPath]>) -> Invocation {
    let mut args = vec!["diff"];
    if cached {
        args.push("--ita-invisible-in-index");
        // A staged gitlink belongs to the commit even when the worktree ignores that module.
        args.extend(["--cached", "--ignore-submodules=dirty"]);
    } else {
        // Partial staging needs the empty base of an intent-to-add file.
        args.push("--ita-visible-in-index");
    }
    args.extend(["--no-ext-diff", "--no-prefix"]);
    let args = with_files(args.into_iter().map(Into::into).collect(), files);
    let mut inv = Invocation::new(Classes::READ_INDEX, args).patch_format();
    if files.is_none() {
        // Keep targeted paths literal. A file name can look like a pattern.
        inv = inv.pathspec_magic();
    }
    inv
}

fn status_log(limit: &str, range: Option<&str>) -> Invocation {
    let mut args = vec![
        "log",
        "-z",
        log::FORMAT,
        "--decorate=full",
        limit,
        "--use-mailmap",
        "--no-prefix",
    ];
    if let Some(range) = range {
        args.extend(["--end-of-options", range]);
    }
    args.push("--");
    Invocation::read(args).pathspec_magic()
}

async fn header_refs(ctx: &RepoCtx, head: &Head, task: ReadTask<'_>) -> Result<(Refs, [Bytes; 2]), GitError> {
    let names: Vec<String> = [head.full_name(), head.upstream.clone(), head.push.clone()]
        .into_iter()
        .flatten()
        .collect();
    let listed = async {
        if names.is_empty() {
            return Ok(Bytes::new());
        }
        let mut args = vec!["for-each-ref".to_owned(), refs::FORMAT.to_owned()];
        args.extend(names.iter().cloned());
        tolerant(ctx, Invocation::read(args).outside_worktree(&ctx.paths), task).await
    };
    let detached = async {
        if head.branch.is_none() && head.oid.is_some() {
            tolerant(ctx, status_log("-1", Some("HEAD")), task).await
        } else {
            Ok(Bytes::new())
        }
    };
    let (listed, detached) = tokio::try_join!(listed, detached)?;
    let raw = [listed, detached];
    let head = head.clone();
    let parsed = raw.clone();
    let refs = task
        .compute(ctx, move || snapshot::refs_from(&head, &parsed))
        .await??;
    Ok((refs, raw))
}

async fn header_tags(
    ctx: &RepoCtx,
    head: &Head,
    input: &RefreshInput,
    task: ReadTask<'_>,
) -> Result<([Bytes; 3], Option<Describing>), GitError> {
    let reuse = input
        .describe
        .as_ref()
        .filter(|d| head.oid.as_ref() == Some(&d.oid) && d.tags == input.tags)
        .map(|d| d.raw.clone());
    let raw = match (reuse, head.oid.is_some()) {
        (Some(raw), _) => raw,
        (None, true) => {
            let (closest, next) = tokio::join!(
                tolerant(ctx, Invocation::read(["describe", "--long", "--tags"]), task),
                tolerant(ctx, Invocation::read(["describe", "--contains", "HEAD"]), task),
            );
            let (closest, next) = (closest?, next?);
            let count = match refs::contained_tag(&next) {
                Some(tag) => {
                    let range = format!("{tag}...HEAD");
                    // Tag names can look like options.
                    let args = [
                        "rev-list",
                        "--count",
                        "--left-right",
                        "--end-of-options",
                        range.as_str(),
                        "--",
                    ];
                    tolerant(ctx, Invocation::read(args), task).await?
                }
                None => Bytes::new(),
            };
            [closest, next, count]
        }
        (None, false) => Default::default(),
    };
    let describing = head.oid.clone().map(|oid| Describing {
        oid,
        tags: input.tags,
        raw: raw.clone(),
    });
    Ok((raw, describing))
}

async fn read_log(
    ctx: &RepoCtx,
    head: &Head,
    scope: Scopes,
    parts: &mut Parts,
    task: ReadTask<'_>,
) -> Result<(), GitError> {
    let range = |limit: usize, rev: Option<String>, target: Option<&str>| {
        let target = target.map(refs::short_name).unwrap_or_default().to_owned();
        async move {
            let limit = format!("-n{limit}");
            let bytes = tolerant(ctx, status_log(&limit, rev.as_deref()), task).await?;
            let parsed = bytes.clone();
            let entries = task.compute(ctx, move || log::parse(&parsed)).await??;
            Ok::<_, GitError>((
                snapshot::StatusLog {
                    target,
                    entries: Arc::new(entries),
                },
                bytes,
            ))
        }
    };
    let outgoing = scope == Scopes::LOCAL_COMMITS;
    let upstream = head.upstream.as_deref();
    let push = head.push.as_deref().filter(|p| Some(*p) != upstream);
    let (slot, target, ahead) = if outgoing {
        (0, upstream, true)
    } else if scope == Scopes::UPSTREAM_IN {
        (1, upstream, false)
    } else if scope == Scopes::PUSH_OUT {
        (3, push, true)
    } else {
        (4, push, false)
    };
    let rows = if let Some(name) = target {
        let rev = if ahead {
            format!("{name}..")
        } else {
            format!("..{name}")
        };
        range(snapshot::StatusLog::LIMIT, Some(rev), target).await?
    } else {
        Default::default()
    };
    if outgoing {
        parts.logs[2] = Some(if !head.unborn && rows.0.entries.is_empty() {
            range(10, None, None).await?
        } else {
            Default::default()
        });
    }
    parts.logs[slot] = Some(rows);
    Ok(())
}

/// A missing stash ref is an empty list. Other failures must not confirm a provisional deletion.
async fn stash_list(ctx: &RepoCtx, task: ReadTask<'_>) -> Result<(Vec<StashEntry>, Bytes), GitError> {
    let inv = Invocation::read(["stash", "list", "-z", log::STASH_FORMAT]);
    call(ctx, inv, task, |out| log::parse_stashes(&out.stdout)).await
}
