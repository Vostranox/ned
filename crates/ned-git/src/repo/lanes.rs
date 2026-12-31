// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Per-worktree command queues. Reads and refreshes get separate permits to prevent starvation.
//! Writes run in queue order and survive a dropped caller. Recheck preconditions before each retry.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ned_base::{BatchSink, CancelToken, Prio, TryPushError};
use ned_platform::fs::Stat;
use ned_platform::fs::ssh::RemoteName;
use ned_proc::{ExitInfo, OutputBatch, OutputSink, OutputStream};
use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::bytes::Bytes;

use super::actor::{BY_FILE, Command, IndexChange, IndexObservation};
use super::class::{Classes, Lane};
use super::refresh::{self, Scopes};
use super::retry::{Backoff, LockSnapshot, contended_lock};
use super::snapshot::Pathspecs;
use super::{EditorSession, RepoCtx, RepoEvent, StreamHandle, StreamQuery};
use crate::cli::{GitOutput, Invocation, Watcher, failure_message};
use crate::error::GitError;
use crate::gix_reads;
use crate::ops::{
    EDITOR_MARKER, EditorRequest, Expected, NetworkOp, Precondition, ProgressFn, WriteOp, WriteOutcome,
    WriteParts,
};
use crate::parse::progress::ProgressParser;
use crate::parse::quoted_path::RepoPath;

/// This limit applies separately to interactive reads and refreshes.
pub const READ_CAP: usize = 6;

/// Once this many chunks await decoding, the I/O thread stops draining the pipe.
const STREAM_DEPTH: usize = 4;

/// Delay before listing an interactive read that lacks an activity channel.
pub(crate) const READ_INDICATOR_DELAY: Duration = Duration::from_millis(200);

/// The lane and the caller cancelling a queued write compete to take the job.
type QueuedWrite = Arc<Mutex<Option<WriteJob>>>;

pub(crate) enum LaneMsg {
    Job(QueuedWrite),
    /// Background maintenance can yield to an editor that left this lane.
    Upkeep(QueuedWrite),
    Close,
}

/// Make a fresh output observer for each attempt, so a partial line never crosses attempts.
pub(crate) type Observe = Box<dyn Fn(&RepoCtx) -> Watcher + Send + Sync>;

pub(crate) struct WriteJob {
    op: WriteOp,
    remote: Option<String>,
    observe: Option<Observe>,
    cancel: CancelToken,
    reply: oneshot::Sender<Result<WriteOutcome, GitError>>,
    pending: Pending,
    internal: Option<Internal>,
}

/// Worktrees sharing a common git directory also share their remote-tracking refs.
#[derive(Default)]
pub(crate) struct Remotes {
    all: tokio::sync::RwLock<()>,
    named: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

pub(crate) struct Lanes {
    pub read: Arc<Semaphore>,
    pub refresh: Arc<Semaphore>,
    read_cap: usize,
    pub write: mpsc::UnboundedSender<LaneMsg>,
    pub internal: Arc<Mutex<Vec<super::InternalJob>>>,
    pub writing: Mutex<Vec<LockSnapshot>>,
    modules: Arc<tokio::sync::Mutex<()>>,
    /// A fetch with no named remote may update any remote's refs.
    remotes: Arc<Remotes>,
    network: Mutex<HashMap<Option<String>, Arc<tokio::sync::Mutex<()>>>>,
    pub checkpoint: Arc<tokio::sync::Mutex<()>>,
    /// Writes queued or running, including those that left the Write lane for an editor.
    writes: Arc<AtomicUsize>,
    pending: Arc<AtomicUsize>,
}

impl Lanes {
    pub fn new(read_cap: usize, remotes: Arc<Remotes>) -> (Lanes, mpsc::UnboundedReceiver<LaneMsg>) {
        let read_cap = read_cap.max(1);
        let (write, queue) = mpsc::unbounded_channel();
        let lanes = Lanes {
            read: Arc::new(Semaphore::new(read_cap)),
            refresh: Arc::new(Semaphore::new(read_cap)),
            read_cap,
            write,
            internal: Arc::default(),
            writing: Mutex::default(),
            modules: Arc::default(),
            remotes,
            network: Mutex::new(HashMap::new()),
            checkpoint: Arc::new(tokio::sync::Mutex::new(())),
            writes: Arc::new(AtomicUsize::new(0)),
            pending: Arc::new(AtomicUsize::new(0)),
        };
        (lanes, queue)
    }

    pub fn is_idle(&self) -> bool {
        self.writes_idle()
            && self.pending.load(Ordering::SeqCst) == 0
            && self.read.available_permits() == self.read_cap
            && self.refresh.available_permits() == self.read_cap
    }

    /// A checkpoint also counts as pending between commands while it manages its temporary index.
    pub(crate) fn enter(&self) -> Pending {
        Pending::enter(&self.pending)
    }

    pub fn writes_idle(&self) -> bool {
        self.writes.load(Ordering::SeqCst) == 0
    }

    pub(crate) async fn access_remotes(
        &self,
        key: Option<&str>,
    ) -> (
        Option<tokio::sync::OwnedMutexGuard<()>>,
        Option<tokio::sync::RwLockReadGuard<'_, ()>>,
        Option<tokio::sync::RwLockWriteGuard<'_, ()>>,
    ) {
        match key {
            None => (None, None, None),
            Some("") => (None, None, Some(self.remotes.all.write().await)),
            Some(name) => {
                let queue = Arc::clone(self.remotes.named.lock().entry(name.to_owned()).or_default());
                let named = queue.lock_owned().await;
                (Some(named), Some(self.remotes.all.read().await), None)
            }
        }
    }

