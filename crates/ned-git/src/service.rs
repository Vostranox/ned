// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! One Git service per editor, one actor per worktree. Limit concurrent refreshes
//! across worktrees so active agents cannot exhaust the machine.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use arc_swap::ArcSwap;
use ned_base::{CancelToken, Clock, CpuPool, Prio};
use ned_platform::watch::WatchHub;
use ned_proc::Jobs;
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, RwLock, Semaphore, broadcast, mpsc, watch};
use tokio_util::bytes::Bytes;

use crate::cli::version::{GitVersion, Versions};
use crate::cli::{Invocation, Runner, WorktreeMove};
use crate::error::GitError;
use crate::gix_reads;
use crate::programs::{Guard, ProgramTrust};
use crate::repo::lanes::{self, Lanes};
use crate::repo::retry::{LOCK_RETRY, LockSnapshot};
use crate::repo::snapshot::{self, Head, Parts, RepoSnapshot};
use crate::repo::{Counters, RepoCtx, RepoEvent, RepoHandle, RepoPaths, Scopes, WeakRepo, actor, upkeep};

/// A subscriber that falls more than this many events behind misses updates.
const EVENTS: usize = 256;

#[derive(Clone)]
pub struct GitDeps {
    pub rt: Handle,
    pub cpu: CpuPool,
    pub jobs: Jobs,
    pub watch: WatchHub,
    pub clock: Arc<dyn Clock>,
    pub trust: Arc<dyn ProgramTrust>,
}

impl std::fmt::Debug for GitDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitDeps").finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct GitConfig {
    /// Look up program names on the child's `PATH`.
    pub git: OsString,
    /// Refreshes running at once across every worktree.
    pub refresh_cap: usize,
    /// git processes a worktree's Read lane runs at once.
    pub read_cap: usize,
    /// Silence timeout for background reads. Streams and interactive blob reads are exempt.
    pub read_silence: Duration,
    pub cache_dir: Option<PathBuf>,
    /// Match isolated Git commands by reading only repository configuration in process.
    pub local_config_only: bool,
    /// Total time spent waiting for another Git process's lock across retries.
    pub lock_retry: Duration,
    /// Quiet period before checking for stale index stat data. `None` disables upkeep.
    pub index_quiet: Option<Duration>,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            git: OsString::from("git"),
            refresh_cap: 3,
            read_cap: lanes::READ_CAP,
            read_silence: Duration::from_secs(60),
            cache_dir: None,
            local_config_only: false,
            lock_retry: LOCK_RETRY,
            index_quiet: Some(upkeep::QUIET),
        }
    }
}

pub(crate) struct ServiceCore {
    pub rt: Handle,
    pub cpu: CpuPool,
    /// Hidden scans can block in the filesystem even after yielding their refresh permit.
    pub hidden_io: CpuPool,
    pub jobs: Jobs,
    pub watch: WatchHub,
    pub clock: Arc<dyn Clock>,
    pub trust: Arc<dyn ProgramTrust>,
    pub config: GitConfig,
    // A picker may open and release a repository before its first Git view.
    pub lock_warnings: Mutex<HashMap<PathBuf, VecDeque<Arc<str>>>>,
    refresh_cap: Arc<Semaphore>,
    demand: watch::Sender<RefreshDemand>,
    refreshing: AtomicUsize,
    most_refreshing: AtomicUsize,
}

/// Count foreground work before it enters the semaphore queue. Each hidden read can give
/// its place to just one waiter, even when several worktrees become visible together.
#[derive(Default)]
struct RefreshDemand {
    foreground: usize,
    hidden: Vec<CancelToken>,
}

impl ServiceCore {
    pub fn foreground_refresh(&self) -> ForegroundRefresh {
        self.demand.send_modify(|demand| {
            demand.foreground += 1;
            if demand.foreground + demand.hidden.len() > self.config.refresh_cap.max(1)
                && let Some(read) = demand.hidden.pop()
            {
                read.cancel();
            }
        });
        ForegroundRefresh(self.demand.clone())
    }

