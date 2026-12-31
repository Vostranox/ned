// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! One actor per worktree. Callers can await its futures on any executor.
//! Git jobs and parsing run on the services runtime and worker pools.

pub mod actor;
pub mod class;
pub mod lanes;
pub mod refresh;
pub mod retry;
pub mod snapshot;
mod stash;
pub mod upkeep;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use arc_swap::ArcSwap;
use ned_base::{BatchSink, CancelToken, Generation, Merge};
use ned_platform::fs::Stat;
use ned_proc::JobHandle;
use parking_lot::Mutex;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::bytes::Bytes;

use self::actor::Command;
use self::lanes::Lanes;
pub use self::refresh::Scopes;
use self::refresh::Stamps;
pub use self::snapshot::RepoSnapshot;
use crate::cli::version::GitVersion;
use crate::cli::{GitOutput, Invocation, Runner};
use crate::error::GitError;
use crate::gix_reads::{IndexEntries, IndexEntry};
use crate::ops::{NetworkOp, ProgressFn, WriteOp, WriteOutcome};
use crate::parse::diff::{self, DiffSet};
use crate::parse::progress::ProgressEvent;
use crate::parse::quoted_path::RepoPath;
use crate::programs::Programs;
use crate::service::ServiceCore;

/// Where a worktree's files are (canonical paths).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepoPaths {
    pub worktree: PathBuf,
    /// Its own git directory (`.git`, or `<common>/worktrees/<name>` for a linked worktree).
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
}

impl RepoPaths {
    /// A Windows child can prevent Git from renaming its working directory.
    pub(crate) fn movable_cwd(&self) -> bool {
        ned_platform::RUNNING_ON_WINDOWS
            && self.git_dir != self.common_dir
            && !crate::remote::is_remote(&self.worktree)
    }

    /// Record local lock state before starting Git, including for an empty clone destination.
    pub async fn lock_snapshot(&self, cpu: &ned_base::CpuPool) -> retry::LockSnapshot {
        let start = retry::LockSnapshot::start();
        if crate::remote::is_remote(&self.worktree) {
            return start;
        }
        let paths = self.clone();
        cpu.run(ned_base::Prio::Io, CancelToken::detached(), move |_| {
            start.capture(&paths)
        })
        .await
        .unwrap_or(start)
    }

    /// Check local lock files after a write or clone has stopped, even in an incomplete repository.
    pub async fn leftover_locks(
        &self,
        cpu: &ned_base::CpuPool,
        before: retry::LockSnapshot,
    ) -> Option<Arc<str>> {
        if crate::remote::is_remote(&self.worktree) {
            return None;
        }
        let paths = self.clone();
        cpu.run(ned_base::Prio::Io, CancelToken::detached(), move |_| {
            retry::leftover_locks(&paths, before)
        })
        .await
        .ok()
        .flatten()
    }
}

#[derive(Clone, Debug)]
pub enum RepoEvent {
    Snapshot {
        generation: Generation,
        /// The parts it refreshed (empty when only stale parts or the busy flag changed).
        scopes: Scopes,
        /// Reads still queued or running when this event was published.
        pending: Scopes,
    },
    /// Saved or reverted files were patched into the status and unstaged diff.
    FileStatus,
    Stale {
        scopes: Scopes,
    },
    /// Index readers such as the gutter need changes even while snapshot scopes stay stale.
    IndexChanged,
    /// A change to `.gitattributes` or Git configuration invalidates cached line-ending rules.
    RulesChanged,
    Busy {
        lock: PathBuf,
        waited: Duration,
    },
    InternalJobs,
    /// Advice after stopping an internal write that has no completion entry.
    LockWarning,
    /// Reads blocked by repository trust can be retried.
    TrustChanged,
    Progress {
        /// The remote (`""` for the default remote).
        remote: Arc<str>,
        event: ProgressEvent,
    },
}

#[derive(Clone, Debug)]
pub struct InternalJob {
    pub id: u64,
    pub name: Arc<str>,
    /// The operation the mode line names, shared by a refresh's parallel reads.
    pub operation: Arc<str>,
    /// Stopping one refresh command cancels the whole refresh.
    pub stop: CancelToken,
    pub queued: bool,
    pub activity: tokio::sync::watch::Receiver<crate::cli::Activity>,
}