    fn remote(&self, remote: Option<&str>) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(self.network.lock().entry(remote.map(str::to_owned)).or_default())
    }
}

/// Kept by the lane, so dropping an internal caller cannot hide a write still in progress.
struct Internal {
    jobs: Arc<Mutex<Vec<super::InternalJob>>>,
    events: tokio::sync::broadcast::Sender<RepoEvent>,
    id: u64,
}

#[derive(Clone, Copy)]
enum ReadLane {
    Interactive,
    Refresh,
}

pub(crate) fn track_read(ctx: &RepoCtx, inv: &Invocation, stop: &CancelToken) -> impl Drop + use<> {
    Internal::track(ctx, inv, stop, Some(ReadLane::Interactive))
}

impl Internal {
    fn register(ctx: &Arc<RepoCtx>, inv: &Invocation, cancel: &CancelToken) -> Option<Self> {
        if inv.activity.get().is_some() {
            return None;
        }
        Some(Self::track(ctx, inv, cancel, None))
    }

    fn track(ctx: &RepoCtx, inv: &Invocation, cancel: &CancelToken, read: Option<ReadLane>) -> Self {
        // Count down to avoid collisions with process log IDs, which count up.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
        let id = NEXT.fetch_sub(1, Ordering::Relaxed);
        let activity = inv.observe();
        if let Some(tx) = inv.activity.get() {
            tx.send_modify(|state| state.internal = true);
        }
        // Keep the mode line stable while the process buffer lists concurrent refresh commands.
        let name: Arc<str> = inv.command().into();
        let operation = match read {
            Some(ReadLane::Refresh) => Arc::from("status"),
            _ => Arc::clone(&name),
        };
        ctx.lanes.internal.lock().push(super::InternalJob {
            activity,
            id,
            name,
            operation,
            stop: cancel.clone(),
            queued: read.is_none(),
        });
        ctx.emit(RepoEvent::InternalJobs);
        Self {
            jobs: Arc::clone(&ctx.lanes.internal),
            events: ctx.events.clone(),
            id,
        }
    }

    fn started(&self) {
        if let Some(item) = self.jobs.lock().iter_mut().find(|w| w.id == self.id) {
            item.queued = false;
        }
        let _ = self.events.send(RepoEvent::InternalJobs);
    }
}

impl Drop for Internal {
    fn drop(&mut self) {
        self.jobs.lock().retain(|w| w.id != self.id);
        let _ = self.events.send(RepoEvent::InternalJobs);
    }
}

pub(crate) struct Pending(Arc<AtomicUsize>);

impl Pending {
    fn enter(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(count))
    }

    fn is_only(&self) -> bool {
        self.0.load(Ordering::SeqCst) == 1
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Dropping the future aborts the task. Count it as pending until the caller takes
/// its result so consecutive reads never appear idle between commands.
pub(crate) fn spawn_abortable<T, F>(ctx: &RepoCtx, f: F) -> impl Future<Output = Result<T, GitError>>
where
    T: Send + 'static,
    F: Future<Output = Result<T, GitError>> + Send + 'static,
{
    struct Abort(Option<tokio::task::AbortHandle>);
    impl Drop for Abort {
        fn drop(&mut self) {
            if let Some(task) = self.0.take() {
                task.abort();
            }
        }
    }
    // Box before building the waiter's future. A command can wait for several Git runners at once.
    let work = Box::pin(f);
    async move {
        let _pending = Pending::enter(&ctx.lanes.pending);
        let task = ctx.core.rt.spawn(work);
        let mut abort = Abort(Some(task.abort_handle()));
        let joined = join(task).await;
        abort.0 = None;
        joined
    }
}

async fn join<T>(task: JoinHandle<Result<T, GitError>>) -> Result<T, GitError> {
    match task.await {
        Ok(result) => result,
        Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
        Err(_) => Err(GitError::Cancelled),
    }
}

pub(crate) async fn read(ctx: &RepoCtx, inv: &Invocation, c: CancelToken) -> Result<GitOutput, GitError> {
    read_with_stop(ctx, inv, c.child()).await
}

pub(super) async fn read_with_stop(
    ctx: &RepoCtx,
    inv: &Invocation,
    stop: CancelToken,
) -> Result<GitOutput, GitError> {
    run_read(ctx, ReadLane::Interactive, inv, &stop, &stop).await
}

pub(crate) async fn refresh_read(
    ctx: &RepoCtx,
    inv: &Invocation,
    cancel: &CancelToken,
    stop: &CancelToken,
) -> Result<GitOutput, GitError> {
    run_read(ctx, ReadLane::Refresh, inv, cancel, stop).await
}

async fn run_read(
    ctx: &RepoCtx,
    lane: ReadLane,
    inv: &Invocation,
    c: &CancelToken,
    stop: &CancelToken,
) -> Result<GitOutput, GitError> {
    let (places, delay) = match lane {
        ReadLane::Interactive => (&ctx.lanes.read, READ_INDICATOR_DELAY),
        ReadLane::Refresh => (&ctx.lanes.refresh, refresh::REFRESH_INDICATOR_DELAY),
    };
    let _permit = tokio::select! {
        () = c.cancelled() => return Err(GitError::Cancelled),
        place = places.acquire() => place.map_err(|_| GitError::Closed)?,
    };
    ctx.counters.git_calls.fetch_add(1, Ordering::SeqCst);
    if inv.activity.get().is_some() {
        return ctx.runner.run(inv, c.clone()).await;
    }
    // Slow refreshes need a stop control even if the view opens after Git stalls.
    let mut activity = inv.observe();
    let run = ctx.runner.run(inv, c.clone());
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => return result,
        () = ctx.core.clock.sleep(delay) => {}
    }
    let _visible = Internal::track(ctx, inv, stop, Some(lane));
    // Use real time for I/O silence. A headless editor can advance its clock by minutes in one turn.
    let silence = ctx.core.config.read_silence;
    loop {
        // Reset the deadline on output so only a silent helper loses its refresh permit.
        tokio::select! {
            biased;
            () = c.cancelled() => return Err(GitError::Cancelled),
            result = &mut run => return result,
            _ = activity.changed() => {}
            () = tokio::time::sleep(silence), if inv.silence_limit => {
                stop.cancel();
                return Err(GitError::Repository(format!(
                    "git {} timed out after {} seconds without output", inv.command(), silence.as_secs()
                ).into()));
            }
        }
    }
}