    /// Hidden refreshes must not queue ahead of foreground requests.
    /// While waiting, the actor can still process changes and restart its debounce timer.
    pub async fn hidden_permit(self: &Arc<Self>) -> Result<RefreshPermit, GitError> {
        let mut demand = self.demand.subscribe();
        let spare = |d: &RefreshDemand| d.foreground + d.hidden.len() < self.config.refresh_cap.max(1);
        loop {
            drop(demand.wait_for(spare).await.map_err(|_| GitError::Closed)?);
            let mut permit = self.refresh_permit().await?;
            // Another actor may have claimed this slot while the semaphore was waking us.
            if self.demand.send_if_modified(|d| {
                if !spare(d) {
                    return false;
                }
                let stop = CancelToken::detached();
                let cancel = stop.child();
                d.hidden.push(cancel.clone());
                permit.hidden = Some(HiddenRefresh { stop, cancel });
                true
            }) {
                return Ok(permit);
            }
        }
    }

    pub async fn refresh_permit(self: &Arc<Self>) -> Result<RefreshPermit, GitError> {
        let permit = Arc::clone(&self.refresh_cap)
            .acquire_owned()
            .await
            .map_err(|_| GitError::Closed)?;
        let now = self.refreshing.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_refreshing.fetch_max(now, Ordering::SeqCst);
        Ok(RefreshPermit {
            _permit: permit,
            core: Arc::clone(self),
            hidden: None,
        })
    }

    pub fn cache_file(&self, worktree: &Path) -> Option<PathBuf> {
        let dir = self.config.cache_dir.as_ref()?;
        Some(dir.join(snapshot::cache_name(worktree)))
    }
}

pub(crate) struct ForegroundRefresh(watch::Sender<RefreshDemand>);

impl Drop for ForegroundRefresh {
    fn drop(&mut self) {
        self.0.send_modify(|d| d.foreground -= 1);
    }
}

/// A foreground request cancels just the running attempt. A stop or timeout
/// cancels its parent too, so the actor knows not to resume the hidden read.
pub(crate) struct HiddenRefresh {
    pub stop: CancelToken,
    pub cancel: CancelToken,
}

pub(crate) struct RefreshPermit {
    _permit: OwnedSemaphorePermit,
    core: Arc<ServiceCore>,
    pub hidden: Option<HiddenRefresh>,
}

impl Drop for RefreshPermit {
    fn drop(&mut self) {
        self.core.refreshing.fetch_sub(1, Ordering::SeqCst);
        if let Some(hidden) = &self.hidden {
            self.core
                .demand
                .send_modify(|d| d.hidden.retain(|t| !t.same(&hidden.cancel)));
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefreshLoad {
    pub running: usize,
    pub most: usize,
}

#[derive(Clone)]
pub struct GitService(Arc<ServiceShared>);

struct ServiceShared {
    core: Arc<ServiceCore>,
    repos: Mutex<HashMap<PathBuf, WeakRepo>>,
    checkout_jobs: Mutex<HashMap<PathBuf, Weak<RwLock<()>>>>,
    moves: broadcast::Sender<RepoPaths>,
    remotes: Mutex<HashMap<PathBuf, Weak<lanes::Remotes>>>,
    versions: Arc<Versions>,
}

// Discovery canonicalizes local directories and keeps the host prefix on remote paths.
fn shared_at<T: Default>(pool: &Mutex<HashMap<PathBuf, Weak<T>>>, dir: &Path) -> Arc<T> {
    let mut shared = pool.lock();
    shared.retain(|_, entry| entry.strong_count() != 0);
    let slot = shared.entry(dir.to_owned()).or_default();
    let value = slot.upgrade().unwrap_or_default();
    *slot = Arc::downgrade(&value);
    value
}

impl std::fmt::Debug for GitService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitService")
            .field("config", &self.0.core.config)
            .field("repos", &self.0.repos.lock().len())
            .finish()
    }
}

impl GitService {
    pub fn new(deps: GitDeps, config: GitConfig) -> Self {
        let core = ServiceCore {
            rt: deps.rt,
            hidden_io: deps.cpu.with_separate_io(),
            cpu: deps.cpu,
            jobs: deps.jobs,
            watch: deps.watch,
            clock: deps.clock,
            trust: deps.trust,
            refresh_cap: Arc::new(Semaphore::new(config.refresh_cap.max(1))),
            demand: watch::channel(RefreshDemand::default()).0,
            config,
            lock_warnings: Mutex::default(),
            refreshing: AtomicUsize::new(0),
            most_refreshing: AtomicUsize::new(0),
        };
        Self(Arc::new(ServiceShared {
            core: Arc::new(core),
            repos: Mutex::new(HashMap::new()),
            checkout_jobs: Mutex::default(),
            moves: broadcast::channel(EVENTS).0,
            remotes: Mutex::default(),
            versions: Arc::default(),
        }))
    }