pub trait ReadQuery: Send + 'static {
    type Output: Send + 'static;

    fn invocation(&self) -> Invocation;

    /// Runs on the CPU pool.
    fn parse(self, out: GitOutput) -> Result<Self::Output, GitError>;
}

pub trait StreamQuery: Send + 'static {
    type Batch: Merge + Send + 'static;

    fn invocation(&self) -> Invocation;

    fn decoder(&self) -> Box<dyn StreamDecoder<Self::Batch>>;

    /// Whether the command finished successfully. Some queries use a nonzero exit for a result.
    fn accepts_exit(&self, exit: &ned_proc::ExitInfo, _stderr: &[u8]) -> bool {
        exit.success()
    }
}

/// Keep partial records across chunks. Decoding runs on the CPU pool.
pub trait StreamDecoder<B>: Send {
    fn push(&mut self, chunk: &[u8]) -> Result<Option<B>, GitError>;

    fn finish(self: Box<Self>) -> Result<Option<B>, GitError>;
}

pub(crate) struct RepoCtx {
    pub paths: RepoPaths,
    pub runner: Runner,
    pub core: Arc<ServiceCore>,
    pub snapshot: ArcSwap<RepoSnapshot>,
    pub events: broadcast::Sender<RepoEvent>,
    pub commands: mpsc::UnboundedSender<Command>,
    pub lanes: Lanes,
    pub stamps: Mutex<Stamps>,
    /// The files of git's line-end rules as the watches last found them.
    pub rule_files: Mutex<Option<[Option<Stat>; 3]>>,
    pub counters: Counters,
}

impl RepoCtx {
    pub fn warn_lock(&self, advice: Arc<str>) {
        self.core
            .lock_warnings
            .lock()
            .entry(self.paths.worktree.clone())
            .or_default()
            .push_back(advice);
        self.emit(RepoEvent::LockWarning);
    }