/// The caller must hold the Checkpoint lane.
pub(crate) async fn checkpoint(
    ctx: &RepoCtx,
    inv: &Invocation,
    c: CancelToken,
) -> Result<GitOutput, GitError> {
    ctx.counters.git_calls.fetch_add(1, Ordering::SeqCst);
    ctx.runner.run(inv, c).await
}

/// Queue immediately so the lane counts the write even before its caller polls the result.
pub(crate) fn write(
    ctx: &Arc<RepoCtx>,
    op: WriteOp,
    observe: Option<Observe>,
    cancel: CancelToken,
) -> impl Future<Output = Result<WriteOutcome, GitError>> + use<> {
    enqueue(ctx, op, observe, cancel, None, LaneMsg::Job)
}

fn enqueue(
    ctx: &Arc<RepoCtx>,
    op: WriteOp,
    observe: Option<Observe>,
    cancel: CancelToken,
    remote: Option<String>,
    message: fn(QueuedWrite) -> LaneMsg,
) -> impl Future<Output = Result<WriteOutcome, GitError>> + use<> {
    let (reply, mut wait) = oneshot::channel();
    let job = Arc::new(Mutex::new(Some(WriteJob {
        internal: Internal::register(ctx, op.invocation(), &cancel),
        op,
        remote,
        observe,
        cancel: cancel.clone(),
        reply,
        pending: Pending::enter(&ctx.lanes.writes),
    })));
    let queued = Arc::downgrade(&job);
    let sent = ctx.lanes.write.send(message(job)).map_err(|_| GitError::Closed);
    async move {
        sent?;
        tokio::select! {
            result = &mut wait => result.map_err(|_| GitError::Closed)?,
            () = cancel.cancelled() => {
                // Only one side can take the job. Once running, wait for git's cleanup and final output.
                if queued.upgrade().and_then(|slot| slot.lock().take()).is_some() {
                    return Err(GitError::Cancelled);
                }
                wait.await.map_err(|_| GitError::Closed)?
            }
        }
    }
}

pub(super) fn refresh_index(ctx: &Arc<RepoCtx>) {
    let write = enqueue(
        ctx,
        WriteOp::refresh_index(),
        None,
        CancelToken::detached(),
        None,
        LaneMsg::Upkeep,
    );
    let worktree = ctx.paths.worktree.clone();
    ctx.core.rt.spawn(async move {
        if let Err(err) = write.await {
            tracing::debug!(target: "ned_git", worktree = %worktree.display(), %err, "the index refresh failed");
        }
    });
}

pub(crate) async fn network(
    ctx: &Arc<RepoCtx>,
    op: NetworkOp,
    observe: Observe,
    c: CancelToken,
) -> Result<WriteOutcome, GitError> {
    let inv = op.invocation().clone();
    let precondition = op.precondition.clone();
    if inv.classes().lane() == Lane::Write {
        let mut write = WriteOp::raw(inv);
        write.precondition = precondition;
        return enqueue(
            ctx,
            write,
            Some(observe),
            c,
            op.remote_refs().map(str::to_owned),
            LaneMsg::Job,
        )
        .await;
    }
    let modules = inv.classes().contains(Classes::SUBMODULES);
    let lane = if modules {
        Arc::clone(&ctx.lanes.modules)
    } else {
        ctx.lanes.remote(op.queue_key())
    };
    let task_ctx = Arc::clone(ctx);
    let pending = Pending::enter(&ctx.lanes.pending);
    join(ctx.core.rt.spawn(async move {
        let ctx = task_ctx;
        let _pending = pending;
        let _lane = tokio::select! {
            guard = lane.lock_owned() => guard,
            () = c.cancelled() => return Err(GitError::Cancelled),
        };
        let _access = tokio::select! {
            access = ctx.lanes.access_remotes(op.remote_refs()) => access,
            () = c.cancelled() => return Err(GitError::Cancelled),
        };
        still_holds(precondition.as_ref(), &c).await?;
        let began = Writing::begin(&ctx).await;
        let watcher = observe(&ctx);
        let result = ctx
            .runner
            .run_watching(&inv, c, Some(watcher))
            .await
            .and_then(|out| {
                // A missing remote tip is a warning. request-pull still prints the complete message.
                if inv.args().first().is_some_and(|a| a == "request-pull")
                    && out.code() == Some(1)
                    && !out.stdout.trim_ascii().is_empty()
                {
                    Ok(out)
                } else {
                    out.checked(&inv.command())
                }
            });
        wrote(&ctx, result, &inv, Vec::new(), None, began).await
    }))
    .await
}

/// Record active writes before shutdown can kill them. The runtime may exit before lock cleanup.
struct Writing {
    ctx: Arc<RepoCtx>,
    start: LockSnapshot,
}