    /// The initial snapshot may come from cache. Only `HEAD` is fresh.
    pub async fn open(&self, path: &Path) -> Result<RepoHandle, GitError> {
        self.open_cancellable(path, &CancelToken::detached()).await
    }

    pub async fn open_cancellable(&self, path: &Path, cancel: &CancelToken) -> Result<RepoHandle, GitError> {
        let moves = self.0.moves.subscribe();
        let core = Arc::clone(&self.0.core);
        // When `wsl.run_inside` excludes Git, Windows Git can use the WSL share.
        let path =
            ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Git, path).into_owned();
        let local = core.config.local_config_only;
        let (paths, head, programs) = match crate::remote::open(&path, cancel).await {
            Some(found) => {
                let (paths, head, programs) = found?;
                (paths, head, Some(programs))
            }
            None => core
                .cpu
                .run(Prio::Io, cancel.clone(), move |_| {
                    let paths = gix_reads::discover(&path, local)?;
                    let head = gix_reads::head(&gix_reads::open(&paths.worktree, local)?)?;
                    Ok::<_, GitError>((paths, head, None))
                })
                .await
                .map_err(|_| GitError::Cancelled)??,
        };
        let guard = Guard::new(paths.clone(), Arc::clone(&core.trust), programs);
        let jobs = self.checkout_jobs(&paths).map(|lock| (lock, core.rt.clone()));
        let runner = self.runner_at(paths.worktree.clone()).guarded(guard, jobs);
        runner.checked_program(None, cancel).await?;
        if let Some(open) = running(&self.0.repos.lock(), &paths) {
            return Ok(open);
        }
        // The first snapshot already says what the user has not trusted.
        runner.untrusted(cancel).await?;
        let cached = load_cache(&core, &paths, &head).await;
        let warning = interrupted_write(&core, &paths).await;
        let repo = self.start(core, paths, head, cached, runner, moves)?;
        if let Some(advice) = warning {
            repo.ctx().warn_lock(advice);
        }
        Ok(repo)
    }

    /// Save the lock state from before the oldest active write while its job is still alive.
    pub async fn prepare_shutdown(&self) {
        let core = &self.0.core;
        let pending: Vec<_> = self
            .repos()
            .into_iter()
            .filter_map(|repo| {
                let file = core
                    .cache_file(&repo.paths().worktree)?
                    .with_extension("interrupted");
                if crate::remote::is_remote(&repo.paths().worktree) {
                    return None;
                }
                let before = repo
                    .ctx()
                    .lanes
                    .writing
                    .lock()
                    .iter()
                    .min_by_key(|s| s.began)
                    .copied()?;
                Some((file, before.encode()?))
            })
            .collect();
        if pending.is_empty() {
            return;
        }
        let _ = core
            .cpu
            .run(Prio::Io, CancelToken::detached(), move |_| {
                let request = ned_platform::fs::SaveRequest {
                    create_parents: true,
                    new_file_mode: Some(0o600),
                    replace_protected: true,
                    ..ned_platform::fs::SaveRequest::default()
                };
                for (file, bytes) in pending {
                    if let Err(err) = ned_platform::fs::atomic::save_named(&file, &bytes, &request) {
                        tracing::warn!(target: "ned_git", %err, "cannot record interrupted Git write");
                    }
                }
            })
            .await;
    }

    pub async fn trust_changed(&self) {
        for repo in self.repos() {
            let Some(guard) = repo.ctx().runner.guard() else {
                continue;
            };
            if guard.forget_decision().await {
                repo.ctx().emit(RepoEvent::TrustChanged);
                repo.refresh(Scopes::all());
            }
        }
    }