    pub fn tell(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub fn emit(&self, event: RepoEvent) {
        let _ = self.events.send(event);
    }
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub refreshes: AtomicU64,
    pub targeted: AtomicU64,
    pub git_calls: AtomicU64,
    pub writes: AtomicU64,
    pub index_refreshes: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RepoStats {
    pub refreshes: u64,
    pub targeted: u64,
    /// git processes started by reads and refreshes.
    pub git_calls: u64,
    pub writes: u64,
    pub index_refreshes: u64,
}

/// Dropping the last handle stops the actor. Queued writes still finish.
/// Interests and checkpoint lanes hold handles.
#[derive(Clone)]
pub struct RepoHandle(Arc<RepoInner>);

struct RepoInner {
    ctx: Arc<RepoCtx>,
}

impl Drop for RepoInner {
    fn drop(&mut self) {
        self.ctx.tell(Command::Shutdown);
    }
}

impl fmt::Debug for RepoHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RepoHandle")
            .field("worktree", &self.0.ctx.paths.worktree)
            .field("generation", &self.snapshot().generation)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub(crate) struct WeakRepo(Weak<RepoInner>);

impl WeakRepo {
    pub fn upgrade(&self) -> Option<RepoHandle> {
        self.0.upgrade().map(RepoHandle)
    }
}

impl RepoHandle {
    pub(crate) fn new(ctx: Arc<RepoCtx>) -> Self {
        Self(Arc::new(RepoInner { ctx }))
    }

    pub(crate) fn downgrade(&self) -> WeakRepo {
        WeakRepo(Arc::downgrade(&self.0))
    }

    pub(crate) fn ctx(&self) -> &Arc<RepoCtx> {
        &self.0.ctx
    }

    pub(crate) fn retire(&self) {
        let ctx = self.ctx();
        ctx.runner.retired.cancel();
        ctx.lanes.read.close();
        ctx.lanes.refresh.close();
        ctx.tell(Command::Shutdown);
    }

    pub fn same(&self, other: &RepoHandle) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn paths(&self) -> &RepoPaths {
        &self.ctx().paths
    }

    pub fn cached_git_version(&self) -> Option<GitVersion> {
        self.ctx().runner.cached_version()
    }

    /// The newest snapshot (lock-free).
    pub fn snapshot(&self) -> Arc<RepoSnapshot> {
        self.ctx().snapshot.load_full()
    }

    pub fn branch(&self) -> Option<String> {
        self.snapshot().head.branch.clone()
    }

    /// Includes untrusted programs named only in repository configuration.
    pub async fn programs(&self) -> Result<Arc<Programs>, GitError> {
        let runner = &self.ctx().runner;
        match runner.guard() {
            Some(guard) => guard.programs(runner, &CancelToken::detached()).await,
            None => Ok(Arc::default()),
        }
    }

    /// Apply the worktree's trust settings to a command launched elsewhere.
    /// Returns [`GitError::Untrusted`] if it requires a blocked program.
    pub async fn prepare(&self, inv: &Invocation, cancel: &CancelToken) -> Result<Invocation, GitError> {
        self.ctx()
            .runner
            .prepare(inv, cancel)
            .await
            .map(std::borrow::Cow::into_owned)
    }

    /// Programs such as `gitk` read repository configuration themselves, so ned cannot
    /// prevent them from launching untrusted programs.
    pub async fn require_trust(&self, cancel: &CancelToken) -> Result<(), GitError> {
        match self.ctx().runner.untrusted(cancel).await? {
            Some(programs) => Err(GitError::Untrusted {
                names: programs.names(),
            }),
            None => Ok(()),
        }
    }

    /// Takes one undelivered lock warning. All views share the same queue.
    pub fn take_lock_warning(&self) -> Option<Arc<str>> {
        let mut warnings = self.ctx().core.lock_warnings.lock();
        let path = &self.paths().worktree;
        let queue = warnings.get_mut(path)?;
        let warning = queue.pop_front();
        if queue.is_empty() {
            warnings.remove(path);
        }
        warning
    }

    pub fn subscribe(&self) -> broadcast::Receiver<RepoEvent> {
        self.ctx().events.subscribe()
    }

    /// Refresh visible scopes now if stale and on changes until the interest is dropped.
    pub fn interest(&self, scopes: Scopes) -> Interest {
        self.subscribe_interest(Demand::Shown(scopes))
    }

    /// A visible listing's own query failed. Retry its inputs on the next change or metadata check.
    pub fn retry_on_change(&self, scopes: Scopes) -> Interest {
        self.subscribe_interest(Demand::Retry(scopes))
    }

    /// Keeps an open status buffer current after changes to its hidden parts settle.
    pub fn keep_status_current(&self) -> Interest {
        self.subscribe_interest(Demand::HiddenStatus)
    }

    fn subscribe_interest(&self, demand: Demand) -> Interest {
        self.ctx().tell(Command::Want(demand));
        Interest {
            repo: self.clone(),
            demand,
        }
    }

    /// Refresh saved or reverted rows first while the full worktree scan runs.
    pub fn refresh_file(&self, path: RepoPath) {
        self.ctx().tell(Command::FileChanged(path));
    }

    /// Catch missed watch events and retry failed reads for visible views.
    pub fn check_for_changes(&self) {
        self.ctx().tell(Command::Check);
    }

    /// Report an automatic reload in case the worktree watch does not cover the file.
    pub fn file_reloaded(&self, relative: &Path) {
        let path = self.paths().worktree.join(relative);
        self.ctx().tell(Command::FileReloaded(path));
    }

    pub fn refresh(&self, scopes: Scopes) {
        self.ctx().tell(Command::Refresh { scopes, done: None });
    }

    /// Queue immediately, recomputing tag descriptions even at the same HEAD.
    /// The command can follow its own request without waiting for later changes.
    pub fn refresh_from_user(&self, scopes: Scopes) -> oneshot::Receiver<Arc<RepoSnapshot>> {
        let (done, wait) = oneshot::channel();
        self.ctx().tell(Command::UserRefresh(scopes, done));
        wait
    }

    /// Reads the sequencer's state files without waiting for a refresh or loading rebase commits.
    pub async fn sequence_kind(&self) -> Result<Option<crate::parse::sequencer::SequenceKind>, GitError> {
        Ok(self.sequence().await?.map(|s| s.kind))
    }

    /// Read the live todo list as well as the current step, including edits made outside ned.
    pub async fn sequence(&self) -> Result<Option<crate::parse::sequencer::Sequence>, GitError> {
        let ctx = self.ctx();
        let cancel = CancelToken::detached();
        let sequence = if crate::remote::is_remote(&ctx.paths.worktree) {
            crate::remote::reads(&ctx.paths.worktree, Scopes::SEQUENCE, &ctx.core.cpu, &cancel)
                .await?
                .sequence
                .flatten()
        } else {
            let dir = ctx.paths.git_dir.clone();
            ctx.core
                .cpu
                .run(ned_base::Prio::Io, cancel, move |cancel| {
                    crate::parse::sequencer::read(&dir, cancel)
                })
                .await
                .map_err(|_| GitError::Cancelled)??
        };
        Ok(sequence)
    }

    /// Wait for each requested scope to refresh or fail. Check the snapshot for errors.
    /// After a second behind a write, return the current snapshot and keep refreshing.
    pub async fn refreshed(&self, scopes: Scopes) -> Result<Arc<RepoSnapshot>, GitError> {
        let (done, wait) = oneshot::channel();
        self.ctx().tell(Command::Refresh {
            scopes,
            done: Some(done),
        });
        wait.await.map_err(|_| GitError::Closed)
    }

    /// Wait for the actor to process earlier requests. Reads can still be pending.
    pub async fn ordered_snapshot(&self) -> Result<Arc<RepoSnapshot>, GitError> {
        self.refreshed(Scopes::empty()).await
    }

    /// Waits for the current reads supplying these rows. Other sections can continue loading.
    pub async fn live_rows(
        &self,
        scopes: Scopes,
        cancel: &CancelToken,
    ) -> Result<Arc<RepoSnapshot>, GitError> {
        self.wait_for(scopes, cancel, |s| s.rows_ready(scopes)).await
    }

    async fn wait_for(
        &self,
        scopes: Scopes,
        cancel: &CancelToken,
        ready: impl Fn(&RepoSnapshot) -> bool,
    ) -> Result<Arc<RepoSnapshot>, GitError> {
        let mut events = self.subscribe();
        let mut snapshot = tokio::select! {
            () = cancel.cancelled() => return Err(GitError::Cancelled),
            snapshot = self.ordered_snapshot() => snapshot?,
        };
        let mut interest = None;
        loop {
            cancel.check().map_err(|_| GitError::Cancelled)?;
            if ready(&snapshot) {
                return Ok(snapshot);
            }
            if let Some(err) = snapshot.error_for(snapshot.failed_reads() & scopes) {
                return Err(err.clone());
            }
            interest.get_or_insert_with(|| self.interest(scopes));
            tokio::select! {
                () = cancel.cancelled() => return Err(GitError::Cancelled),
                event = events.recv() => if matches!(event, Err(broadcast::error::RecvError::Closed)) {
                    return Err(GitError::Closed);
                },
            }
            snapshot = self.snapshot();
        }
    }

    /// Dropping the future or cancelling `c` kills Git.
    pub async fn read<Q: ReadQuery>(&self, q: Q, c: CancelToken) -> Result<Q::Output, GitError> {
        self.read_with_stop(q, c.child()).await
    }

    pub(crate) async fn read_with_stop<Q: ReadQuery>(
        &self,
        q: Q,
        stop: CancelToken,
    ) -> Result<Q::Output, GitError> {
        let out = self.run_with_stop(q.invocation(), stop.clone()).await?;
        let cpu = self.ctx().core.cpu.clone();
        cpu.run(ned_base::Prio::Interactive, stop, move |_| q.parse(out))
            .await
            .map_err(|_| GitError::Cancelled)?
    }

    /// Read commands only. Nonzero exits are returned in `GitOutput`.
    pub fn run(&self, inv: Invocation, c: CancelToken) -> impl Future<Output = Result<GitOutput, GitError>> {
        self.run_with_stop(inv, c.child())
    }

    async fn run_with_stop(&self, inv: Invocation, stop: CancelToken) -> Result<GitOutput, GitError> {
        if !inv.classes().is_read() {
            return Err(GitError::Job(ned_proc::JobError::Unsupported));
        }
        let task_ctx = Arc::clone(self.ctx());
        lanes::spawn_abortable(self.ctx(), async move {
            lanes::read_with_stop(&task_ctx, &inv, stop).await
        })
        .await
    }

    /// Expand collapsed directories locally or use the SSH host's snapshot listing.
    pub async fn untracked_in(
        &self,
        dirs: &[RepoPath],
        cancel: CancelToken,
    ) -> Result<Vec<RepoPath>, GitError> {
        let ctx = self.ctx();
        let dirs = dirs.to_vec();
        if crate::remote::is_remote(&ctx.paths.worktree) {
            let snapshot = self
                .wait_for(Scopes::STATUS, &cancel, RepoSnapshot::host_leaves_ready)
                .await?;
            let leaves = snapshot.raw().host_untracked.clone().ok_or_else(|| {
                GitError::parse(
                    "ls-files",
                    "the host's untracked listing is incomplete; select individual files",
                )
            })?;
            return ctx
                .core
                .cpu
                .run(ned_base::Prio::Interactive, cancel, move |_| {
                    let selected = snapshot::Pathspecs::new(&dirs);
                    leaves
                        .split(|&b| b == 0)
                        .filter(|path| !path.is_empty() && selected.covers(path))
                        .map(RepoPath::from_bytes)
                        .collect()
                })
                .await
                .map_err(|_| GitError::Cancelled);
        }
        let worktree = ctx.paths.worktree.clone();
        let local = ctx.core.config.local_config_only;
        ctx.core
            .cpu
            .run(ned_base::Prio::Io, cancel, move |_| {
                let repo = crate::gix_reads::open(&worktree, local)?;
                crate::gix_reads::untracked_in(&repo, &dirs)
            })
            .await
            .map_err(|_| GitError::Cancelled)?
    }

    /// After confirmation, reject deletion if the index now tracks a path or the host listing is stale.
    pub async fn check_untracked(
        &self,
        snapshot: &RepoSnapshot,
        files: &[PathBuf],
        cancel: CancelToken,
    ) -> Result<(), GitError> {
        let ctx = self.ctx();
        if crate::remote::is_remote(&ctx.paths.worktree) {
            if let Some(stamp) = &snapshot.raw().host_index
                && crate::remote::index_matches(&ctx.paths.git_dir, stamp, &cancel).await?
            {
                return Ok(());
            }
            return Err(GitError::Repository(
                "The host index changed; refresh status before deleting".into(),
            ));
        }
        let worktree = ctx.paths.worktree.clone();
        let local = ctx.core.config.local_config_only;
        let files = files.to_vec();
        ctx.core
            .cpu
            .run(ned_base::Prio::Io, cancel, move |_| {
                use gix::bstr::ByteSlice;
                let repo = crate::gix_reads::open(&worktree, local)?;
                let index = repo.index_or_empty().map_err(GitError::repository)?;
                for file in files {
                    let relative = file.strip_prefix(&worktree).map_err(GitError::repository)?;
                    let path = crate::blobs::repo_path(relative)?;
                    if index.entry_index_by_path(path.as_bytes().as_bstr()).is_ok() {
                        return Err(GitError::Repository(
                            format!("{path} is now tracked; refresh status before deleting").into(),
                        ));
                    }
                }
                Ok(())
            })
            .await
            .map_err(|_| GitError::Cancelled)?
    }

    /// An empty name selects the root.
    pub async fn index_entries(
        &self,
        paths: &[RepoPath],
        cancel: CancelToken,
    ) -> Result<IndexEntries, GitError> {
        if paths.is_empty() {
            return Ok(IndexEntries::new());
        }
        let ctx = self.ctx();
        // Local index reads bypass the read queue, including the last check before unlinking.
        if ctx.runner.retired.is_cancelled() {
            return Err(GitError::Closed);
        }
        if !crate::remote::is_remote(&ctx.paths.git_dir) {
            let (index, paths) = (ctx.paths.git_dir.join("index"), paths.to_vec());
            let read = ctx.core.cpu.run(ned_base::Prio::Io, cancel.clone(), move |_| {
                crate::gix_reads::index_entries(&index, &paths)
            });
            if let Some(entries) = read.await.map_err(|_| GitError::Cancelled)? {
                return Ok(entries);
            }
        }
        let mut args: Vec<std::ffi::OsString> = ["ls-files", "--stage", "-z", "--"].map(Into::into).into();
        let all = paths.iter().any(|p| p.as_bytes().is_empty());
        if !all && crate::ops::paths_fit(paths.iter()) {
            args.extend(paths.iter().map(RepoPath::to_os_string));
        }
        let out = self.run(Invocation::read(args), cancel).await?;
        let out = out.complete_stdout("ls-files")?;
        let selected = snapshot::Pathspecs::new(paths);
        let mut found = IndexEntries::new();
        for record in out.split(|&b| b == 0).filter(|record| !record.is_empty()) {
            let (path, entry) = staged_entry(record)
                .ok_or_else(|| GitError::parse("ls-files", "an entry without its mode, object and path"))?;
            if all || selected.covers(path.as_bytes()) {
                found.entry(path).or_default().push(entry);
            }
        }
        Ok(found)
    }

    /// Git detects renames only when `paths` includes both names.
    pub async fn diff_now(
        &self,
        staged: bool,
        paths: &[RepoPath],
        cancel: CancelToken,
    ) -> Result<DiffSet, GitError> {
        let out = self
            .run(actor::diff_invocation(staged, Some(paths)), cancel.clone())
            .await?;
        let parse = move |_: &CancelToken| complete_diff(out, staged);
        self.ctx()
            .core
            .cpu
            .run(ned_base::Prio::Interactive, cancel, parse)
            .await
            .map_err(|_| GitError::Cancelled)?
    }

    /// Publishes confirmed filesystem deletions while a write can still hold up the next status scan.
    pub async fn removed_untracked(&self, paths: Vec<RepoPath>) -> Result<Generation, GitError> {
        let (done, published) = oneshot::channel();
        self.ctx().tell(Command::RemovedUntracked(paths, done));
        published.await.map_err(|_| GitError::Closed)
    }

    /// Dropping the future leaves the write queued or running. Eligible writes report
    /// [`RepoEvent::Busy`] before retrying a lock.
    pub async fn write(&self, op: WriteOp) -> Result<WriteOutcome, GitError> {
        self.write_cancellable(op, CancelToken::detached()).await
    }

    pub async fn write_cancellable(
        &self,
        op: WriteOp,
        cancel: CancelToken,
    ) -> Result<WriteOutcome, GitError> {
        lanes::write(self.ctx(), op, None, cancel).await
    }

    pub fn internal_jobs(&self) -> Vec<InternalJob> {
        self.ctx().lanes.internal.lock().clone()
    }

    /// Queues a cancellable write with an output observer for each attempt.
    pub async fn write_watching(
        &self,
        op: WriteOp,
        cancel: CancelToken,
        observe: impl Fn() -> crate::cli::Watcher + Send + Sync + 'static,
    ) -> Result<WriteOutcome, GitError> {
        lanes::write(self.ctx(), op, Some(Box::new(move |_| observe())), cancel).await
    }

    /// Superproject pulls take the Write lane. Submodule transfers share their own queue.
    pub async fn network(
        &self,
        op: NetworkOp,
        progress: ProgressFn,
        c: CancelToken,
    ) -> Result<WriteOutcome, GitError> {
        let remote = op.remote().into();
        let observe: lanes::Observe = Box::new(move |ctx| lanes::progress_watcher(ctx, &remote, &progress));
        lanes::network(self.ctx(), op, observe, c).await
    }

    /// The observer receives both pipes instead of parsed progress events.
    pub async fn network_watching(
        &self,
        op: NetworkOp,
        c: CancelToken,
        observe: impl Fn() -> crate::cli::Watcher + Send + Sync + 'static,
    ) -> Result<WriteOutcome, GitError> {
        lanes::network(self.ctx(), op, Box::new(move |_| observe()), c).await
    }

    /// A blocked sink pauses Git through its pipe and frees the read permit.
    /// Sending a batch to a closed sink cancels the stream.
    pub fn stream<Q: StreamQuery>(&self, q: Q, sink: BatchSink<Q::Batch>, c: CancelToken) -> StreamHandle {
        lanes::stream(self.ctx(), q, sink, c.child())
    }

    /// Checkpoints serialize per worktree and keep status visible to the refresh planner.
    pub async fn checkpoint_lane(&self) -> CheckpointLane {
        let pending = self.ctx().lanes.enter();
        let guard = Arc::clone(&self.ctx().lanes.checkpoint).lock_owned().await;
        CheckpointLane {
            repo: self.clone(),
            _interest: self.interest(Scopes::STATUS),
            _guard: guard,
            _pending: pending,
        }
    }

    pub fn stats(&self) -> RepoStats {
        let counters = &self.ctx().counters;
        RepoStats {
            refreshes: counters.refreshes.load(Ordering::SeqCst),
            targeted: counters.targeted.load(Ordering::SeqCst),
            git_calls: counters.git_calls.load(Ordering::SeqCst),
            writes: counters.writes.load(Ordering::SeqCst),
            index_refreshes: counters.index_refreshes.load(Ordering::SeqCst),
        }
    }

    /// The actor schedules work due from earlier messages before reporting idle.
    pub async fn is_idle(&self) -> bool {
        let (done, wait) = oneshot::channel();
        self.ctx().tell(Command::Idle(done));
        let ctx = self.ctx();
        let Ok((idle, reconciled)) = wait.await else {
            return ctx.lanes.is_idle();
        };
        // A write can finish after the reply, before the actor receives Wrote.
        idle && ctx.lanes.is_idle() && reconciled == ctx.counters.writes.load(Ordering::SeqCst)
    }
}

/// An omitted file could have an overlapping change.
fn complete_diff(out: GitOutput, staged: bool) -> Result<DiffSet, GitError> {
    Ok(diff::index_diff(&out.complete_stdout("diff")?, false, staged))
}

/// A record of `ls-files --stage -z`: `MODE OID STAGE<TAB>PATH`.
pub fn staged_entry(record: &[u8]) -> Option<(RepoPath, IndexEntry)> {
    let tab = memchr::memchr(b'\t', record)?;
    let mut fields = std::str::from_utf8(&record[..tab]).ok()?.split(' ');
    let entry = IndexEntry {
        mode: u32::from_str_radix(fields.next()?, 8).ok()?,
        oid: fields.next()?.to_owned(),
        stage: fields.next()?.parse().ok()?,
    };
    if entry.stage > 3 || fields.next().is_some() || entry.oid.is_empty() || record.len() == tab + 1 {
        return None;
    }
    Some((RepoPath::from_bytes(&record[tab + 1..]), entry))
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Demand {
    Shown(Scopes),
    Retry(Scopes),
    HiddenStatus,
}

/// A buffer's demand for refreshes, active until dropped.
pub struct Interest {
    repo: RepoHandle,
    demand: Demand,
}

impl Interest {
    pub fn scopes(&self) -> Scopes {
        match self.demand {
            Demand::Shown(scopes) | Demand::Retry(scopes) => scopes,
            Demand::HiddenStatus => Scopes::STATUS_BUFFER,
        }
    }

    pub fn repo(&self) -> &RepoHandle {
        &self.repo
    }
}

impl fmt::Debug for Interest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Interest").field("demand", &self.demand).finish()
    }
}

impl Drop for Interest {
    fn drop(&mut self) {
        self.repo.ctx().tell(Command::Unwant(self.demand));
    }
}

/// Save the message before finishing. Dropping an unfinished session aborts the
/// command so it cannot hold the Write lane or `index.lock` indefinitely.
#[derive(Debug)]
pub struct EditorSession {
    file: PathBuf,
    /// The tree Git handed the sleeping editor, captured before releasing the write lane.
    pub index_tree: Option<String>,
    job: JobHandle,
    files: mpsc::Receiver<(PathBuf, Option<String>)>,
}

impl EditorSession {
    pub(crate) fn new(
        file: PathBuf,
        index_tree: Option<String>,
        job: JobHandle,
        files: mpsc::Receiver<(PathBuf, Option<String>)>,
    ) -> Self {
        Self {
            file,
            index_tree,
            job,
            files,
        }
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    /// For ned's editor, rejecting the message fails the command with [`GitError::EditCancelled`].
    pub fn finish(self, accept: bool) -> Result<(), GitError> {
        let answer: &'static [u8] = if accept { b"done\n" } else { b"cancel\n" };
        self.job.write(Bytes::from_static(answer))?;
        Ok(())
    }

    /// Accept this file without closing Git's input between successive edits.
    pub async fn accept_and_wait(&mut self) -> Result<bool, GitError> {
        self.job.write(Bytes::from_static(b"done\n"))?;
        let file = tokio::select! {
            _ = self.job.exited() => None,
            file = self.files.recv() => file,
        };
        let Some((file, tree)) = file else {
            return Ok(false);
        };
        self.file = file;
        self.index_tree = tree;
        Ok(true)
    }

    /// Report an editor failure on stderr when the session ends without a user decision.
    pub fn fail(self, reason: &str) -> Result<(), GitError> {
        // The editor reads one line.
        let reason = reason.replace(['\n', '\r'], " ");
        self.job.write(Bytes::from(format!("fail {reason}\n")))?;
        Ok(())
    }
}

impl Drop for EditorSession {
    fn drop(&mut self) {
        // Drain any queued reply. EOF without an answer fails the edit.
        self.job.close_stdin();
    }
}

#[derive(Debug)]
pub struct EditorWait(oneshot::Receiver<EditorSession>);

impl EditorWait {
    pub(crate) fn new(opened: oneshot::Receiver<EditorSession>) -> Self {
        Self(opened)
    }