impl Writing {
    async fn begin(ctx: &Arc<RepoCtx>) -> Self {
        let start = ctx.paths.lock_snapshot(&ctx.core.cpu).await;
        ctx.lanes.writing.lock().push(start);
        Self {
            ctx: ctx.clone(),
            start,
        }
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        let mut active = self.ctx.lanes.writing.lock();
        if let Some(i) = active.iter().position(|t| *t == self.start) {
            active.swap_remove(i);
        }
    }
}

async fn wrote(
    ctx: &RepoCtx,
    mut result: Result<GitOutput, GitError>,
    inv: &Invocation,
    files: Vec<RepoPath>,
    index: Option<IndexChange>,
    began: Writing,
) -> Result<WriteOutcome, GitError> {
    if let Err(GitError::Stopped { locks, .. }) = &mut result {
        *locks = tokio::time::timeout(
            refresh::BUSY_HOLD,
            ctx.paths.leftover_locks(&ctx.core.cpu, began.start),
        )
        .await
        .ok()
        .flatten();
        // A stop can race publication. The shared stash tip cannot identify which changes were saved.
        if super::stash::is_push(inv) {
            let warning = super::stash::CHECK_STASH;
            *locks = Some(match locks.take() {
                Some(advice) => format!("{warning} {advice}").into(),
                None => warning.into(),
            });
        }
        if let Some(advice) = locks {
            tracing::warn!(target: "ned_git", "{advice}");
            if inv.activity.get().is_none_or(|tx| tx.borrow().internal) {
                ctx.warn_lock(Arc::clone(advice));
            }
        }
    }
    // The actor can reconsider deferred upkeep as soon as it receives Wrote.
    drop(began);
    let write = ctx.counters.writes.fetch_add(1, Ordering::SeqCst) + 1;
    let affected = inv.classes().affected();
    let first = if inv.first.is_empty() && (BY_FILE | Scopes::SEQUENCE).contains(affected) {
        if ctx.snapshot.load().sequence.is_some() {
            affected & BY_FILE
        } else {
            affected
        }
    } else {
        inv.first
    };
    ctx.tell(Command::Wrote {
        write,
        affected,
        first,
        dropped: result.as_ref().ok().and_then(|out| dropped_stash(inv, out)),
        files,
        index: index.map(Box::new),
    });
    result.map(|output| WriteOutcome { output, write })
}