    pub fn repos(&self) -> Vec<RepoHandle> {
        let mut repos = self.0.repos.lock();
        repos.retain(|_, weak| weak.upgrade().is_some());
        repos.values().filter_map(WeakRepo::upgrade).collect()
    }

    /// A move can start in a sibling before anyone has opened the checkout being moved.
    fn checkout_jobs(&self, paths: &RepoPaths) -> Option<Arc<RwLock<()>>> {
        paths
            .movable_cwd()
            .then(|| shared_at(&self.0.checkout_jobs, &paths.worktree))
    }

    /// Wait for the checkout only when Git reaches the front of the write queue.
    /// Keep new jobs out until the caller retires the old handle on success.
    pub fn prepare_move(
        &self,
        repo: &RepoHandle,
        old: &RepoPaths,
        mut git: Invocation,
    ) -> (crate::WriteOp, impl FnOnce() + use<>) {
        git = git.outside_worktree(repo.paths());
        let moving = Arc::new(WorktreeMove::new(self.checkout_jobs(old)));
        git.moving = Some(Arc::clone(&moving));
        let (service, old) = (self.clone(), old.clone());
        (crate::WriteOp::raw(git), move || {
            service.worktree_moved(&old);
            drop(moving);
        })
    }

    /// Retire the handle open at completion, including one opened during the move.
    pub fn worktree_moved(&self, old: &RepoPaths) {
        let mut repos = self.0.repos.lock();
        let _ = self.0.moves.send(old.clone());
        if let Some(repo) = running(&repos, old) {
            repos.remove(&old.worktree);
            repo.retire();
        }
    }

    pub fn runner(&self, dir: &Path) -> Runner {
        let dir = ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Git, dir);
        self.runner_at(dir.into_owned())
    }

    fn runner_at(&self, dir: PathBuf) -> Runner {
        let core = &self.0.core;
        Runner::new(
            core.jobs.clone(),
            core.config.git.clone(),
            dir,
            Arc::clone(&self.0.versions),
        )
    }

    pub async fn version(&self) -> Result<GitVersion, GitError> {
        self.runner_at(std::env::temp_dir()).version().await
    }

    pub fn refresh_load(&self) -> RefreshLoad {
        let core = &self.0.core;
        RefreshLoad {
            running: core.refreshing.load(Ordering::SeqCst),
            most: core.most_refreshing.load(Ordering::SeqCst),
        }
    }

    fn start(
        &self,
        core: Arc<ServiceCore>,
        paths: RepoPaths,
        head: Head,
        cached: Option<Parts>,
        runner: Runner,
        mut moves: broadcast::Receiver<RepoPaths>,
    ) -> Result<RepoHandle, GitError> {
        let mut first = RepoSnapshot::initial(head, cached);
        first.left_out = left_out(&runner);
        let remotes = shared_at(&self.0.remotes, &paths.common_dir);
        let (lanes, queue) = Lanes::new(core.config.read_cap, remotes);
        let (commands, inbox) = mpsc::unbounded_channel();
        let ctx = Arc::new(RepoCtx {
            runner,
            paths,
            core: Arc::clone(&core),
            snapshot: ArcSwap::from_pointee(first),
            events: broadcast::channel(EVENTS).0,
            commands,
            lanes,
            stamps: Mutex::default(),
            rule_files: Mutex::default(),
            counters: Counters::default(),
        });
        let handle = RepoHandle::new(Arc::clone(&ctx));
        {
            let mut repos = self.0.repos.lock();
            // Another open may have started the actor while we loaded the snapshot.
            if let Some(open) = running(&repos, &ctx.paths) {
                return Ok(open);
            }
            // Discovery may have read the old .git file before the move completed.
            while !moves.is_empty() {
                if moves.try_recv().map_err(|_| GitError::Closed)? == ctx.paths {
                    return Err(GitError::Closed);
                }
            }
            repos.retain(|_, weak| weak.upgrade().is_some());
            let replaced = repos.insert(ctx.paths.worktree.clone(), handle.downgrade());
            if let Some(old) = replaced.and_then(|weak| weak.upgrade()) {
                old.retire();
            }
        }
        core.rt.spawn(actor::run(Arc::clone(&ctx), inbox));
        core.rt.spawn(lanes::write_lane(ctx, queue));
        Ok(handle)
    }
}