    /// The session, once git opens the message; `None` when the command ended without opening it (it
    /// failed, or `--no-edit`). Dropping the wait instead aborts the command when it opens the message.
    pub async fn opened(self) -> Option<EditorSession> {
        self.0.await.ok()
    }
}

#[derive(Debug)]
pub struct StreamHandle {
    done: oneshot::Receiver<Result<(), GitError>>,
    cancel: CancelToken,
}

impl StreamHandle {
    pub(crate) fn new(done: oneshot::Receiver<Result<(), GitError>>, cancel: CancelToken) -> Self {
        Self { done, cancel }
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub async fn finished(self) -> Result<(), GitError> {
        self.done.await.unwrap_or(Err(GitError::Closed))
    }
}

/// The Checkpoint lane, held: commands on a temporary index (`GIT_INDEX_FILE`), never on the main one.
pub struct CheckpointLane {
    repo: RepoHandle,
    _interest: Interest,
    _guard: tokio::sync::OwnedMutexGuard<()>,
    _pending: lanes::Pending,
}

impl fmt::Debug for CheckpointLane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckpointLane").finish_non_exhaustive()
    }
}

impl CheckpointLane {
    /// Run against the temporary index. A nonzero exit is returned in `GitOutput`.
    pub async fn run(&self, inv: Invocation, index: &Path, c: CancelToken) -> Result<GitOutput, GitError> {
        let index = match ned_platform::fs::ssh::RemoteName::parse(index) {
            Some(name) => std::ffi::OsString::from(ned_platform::path::shown(name.path()).as_ref()),
            None => index.as_os_str().to_owned(),
        };
        let inv = inv.env("GIT_INDEX_FILE", Some(index));
        let ctx = self.repo.ctx();
        let task_ctx = Arc::clone(ctx);
        lanes::spawn_abortable(ctx, async move { lanes::checkpoint(&task_ctx, &inv, c).await }).await
    }
}

#[cfg(test)]
mod tests {
    use ned_proc::{ExitInfo, ExitStatus};

    use super::*;

    #[test]
    fn a_host_index_record_keeps_the_conflict_stage_and_mode() {
        let oid = "1".repeat(40);
        let record = format!("100755 {oid} 2\tfile with\ttab");
        assert_eq!(
            staged_entry(record.as_bytes()),
            Some((
                RepoPath::from("file with\ttab"),
                IndexEntry {
                    mode: 0o100755,
                    oid,
                    stage: 2
                }
            ))
        );
        assert_eq!(staged_entry(b"100644 missing-stage\tfile"), None);
    }

    #[test]
    fn a_cut_reread_cannot_rule_out_an_overlap_in_a_later_file() {
        let out = GitOutput {
            exit: ExitInfo {
                status: ExitStatus::Code(0),
                ..ExitInfo::NOT_STARTED
            },
            stdout: Bytes::from_static(b"diff --git a a\n--- a\n+++ a\n@@ -1 +1 @@\n-x\n+y\n"),
            stderr: Bytes::new(),
            truncated: true,
            edit_cancelled: false,
        };
        assert!(complete_diff(out, false).is_err());
    }
}