/// Git reports the commit it actually removed, even if another program changed the reflog before it ran.
fn dropped_stash(inv: &Invocation, out: &GitOutput) -> Option<(usize, String)> {
    let [stash, drop, selector] = inv.args() else {
        return None;
    };
    if stash != "stash" || drop != "drop" {
        return None;
    }
    let index = super::stash::position(selector.to_str()?)?;
    Some((index, crate::parse::log::dropped_oid(&out.stdout)?.to_owned()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct IndexState {
    stamp: Option<Stat>,
    /// The digest of its entries outside the write's files ([`gix_reads::index_digest`]).
    digest: u64,
}

/// Index observations only save refresh work. Bound them by the normal write hold.
async fn index_read<T: Send + 'static>(
    ctx: &RepoCtx,
    cancel: &CancelToken,
    read: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let check = ctx.core.cpu.run(Prio::Io, cancel.clone(), move |_| read());
    tokio::time::timeout(refresh::BUSY_HOLD, check).await.ok()?.ok()?
}

async fn index_state(ctx: &RepoCtx, files: &[RepoPath], cancel: &CancelToken) -> Option<IndexState> {
    let index = ctx.paths.git_dir.join("index");
    let files = files.to_vec();
    index_read(ctx, cancel, move || {
        let stamp = refresh::stamp(&index);
        let digest = gix_reads::index_digest(&index, &Pathspecs::new(&files))?;
        (refresh::stamp(&index) == stamp).then_some(IndexState { stamp, digest })
    })
    .await
}

/// A missing observation forces a full refresh. Even a stopped write gets a check,
/// unless cancellation arrives during the check itself.
async fn index_and_lock(ctx: &RepoCtx, cancel: &CancelToken) -> Option<IndexObservation> {
    let cancel = if cancel.is_cancelled() {
        CancelToken::detached()
    } else {
        cancel.clone()
    };
    let dir = ctx.paths.git_dir.clone();
    index_read(ctx, &cancel, move || {
        let meta = ned_platform::fs::if_present(std::fs::symlink_metadata(dir.join("index"))).ok()?;
        Some(IndexObservation {
            stamp: meta.as_ref().map(ned_platform::fs::local::stat_of),
            lock: dir.join("index.lock").try_exists().ok()?,
        })
    })
    .await
}

/// Queue the lane release before waking the caller. Otherwise its next refresh
/// can still see a slow writer and return the snapshot from before the write.
async fn finish_write(
    ctx: &RepoCtx,
    cancel: &CancelToken,
    reply: oneshot::Sender<Result<WriteOutcome, GitError>>,
    result: Result<WriteOutcome, GitError>,
) {
    ctx.tell(Command::LaneFree(index_and_lock(ctx, cancel).await));
    let _ = reply.send(result);
}

pub(super) fn progress_watcher(ctx: &RepoCtx, remote: &Arc<str>, progress: &ProgressFn) -> Watcher {
    let mut parser = ProgressParser::default();
    let events = ctx.events.clone();
    let remote = Arc::clone(remote);
    let progress = Arc::clone(progress);
    Box::new(move |stream, bytes| {
        if stream != OutputStream::Stderr {
            return;
        }
        for event in parser.push(bytes) {
            progress(&event);
            let _ = events.send(RepoEvent::Progress {
                remote: Arc::clone(&remote),
                event,
            });
        }
    })
}

pub(crate) async fn write_lane(ctx: Arc<RepoCtx>, mut queue: mpsc::UnboundedReceiver<LaneMsg>) {
    while let Some(message) = queue.recv().await {
        // Shutdown normally drains writes. A moved checkout cannot use its old cwd again.
        if ctx.runner.retired.is_cancelled() {
            break;
        }
        let (slot, upkeep) = match message {
            LaneMsg::Close => break,
            LaneMsg::Job(slot) => (slot, false),
            LaneMsg::Upkeep(slot) => (slot, true),
        };
        let Some(job) = slot.lock().take() else { continue };
        if upkeep {
            // An editor can leave the lane with a write in flight. Network writes can also overlap.
            if !job.pending.is_only() || !ctx.lanes.writing.lock().is_empty() {
                let _ = job.reply.send(Err(GitError::Cancelled));
                continue;
            }
            ctx.counters.index_refreshes.fetch_add(1, Ordering::SeqCst);
        }
        run_job(&ctx, job).await;
    }
}

async fn run_job(ctx: &Arc<RepoCtx>, job: WriteJob) {
    if let Err(err) = super::stash::check_paths(&job.op, &ctx.runner) {
        let _ = job.reply.send(Err(err));
        return;
    }
    // Pull must keep its place among writes, even while another worktree fetches.
    let _access = if let Some(remote) = job.remote.as_deref() {
        tokio::select! {
            access = ctx.lanes.access_remotes(Some(remote)) => Some(access),
            () = job.cancel.cancelled() => {
                let _ = job.reply.send(Err(GitError::Cancelled));
                return;
            }
        }
    } else {
        None
    };
    ctx.tell(Command::LaneBusy);
    let WriteJob {
        mut op,
        remote: _,
        observe,
        cancel,
        reply,
        pending,
        internal,
    } = job;
    if let Some(item) = &internal {
        item.started();
    }
    let files = op.touched().to_vec();
    let precondition = op.precondition.take();
    let WriteParts {
        inv,
        editor,
        expected_stash,
        expected,
    } = op.into_parts();
    if let Some(editor) = editor {
        editor_job(ctx, inv, precondition, editor, cancel, reply, (pending, internal)).await;
        return;
    }
    let began = Writing::begin(ctx).await;
    let watcher = || observe.as_ref().map(|make| make(ctx));
    // Only writes eligible for a path-limited refresh need the extra index reads.
    let guarded = (!files.is_empty() && (BY_FILE | Scopes::SEQUENCE).contains(inv.classes().affected()))
        .then_some(files.as_slice());
    let (result, index) = if let Some(stash) = expected_stash {
        (
            super::stash::drop_stash(
                &ctx.core.cpu,
                &ctx.paths.common_dir,
                &ctx.runner,
                *stash,
                cancel.clone(),
            )
            .await,
            None,
        )
    } else {
        with_retries(
            ctx,
            &inv,
            precondition.as_ref(),
            &cancel,
            watcher,
            guarded,
            &expected,
        )
        .await
    };
    let outcome = wrote(ctx, result, &inv, files, index, began).await;
    finish_write(ctx, &cancel, reply, outcome).await;
}

/// The lock holder may publish a different tip. A confirmed deletion or reset
/// must not apply to that tip. Plain branch deletion rechecks the merge on each try.
fn retryable(inv: &Invocation) -> bool {
    if inv.classes().contains(Classes::NETWORK) {
        return false;
    }
    let args = crate::cli::display::command_args(inv.args());
    let mut options = args
        .iter()
        .skip(1)
        .take_while(|arg| *arg != "--")
        .map(|arg| arg.as_encoded_bytes());
    match args.first().and_then(|a| a.to_str()) {
        Some("submodule") => false,
        Some("branch") => {
            let rename_or_copy = options
                .clone()
                .any(|arg| matches!(arg, b"--move" | b"--copy") || short_flag(arg, b"mMcC", b'u'));
            rename_or_copy || !options.any(|arg| arg == b"--force" || short_flag(arg, b"fD", b'u'))
        }
        Some("switch") => !options.any(|arg| {
            arg == b"--force-create" || arg.starts_with(b"--force-create=") || short_flag(arg, b"C", b'c')
        }),
        Some("checkout") => !options.any(|arg| short_flag(arg, b"B", b'b')),
        Some("tag" | "update-ref") => {
            while let Some(arg) = options.next() {
                match arg {
                    b"-d" | b"--delete" => return false,
                    b"-m" | b"--message" | b"-F" | b"--file" | b"-u" | b"--local-user" => {
                        options.next();
                    }
                    _ => {}
                }
            }
            true
        }
        _ => true,
    }
}

/// Short flags can be grouped (`-df`). A flag that takes a name consumes the
/// rest of the argument, so `-bBugfix` creates a branch without resetting it.
fn short_flag(arg: &[u8], wanted: &[u8], takes_name: u8) -> bool {
    let [b'-', flags @ ..] = arg else { return false };
    flags
        .iter()
        .take_while(|&&flag| flag != b'-' && flag != takes_name)
        .any(|flag| wanted.contains(flag))
}

async fn with_retries(
    ctx: &RepoCtx,
    inv: &Invocation,
    precondition: Option<&Precondition>,
    cancel: &CancelToken,
    watcher: impl Fn() -> Option<Watcher>,
    guarded: Option<&[RepoPath]>,
    expected: &Expected,
) -> (Result<GitOutput, GitError>, Option<IndexChange>) {
    let mut backoff = Backoff::new(ctx.core.config.lock_retry);
    let mut contended = false;
    loop {
        let before = match guarded {
            Some(files) if !contended => index_state(ctx, files, cancel).await,
            _ => None,
        };
        if let Err(err) = still_holds(precondition, cancel).await {
            return (Err(err), None);
        }
        if let Err(err) = holds(ctx, expected, cancel).await {
            return (Err(err), None);
        }
        let attempt = if super::stash::is_push(inv) {
            super::stash::push(&ctx.runner, inv, cancel, watcher()).await
        } else {
            ctx.runner.run_watching(inv, cancel.clone(), watcher()).await
        };
        let out = match attempt {
            Ok(out) => out,
            Err(err) => return (Err(err), None),
        };
        let lock = (!out.success() && retryable(inv))
            .then(|| contended_lock(&out.stderr, out.code(), &ctx.paths))
            .flatten();
        let Some(lock) = lock else {
            let index = match (before, guarded) {
                (Some(before), Some(files)) => index_state(ctx, files, cancel)
                    .await
                    .filter(|after| after.digest == before.digest)
                    .map(|after| IndexChange {
                        before: before.stamp,
                        after: after.stamp,
                    }),
                _ => None,
            };
            let result = if out.success() {
                Ok(out)
            } else if let Err(err) = holds(ctx, expected, cancel).await {
                // HEAD or the index entry could have moved between the check and the write.
                Err(err)
            } else {
                out.checked(&inv.command())
            };
            return (result, index);
        };
        // Lock contention makes a targeted refresh unsafe.
        contended = true;
        if let Err(err) = wait_for_lock(ctx, &mut backoff, lock, cancel).await {
            return (Err(err), None);
        }
    }
}

async fn holds(ctx: &RepoCtx, expected: &Expected, cancel: &CancelToken) -> Result<(), GitError> {
    if let Some((path, entry)) = &expected.entry
        && crate::blobs::index_entry(ctx, path, cancel).await?.as_ref() != Some(entry)
    {
        return Err(GitError::IndexMoved);
    }
    if let Some((path, blob)) = &expected.head
        && crate::blobs::head_entry(ctx, path, cancel)
            .await?
            .map(|entry| entry.oid)
            != *blob
    {
        return Err(GitError::HeadMoved);
    }
    Ok(())
}

async fn still_holds(precondition: Option<&Precondition>, cancel: &CancelToken) -> Result<(), GitError> {
    let Some(precondition) = precondition else {
        return Ok(());
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(GitError::Cancelled),
        checked = precondition.check() => checked,
    }
}

async fn wait_for_lock(
    ctx: &RepoCtx,
    backoff: &mut Backoff,
    lock: PathBuf,
    cancel: &CancelToken,
) -> Result<(), GitError> {
    let Some(pause) = backoff.next() else {
        return Err(GitError::Busy { lock });
    };
    ctx.emit(RepoEvent::Busy {
        lock,
        waited: backoff.waited() - pause,
    });
    tokio::select! {
        biased;
        () = ctx.runner.retired.cancelled() => Err(GitError::Closed),
        () = cancel.cancelled() => Err(GitError::Cancelled),
        () = ctx.core.clock.sleep(pause) => Ok(()),
    }
}

/// Retries end when the editor opens so a lock error cannot reopen the session.
async fn editor_job(
    ctx: &Arc<RepoCtx>,
    inv: Invocation,
    precondition: Option<Precondition>,
    editor: EditorRequest,
    cancel: CancelToken,
    reply: oneshot::Sender<Result<WriteOutcome, GitError>>,
    guards: (Pending, Option<Internal>),
) {
    let began = Writing::begin(ctx).await;
    let mut backoff = Backoff::new(ctx.core.config.lock_retry);
    loop {
        let (marker, mut open) = mpsc::channel(1);
        let starting = async {
            still_holds(precondition.as_ref(), &cancel).await?;
            let watcher = editor_watcher(marker, ctx.paths.worktree.clone(), inv.activity.get().cloned());
            ctx.runner.start_job(&inv, cancel.clone(), Some(watcher)).await
        };
        let started = match starting.await {
            Ok(started) => started,
            Err(err) => {
                finish_write(ctx, &cancel, reply, Err(err)).await;
                return;
            }
        };
        let handle = started.handle().clone();
        let mut finish = Box::pin(started.finish());
        tokio::select! {
            result = &mut finish => {
                let lock = match &result {
                    Ok(out) if !out.success() && retryable(&inv) => contended_lock(&out.stderr, out.code(), &ctx.paths),
                    _ => None,
                };
                let result = match lock {
                    Some(lock) => match wait_for_lock(ctx, &mut backoff, lock, &cancel).await {
                        Ok(()) => continue,
                        Err(error) => Err(error),
                    },
                    None => result.and_then(|out| out.checked(&inv.command())),
                };
                let outcome = wrote(ctx, result, &inv, Vec::new(), None, began).await;
                finish_write(ctx, &cancel, reply, outcome).await;
                return;
            }
            Some((file, tree)) = open.recv() => {
                // Check the actual lock. `commit -a`, `--only` and paths can keep it during editing.
                let free = index_and_lock(ctx, &cancel).await.filter(|observed| !observed.lock);
                let keeps_lane = free.is_none();
                if !keeps_lane {
                    // Publish the same lock observation before the editor can queue another write.
                    ctx.tell(Command::LaneFree(free));
                    if let Some(activity) = inv.activity.get() {
                        activity.send_modify(|state| state.released_lane = true);
                    }
                }
                // Only the first request can release the lane. The session receives
                // subsequent files directly, until Git exits or the editor closes.
                let session = EditorSession::new(file, tree, handle, open);
                let _ = editor.opened.send(session);
                if keeps_lane {
                    let result = finish.await.and_then(|out| out.checked(&inv.command()));
                    let outcome = wrote(ctx, result, &inv, Vec::new(), None, began).await;
                    finish_write(ctx, &cancel, reply, outcome).await;
                    return;
                }
                let task_ctx = Arc::clone(ctx);
                ctx.core.rt.spawn(async move {
                    let _guards = guards;
                    let result = finish.await.and_then(|out| out.checked(&inv.command()));
                    let _ = reply.send(wrote(&task_ctx, result, &inv, Vec::new(), None, began).await);
                });
                return;
            }
        }
    }
}

/// An absolute path from remote Git belongs to the worktree's host.
fn edited_file(worktree: &Path, file: &Path) -> PathBuf {
    match RemoteName::parse(worktree) {
        Some(host) if ned_platform::path::is_posix_absolute(file) => host.with_path(file).to_path(),
        _ => worktree.join(file),
    }
}

fn editor_watcher(
    opened: mpsc::Sender<(PathBuf, Option<String>)>,
    worktree: PathBuf,
    activity: Option<tokio::sync::watch::Sender<crate::cli::Activity>>,
) -> Watcher {
    let mut tree = None;
    let mut line = Vec::new();
    Box::new(move |stream, bytes| {
        if stream != OutputStream::Stderr || (opened.is_closed() && activity.is_none()) {
            return;
        }
        for &byte in bytes {
            if byte != b'\n' {
                // Hook output can be arbitrarily long. Keep only potential editor markers.
                if line.len() < 128 * 1024 {
                    line.push(byte);
                }
                continue;
            }
            let text = String::from_utf8_lossy(&line).into_owned();
            line.clear();
            if let Some(oid) = text.strip_prefix(crate::ops::EDITOR_TREE) {
                tree = crate::blobs::is_object_id(oid).then(|| oid.to_owned());
            } else if let Some(file) = text.strip_prefix(EDITOR_MARKER) {
                if let Some(activity) = &activity {
                    activity.send_modify(|state| state.editing = true);
                }
                // Git waits for a reply before requesting the next file.
                let _ = opened.try_send((edited_file(&worktree, Path::new(file)), tree.take()));
            } else if text == crate::ops::EDITOR_FINISHED
                && let Some(activity) = &activity
            {
                activity.send_modify(|state| state.editing = false);
            }
        }
    })
}

pub(crate) fn stream<Q: StreamQuery>(
    ctx: &Arc<RepoCtx>,
    q: Q,
    sink: BatchSink<Q::Batch>,
    stop: CancelToken,
) -> StreamHandle {
    let (done, finished) = oneshot::channel();
    let task_ctx = Arc::clone(ctx);
    // The consumer may stop just this stream and read a smaller result. A
    // user stop belongs to the whole query, including that follow-up read.
    let own = stop.child();
    let cancel = own.clone();
    ctx.core.rt.spawn(async move {
        let result = run_stream(&task_ctx, q, sink, cancel, stop).await;
        let _ = done.send(result);
    });
    StreamHandle::new(finished, own)
}

async fn run_stream<Q: StreamQuery>(
    ctx: &Arc<RepoCtx>,
    q: Q,
    sink: BatchSink<Q::Batch>,
    c: CancelToken,
    stop: CancelToken,
) -> Result<(), GitError> {
    let place = read_place(ctx, &c).await?;
    ctx.counters.git_calls.fetch_add(1, Ordering::SeqCst);
    let inv = q.invocation();
    let observed = inv.activity.get().is_some();
    let _activity = inv.observe();
    let run = stream_batches(ctx, q, sink, c.clone(), &inv, place);
    tokio::pin!(run);
    tokio::select! {
        biased;
        result = &mut run => return result,
        () = ctx.core.clock.sleep(READ_INDICATOR_DELAY), if !observed => {}
    }
    let _visible = track_read(ctx, &inv, &stop);
    tokio::select! {
        biased;
        () = c.cancelled() => Err(GitError::Cancelled),
        result = &mut run => result,
    }
}

async fn stream_batches<Q: StreamQuery>(
    ctx: &Arc<RepoCtx>,
    q: Q,
    sink: BatchSink<Q::Batch>,
    c: CancelToken,
    inv: &Invocation,
    place: OwnedSemaphorePermit,
) -> Result<(), GitError> {
    let mut place = Some(place);
    let (chunks, mut received) = mpsc::channel(STREAM_DEPTH);
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let channel = ChannelSink {
        activity: inv.activity.get().cloned(),
        chunks: Some(chunks),
        stderr: Arc::clone(&stderr),
    };
    let handle = ctx.runner.stream(inv, Box::new(channel), &c).await?;
    let kill = handle.terminate_on_drop();
    let mut decoder = q.decoder();
    loop {
        let chunk = tokio::select! {
            biased;
            () = c.cancelled() => return Err(GitError::Cancelled),
            chunk = received.recv() => chunk,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let (back, batch) = ctx
            .core
            .cpu
            .run(Prio::Background, c.clone(), move |_| {
                let batch = decoder.push(&chunk);
                (decoder, batch)
            })
            .await
            .map_err(|_| GitError::Cancelled)?;
        decoder = back;
        if let Some(batch) = batch? {
            hand_over(ctx, &sink, batch, &mut place, &c).await?;
        }
    }
    handle.started().await.map_err(GitError::Job)?;
    let exit = handle.exited().await;
    kill.disarm();
    // Git has exited. A slow consumer of the last batch must not hold a read permit.
    drop(place);
    if c.is_cancelled() {
        return Err(GitError::Cancelled);
    }
    let rest = ctx
        .core
        .cpu
        .run(Prio::Background, c.clone(), move |_| decoder.finish())
        .await
        .map_err(|_| GitError::Cancelled)??;
    if let Some(batch) = rest {
        hand_over(ctx, &sink, batch, &mut None, &c).await?;
    }
    let stderr = Bytes::from(std::mem::take(&mut *stderr.lock()));
    if q.accepts_exit(&exit, &stderr) {
        return Ok(());
    }
    Err(GitError::Failed {
        command: inv.command().into(),
        status: exit.status,
        message: failure_message(&[], &stderr, exit.status).into(),
        stdout: Bytes::new(),
        stderr,
    })
}

async fn read_place(ctx: &RepoCtx, c: &CancelToken) -> Result<OwnedSemaphorePermit, GitError> {
    tokio::select! {
        biased;
        () = c.cancelled() => Err(GitError::Cancelled),
        permit = Arc::clone(&ctx.lanes.read).acquire_owned() => permit.map_err(|_| GitError::Closed),
    }
}

/// Release the permit while the consumer is blocked. Git waits on its full pipe.
async fn hand_over<B: ned_base::Merge + Send>(
    ctx: &RepoCtx,
    sink: &BatchSink<B>,
    batch: B,
    place: &mut Option<OwnedSemaphorePermit>,
    c: &CancelToken,
) -> Result<(), GitError> {
    let batch = match sink.try_push(batch) {
        Ok(()) => return Ok(()),
        Err(TryPushError::Closed(_)) => return Err(GitError::Cancelled),
        Err(TryPushError::Full(batch)) => batch,
    };
    let held = place.take().is_some();
    tokio::select! {
        biased;
        () = c.cancelled() => return Err(GitError::Cancelled),
        pushed = sink.push(batch) => pushed.map_err(|_| GitError::Cancelled)?,
    }
    if held {
        *place = Some(read_place(ctx, c).await?);
    }
    Ok(())
}

struct ChannelSink {
    activity: Option<tokio::sync::watch::Sender<crate::cli::Activity>>,
    chunks: Option<mpsc::Sender<Bytes>>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

/// Keep the start of the diagnostic and the latest lines, where Git usually explains the failure.
fn keep_stderr(stderr: &mut Vec<u8>, chunk: &[u8]) {
    const LIMIT: usize = 64 * 1024;
    const CUT: &[u8] = b"\n[stderr truncated]\n";
    stderr.extend_from_slice(chunk);
    if stderr.len() > LIMIT {
        let middle = LIMIT / 2;
        stderr.drain(middle..middle + stderr.len() - LIMIT);
        stderr[middle..middle + CUT.len()].copy_from_slice(CUT);
    }
}

impl OutputSink for ChannelSink {
    fn batch(&mut self, batch: OutputBatch) {
        if let Some(activity) = &self.activity {
            activity.send_modify(|state| state.output(&batch.bytes));
        }
        match batch.stream {
            OutputStream::Stderr => keep_stderr(&mut self.stderr.lock(), &batch.bytes),
            OutputStream::Stdout | OutputStream::Pty => {
                // Only the job's I/O thread blocks here.
                if let Some(chunks) = &self.chunks
                    && chunks.blocking_send(batch.bytes).is_err()
                {
                    self.chunks = None;
                }
            }
        }
    }

    fn exited(&mut self, _info: &ExitInfo) {
        self.chunks = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_git_opens_on_a_host_keeps_the_hosts_name() {
        let edited = |worktree, file| edited_file(Path::new(worktree), Path::new(file));
        let todo = "/ssh:me@host:/srv/repo/.git/rebase-merge/git-rebase-todo";
        for file in [
            "/srv/repo/.git/rebase-merge/git-rebase-todo",
            ".git/rebase-merge/git-rebase-todo",
        ] {
            assert_eq!(edited("/ssh:me@host:/srv/repo", file), Path::new(todo), "{file}");
        }
        assert_eq!(
            edited(
                "/ssh:me@host:/srv/linked",
                "/srv/repo/.git/worktrees/linked/COMMIT_EDITMSG"
            ),
            Path::new("/ssh:me@host:/srv/repo/.git/worktrees/linked/COMMIT_EDITMSG")
        );
        assert_eq!(
            edited("/srv/repo", ".git/COMMIT_EDITMSG"),
            Path::new("/srv/repo/.git/COMMIT_EDITMSG")
        );
    }

    #[test]
    fn lock_retries_distinguish_ref_deletion_and_replacement_from_other_writes() {
        let retries = |cmd: &str| retryable(&Invocation::new(Classes::REFS, cmd.split_whitespace()));
        for cmd in [
            "branch submodule HEAD",
            "-C submodule branch x",
            "branch -d topic",
            "branch --delete -- topic",
            "branch -m topic renamed",
            "branch --move --force -- topic renamed",
            "branch --set-upstream-to=origin/foo topic",
            "switch -c topic",
            "checkout -bBugfix",
            "checkout -- -B",
            "tag -a release",
            "tag -a -m -d release",
            "update-ref -m checkpoint refs/ned/checkpoint HEAD",
            "reset --hard HEAD",
            "stash pop",
        ] {
            assert!(retries(cmd), "{cmd}");
        }
        for cmd in [
            "-c x.y=1 --no-pager submodule update",
            "branch -D topic",
            "branch -df topic",
            "branch -f topic HEAD",
            "branch --force topic HEAD",
            "switch -C topic HEAD",
            "switch -qCtopic HEAD",
            "switch --force-create=topic HEAD",
            "checkout -B topic HEAD",
            "tag -d release",
            "tag --delete -- topic",
            "update-ref -d refs/heads/topic",
        ] {
            assert!(!retries(cmd), "{cmd}");
        }
    }
}