pub(crate) fn left_out(runner: &Runner) -> Option<Arc<str>> {
    Some(runner.guard()?.left_out()?.names())
}

/// A directory can hold a different checkout after the original worktree moves.
fn running(repos: &HashMap<PathBuf, WeakRepo>, paths: &RepoPaths) -> Option<RepoHandle> {
    let open = repos.get(&paths.worktree)?.upgrade()?;
    (open.paths() == paths).then_some(open)
}

/// Consume only ned's cache marker. Git's locks may still belong to another process.
async fn interrupted_write(core: &ServiceCore, paths: &RepoPaths) -> Option<Arc<str>> {
    let file = core.cache_file(&paths.worktree)?.with_extension("interrupted");
    let paths = paths.clone();
    core.cpu
        .run(Prio::Io, CancelToken::detached(), move |_| {
            let bytes = std::fs::read(&file).ok()?;
            let before = LockSnapshot::decode(&bytes)?;
            let warning = crate::repo::retry::leftover_locks(&paths, before);
            if let Err(err) = std::fs::remove_file(&file) {
                tracing::warn!(target: "ned_git", path = %file.display(), %err, "cannot remove interrupted write marker");
            }
            warning
        })
        .await
        .ok()
        .flatten()
}

async fn load_cache(core: &Arc<ServiceCore>, paths: &RepoPaths, head: &Head) -> Option<Parts> {
    let file = core.cache_file(&paths.worktree)?;
    let worktree = paths.worktree.clone();
    let raw = core
        .cpu
        .run(Prio::Io, CancelToken::detached(), move |_| {
            let bytes = Bytes::from(std::fs::read(&file).ok()?);
            snapshot::decode(&bytes, &worktree)
        })
        .await
        .ok()
        .flatten()?;
    let head = head.clone();
    let parsed = core
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            snapshot::parse_raw(raw, &head)
        })
        .await;
    match parsed {
        Ok(Ok(parts)) => Some(parts),
        Ok(Err(err)) => {
            tracing::debug!(target: "ned_git", %err, "the cached snapshot does not parse");
            None
        }
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetworkOp;

    #[tokio::test]
    async fn linked_worktrees_exclude_fetches_in_both_orders_on_the_same_host_only() {
        let service = GitService::new(
            GitDeps {
                rt: Handle::current(),
                cpu: CpuPool::new(Default::default()),
                jobs: Jobs::null(),
                watch: WatchHub::inert(),
                clock: Arc::new(ned_base::ManualClock::new()),
                trust: Arc::new(crate::NoTrust),
            },
            GitConfig::default(),
        );
        let open = |host: &str, name: &str| {
            let worktree = PathBuf::from(format!("/ssh:{host}:/{name}"));
            let common_dir = PathBuf::from(format!("/ssh:{host}:/main/.git"));
            let git_dir = if name == "main" {
                common_dir.clone()
            } else {
                common_dir.join("worktrees").join(name)
            };
            let runner = service.runner_at(worktree.clone());
            let opened = service.start(
                service.0.core.clone(),
                RepoPaths {
                    worktree,
                    git_dir,
                    common_dir,
                },
                Head::default(),
                None,
                runner,
                service.0.moves.subscribe(),
            );
            opened.unwrap()
        };
        let main = open("one", "main");
        let linked = open("one", "linked");
        let other = open("two", "main");
        let all = NetworkOp::fetch(None, &["--all"]);
        let named = NetworkOp::fetch(Some("origin"), &[]);
        for (first, second) in [(&all, &named), (&named, &all), (&named, &named)] {
            let held = main.ctx().lanes.access_remotes(first.remote_refs()).await;
            let mut waiting = Box::pin(linked.ctx().lanes.access_remotes(second.remote_refs()));
            assert!(futures_util::poll!(&mut waiting).is_pending());
            assert!(
                futures_util::poll!(Box::pin(other.ctx().lanes.access_remotes(second.remote_refs())))
                    .is_ready()
            );
            drop(held);
            assert!(futures_util::poll!(&mut waiting).is_ready());
        }
    }
}
