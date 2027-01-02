// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Cache raw blobs by object ID. Only raw blobs can share the `cat-file` reader because
//! the batch protocol reports the unfiltered size. Drain replies to cancelled requests
//! to keep the queue in sync.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use gix::bstr::ByteSlice as _;
use gix::filter::plumbing::pipeline::convert::ToWorktreeOutcome;
use ned_base::{CancelToken, Prio};
use ned_platform::fs::Stat;
use ned_platform::fs::local::stat_of;
use ned_proc::{ExitInfo, JobHandle, OutputBatch, OutputSink, OutputStream};
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};
use tokio_util::bytes::{Buf as _, Bytes, BytesMut};

use crate::cli::version::ProgramKey;
use crate::cli::{Input, Invocation};
use crate::eol::{self, EolRule};
use crate::error::GitError;
use crate::gix_reads;
use crate::parse::quoted_path::RepoPath;
use crate::programs::Programs;
use crate::repo::{RepoCtx, RepoHandle, lanes};

pub const CACHE_BYTES: usize = 64 << 20;

pub const MAX_BLOB: usize = 32 << 20;

/// Idle readers hold their working directory and pack files open.
const BATCH_IDLE: Duration = Duration::from_secs(2);

const COMMAND: &str = "cat-file --batch";

/// Compare literal bytes without filters. Git handles object formats unsupported by gix.
pub async fn matches_blob(repo: &RepoHandle, oid: &str, data: Bytes) -> Result<bool, GitError> {
    let Some(kind) = gix::hash::Kind::from_hex_len(oid.len()) else {
        let inv = Invocation::read(["hash-object", "--stdin"]).input(Input::Bytes(data));
        let out = repo
            .run(inv, CancelToken::detached())
            .await?
            .complete_stdout("hash-object")?;
        return Ok(out.trim_ascii() == oid.as_bytes());
    };
    let actual = repo
        .ctx()
        .core
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            gix::objs::compute_hash(kind, gix::objs::Kind::Blob, &data)
        })
        .await
        .map_err(|_| GitError::Cancelled)?
        .map_err(GitError::repository)?;
    Ok(actual == oid)
}

static SHARED: LazyLock<Mutex<HashMap<PathBuf, Weak<Inner>>>> = LazyLock::new(Mutex::default);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blob {
    pub oid: Arc<str>,
    /// The mode of the entry that named it (`0o100644`, `0o100755`, `0o120000`).
    pub mode: u32,
    /// Worktree form from [`BlobCache::blob`], stored form from [`BlobCache::stored_blob`].
    pub data: Bytes,
}

#[derive(Clone)]
pub struct BlobCache {
    inner: Arc<Inner>,
    interactive: bool,
}

struct Inner {
    repo: RepoHandle,
    gix: Mutex<Option<CachedRepo>>,
    state: Mutex<State>,
    rules: RuleReader,
}

struct CachedRepo {
    repo: gix::ThreadSafeRepository,
    index_path: PathBuf,
    index: Stat,
}

impl CachedRepo {
    // gix shares the index across clones and reloads it only for a newer mtime.
    // Git can replace the file twice in one tick, so check its identity too.
    fn current(&self) -> bool {
        self.index_path.metadata().is_ok_and(|m| {
            let now = stat_of(&m);
            now == self.index && now.entry_time == self.index.entry_time
        })
    }
}

type RuleAnswer = Result<EolRule, GitError>;

#[derive(Default)]
struct RuleReader(Mutex<Vec<(RepoPath, oneshot::Sender<RuleAnswer>)>>);

#[must_use = "the rule is read once the request is awaited"]
pub struct RuleRequest {
    cache: BlobCache,
    answer: oneshot::Receiver<RuleAnswer>,
}

impl RuleRequest {
    /// `index_has_crlf` is false here. Check [`BlobCache::index_has_crlf`] separately.
    pub async fn read(self, cancel: &CancelToken) -> Result<EolRule, GitError> {
        let asked = std::mem::take(&mut *self.cache.inner.rules.0.lock());
        if !asked.is_empty() {
            let repo = self.cache.inner.repo.clone();
            // The batch must outlive any one caller's cancellation.
            self.cache
                .inner
                .repo
                .ctx()
                .core
                .rt
                .spawn(answer_rules(repo, asked));
        }
        tokio::select! {
            answer = self.answer => answer.map_err(|_| GitError::Closed)?,
            () = cancel.cancelled() => Err(GitError::Cancelled),
        }
    }
}

async fn answer_rules(repo: RepoHandle, mut asked: Vec<(RepoPath, oneshot::Sender<RuleAnswer>)>) {
    let read = {
        let paths = crate::ops::path_input(asked.iter().map(|(path, _)| path));
        let left = join_all(asked.iter_mut().map(|(_, caller)| caller.closed()));
        tokio::select! {
            read = read_rules(&repo, paths) => read,
            _ = left => return,
        }
    };
    let mut read = read;
    for (path, caller) in asked {
        let answer = match &mut read {
            Ok(rules) => rules.get(path.as_bytes()).cloned().unwrap_or_else(|| {
                let missing = format!("no answer for {}", path.to_str_lossy());
                Err(GitError::parse("check-attr", missing))
            }),
            Err(err) => Err(err.clone()),
        };
        let _ = caller.send(answer);
    }
}

async fn read_rules(repo: &RepoHandle, paths: Bytes) -> Result<HashMap<Vec<u8>, RuleAnswer>, GitError> {
    // Ask Git so the user's global and system settings also apply.
    let settings = Invocation::read(["config", "-z", "--get-regexp", eol::SETTINGS]);
    let attributes = Invocation::read(["check-attr", "-z", "--stdin"].into_iter().chain(eol::ATTRIBUTES))
        .input(Input::Bytes(paths));
    let (settings, attributes) = futures_util::future::try_join(
        repo.run(settings, CancelToken::detached()),
        repo.run(attributes, CancelToken::detached()),
    )
    .await?;
    // Git exits 1 without a word when no setting matches.
    let settings = if settings.code() == Some(1) && settings.stdout.is_empty() && settings.stderr.is_empty() {
        Bytes::new()
    } else {
        settings.complete_stdout("config")?
    };
    let attributes = attributes.complete_stdout("check-attr")?;
    Ok(eol::rules(&attributes, &settings))
}

#[derive(Default)]
struct State {
    /// Background reader first, interactive reader second.
    processes: [Option<Process>; 2],
    blobs: HashMap<Arc<str>, Kept>,
    bytes: usize,
    uses: u64,
    started: u64,
    asked: u64,
}

struct Kept {
    data: Bytes,
    used: u64,
}

struct Process {
    job: JobHandle,
    reader: Arc<Mutex<Reader>>,
    last_request: Instant,
}

impl Drop for Process {
    fn drop(&mut self) {
        self.job.terminate();
    }
}

type Header = Option<(Arc<str>, u64)>;

/// Wake the monitor when a caller leaves, even if Git is silent.
struct Waiting(Arc<Notify>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// Metadata and contents share one ordered pipe on the host. Only an info
/// request may use an abbreviated object id.
enum Request {
    Contents(Arc<str>, oneshot::Sender<Answer>),
    Info(Arc<str>, oneshot::Sender<Result<Header, GitError>>),
}

impl Request {
    fn closed(&self) -> bool {
        match self {
            Self::Contents(_, tx) => tx.is_closed(),
            Self::Info(_, tx) => tx.is_closed(),
        }
    }

    fn id(&self) -> &str {
        match self {
            Self::Contents(id, _) | Self::Info(id, _) => id,
        }
    }

    fn answer(self, result: Answer) {
        match self {
            Self::Contents(_, tx) => {
                let _ = tx.send(result);
            }
            Self::Info(_, tx) => {
                let _ = tx.send(result.map(|_| None));
            }
        }
    }
}

type Answer = Result<Option<Bytes>, GitError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub oid: Arc<str>,
    pub mode: u32,
}

impl BlobCache {
    pub fn new(repo: RepoHandle) -> BlobCache {
        BlobCache {
            inner: Arc::new(Inner {
                repo,
                gix: Mutex::new(None),
                state: Mutex::new(State::default()),
                rules: RuleReader::default(),
            }),
            interactive: false,
        }
    }

    pub fn shared(repo: &RepoHandle) -> BlobCache {
        let mut shared = SHARED.lock();
        shared.retain(|_, inner| inner.strong_count() > 0);
        let git_dir = &repo.paths().git_dir;
        if let Some(inner) = shared.get(git_dir).and_then(Weak::upgrade)
            && inner.repo.same(repo)
        {
            return BlobCache {
                inner,
                interactive: false,
            };
        }
        let cache = BlobCache::new(repo.clone());
        shared.insert(git_dir.clone(), Arc::downgrade(&cache.inner));
        cache
    }

    /// Interactive reads use a separate `cat-file` process with no silence timeout.
    #[must_use]
    pub fn interactive(&self) -> BlobCache {
        BlobCache {
            inner: Arc::clone(&self.inner),
            interactive: true,
        }
    }

    pub fn same(&self, other: &BlobCache) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Worktree form at `rev` (`:` for the index), or `None` for a missing path.
    pub async fn get(&self, rev: &str, path: &Path, cancel: CancelToken) -> Result<Option<Bytes>, GitError> {
        Ok(self.blob(rev, path, cancel).await?.map(|blob| blob.data))
    }

    /// `rev` may be `:` for the index. `path` may be absolute or relative to the worktree.
    pub async fn blob(&self, rev: &str, path: &Path, cancel: CancelToken) -> Result<Option<Blob>, GitError> {
        let path = self.relative(path)?;
        let Some(entry) = self.resolve(rev, &path, cancel.clone()).await? else {
            return Ok(None);
        };
        let data = self.checked_out(&entry.oid, &path, cancel).await?;
        Ok(data.map(|data| Blob {
            oid: entry.oid,
            mode: entry.mode,
            data,
        }))
    }

    pub async fn checked_out(
        &self,
        oid: &Arc<str>,
        path: &Path,
        cancel: CancelToken,
    ) -> Result<Option<Bytes>, GitError> {
        let Some(raw) = self.contents(oid, &cancel).await? else {
            return Ok(None);
        };
        self.worktree_form(raw, Arc::clone(oid), path.to_owned(), cancel)
            .await
            .map(Some)
    }

    pub async fn stored_blob(
        &self,
        rev: &str,
        path: &Path,
        cancel: CancelToken,
    ) -> Result<Option<Blob>, GitError> {
        let path = self.relative(path)?;
        let Some(entry) = self.resolve(rev, &path, cancel.clone()).await? else {
            return Ok(None);
        };
        let Some(data) = self.contents(&entry.oid, &cancel).await? else {
            return Ok(None);
        };
        refuse_lfs_pointer(&data)?;
        Ok(Some(Blob {
            oid: entry.oid,
            mode: entry.mode,
            data,
        }))
    }

    /// Awaiting the first request reads the rules for all pending paths together.
    pub fn ask_rule(&self, path: &Path) -> Result<RuleRequest, GitError> {
        let path = repo_path(&self.relative(path)?)?;
        Ok(self.ask_repo_rule(path))
    }

    /// A name from Git is already relative and may contain bytes foreign to the client.
    pub fn ask_repo_rule(&self, path: RepoPath) -> RuleRequest {
        let (caller, answer) = oneshot::channel();
        self.inner.rules.0.lock().push((path, caller));
        RuleRequest {
            cache: self.clone(),
            answer,
        }
    }

    /// For conflicts, our side counts when deciding whether Git preserves CRLF.
    pub async fn index_has_crlf(&self, path: &Path, cancel: CancelToken) -> Result<bool, GitError> {
        let relative = self.relative(path)?;
        let mut oid = self
            .resolve(":", &relative, cancel.clone())
            .await?
            .map(|entry| entry.oid);
        if oid.is_none() && crate::remote::is_remote(&self.inner.repo.paths().worktree) {
            // Remote lookup returns only stage 0.
            let ours = format!(":2:{}", repo_path(&relative)?.to_str_lossy());
            oid = self.named(&ours, &cancel).await?;
        }
        let Some(oid) = oid else {
            return Ok(false);
        };
        let Some(data) = self.contents(&oid, &cancel).await? else {
            return Ok(false);
        };
        let cpu = &self.inner.repo.ctx().core.cpu;
        cpu.run(Prio::Io, cancel, move |_| {
            memchr::memchr(b'\r', &data).is_some() && eol::Counts::of(&data).is_crlf_text()
        })
        .await
        .map_err(|_| GitError::Cancelled)
    }

    pub async fn head_entry(&self, path: &Path, cancel: CancelToken) -> Result<Option<Entry>, GitError> {
        let (ctx, path) = (Arc::clone(self.inner.repo.ctx()), self.relative(path)?);
        lanes::spawn_abortable(self.inner.repo.ctx(), async move {
            head_entry(&ctx, &path, &cancel).await
        })
        .await
    }

    async fn named(&self, name: &str, cancel: &CancelToken) -> Result<Option<Arc<str>>, GitError> {
        let (ctx, name, cancel) = (Arc::clone(self.inner.repo.ctx()), name.to_owned(), cancel.clone());
        lanes::spawn_abortable(
            self.inner.repo.ctx(),
            async move { named(&ctx, &name, &cancel).await },
        )
        .await
    }

    pub async fn entry(
        &self,
        rev: &str,
        path: &Path,
        cancel: CancelToken,
    ) -> Result<Option<Entry>, GitError> {
        self.resolve(rev, &self.relative(path)?, cancel).await
    }

    /// Accepts abbreviated IDs from diff headers. A worktree ID can have no stored blob
    /// because Git computes it without storing the file.
    pub async fn stored(&self, id: &str, cancel: CancelToken) -> Result<Option<Bytes>, GitError> {
        self.stored_side(id, &Default::default(), cancel).await
    }

    pub(crate) async fn stored_side(
        &self,
        id: &str,
        resolved: &std::sync::OnceLock<(Arc<str>, u64)>,
        cancel: CancelToken,
    ) -> Result<Option<Bytes>, GitError> {
        cancel.check()?;
        let (oid, size) = match resolved.get() {
            Some(header) => header,
            None => {
                let Some(header) = self.stored_header(id, cancel.clone()).await? else {
                    return Ok(None);
                };
                resolved.get_or_init(|| header)
            }
        };
        check_blob_size(Path::new(id), *size, MAX_BLOB)?;
        self.contents(oid, &cancel).await
    }

    /// Ask Git even for missing blobs so a partial clone can fetch them.
    pub async fn fetch(&self, oid: &Arc<str>, cancel: CancelToken) -> Result<Option<Bytes>, GitError> {
        cancel.check()?;
        self.contents(oid, &cancel).await
    }

    pub async fn stored_id(&self, id: &str, cancel: CancelToken) -> Result<Option<Arc<str>>, GitError> {
        Ok(self.stored_header(id, cancel).await?.map(|(oid, _)| oid))
    }

    async fn stored_header(
        &self,
        id: &str,
        cancel: CancelToken,
    ) -> Result<Option<(Arc<str>, u64)>, GitError> {
        let repo = &self.inner.repo;
        if crate::remote::is_remote(&repo.paths().worktree) {
            cancel.check()?;
            if !(4..=64).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(None);
            }
            if let Some((oid, blob)) = self.inner.state.lock().blobs.get_key_value(id) {
                return Ok(Some((oid.clone(), blob.data.len() as u64)));
            }
            let git = self.batch_git(&cancel).await?;
            let (tx, rx) = oneshot::channel();
            let _waiting = self.request(&git, Request::Info(Arc::from(id), tx))?;
            return tokio::select! {
                result = rx => result.map_err(|_| GitError::Closed)?,
                () = cancel.cancelled() => Err(GitError::Cancelled),
            };
        }
        let inner = Arc::clone(&self.inner);
        let id = id.to_owned();
        repo.ctx()
            .core
            .cpu
            .run(Prio::Io, cancel, move |_| {
                blob_by_id(&inner.gix()?.to_thread_local(), &id)
            })
            .await
            .map_err(|_| GitError::Cancelled)?
    }

    pub fn processes_started(&self) -> u64 {
        self.inner.state.lock().started
    }

    pub fn objects_asked(&self) -> u64 {
        self.inner.state.lock().asked
    }

    pub fn is_running(&self) -> bool {
        self.inner.state.lock().processes.iter().any(Option::is_some)
    }

    fn relative(&self, path: &Path) -> Result<PathBuf, GitError> {
        if !path.is_absolute() {
            return Ok(path.to_owned());
        }
        path.strip_prefix(&self.inner.repo.paths().worktree)
            .map(Path::to_path_buf)
            .map_err(|_| GitError::NotARepository(path.to_owned()))
    }

    async fn resolve(&self, rev: &str, path: &Path, cancel: CancelToken) -> Result<Option<Entry>, GitError> {
        let worktree = &self.inner.repo.paths().worktree;
        if crate::remote::is_remote(worktree) {
            return tokio::select! {
                entry = crate::remote::blob_entry(worktree, rev, path, MAX_BLOB) => entry,
                () = cancel.cancelled() => Err(GitError::Cancelled),
            };
        }
        let inner = Arc::clone(&self.inner);
        let (rev, path) = (rev.to_owned(), path.to_owned());
        let cpu = self.inner.repo.ctx().core.cpu.clone();
        cpu.run(Prio::Io, cancel, move |_| {
            blob_entry(&inner.gix()?.to_thread_local(), &rev, &path)
        })
        .await
        .map_err(|_| GitError::Cancelled)?
    }

    async fn batch_git(&self, cancel: &CancelToken) -> Result<BatchGit, GitError> {
        let ctx = self.inner.repo.ctx();
        let remote = crate::remote::is_remote(&ctx.paths.worktree);
        // On the host, the same pipe must also resolve abbreviated IDs for diffs.
        let mode = if remote { "--batch-command" } else { "--batch" };
        let inv = Invocation::read(["cat-file", mode])
            .outside_worktree(&ctx.paths)
            .input(Input::Open);
        let inv = ctx.runner.prepare(&inv, cancel).await?.into_owned();
        Ok(BatchGit {
            program: ctx.runner.checked_program(None, cancel).await?,
            inv,
        })
    }

    async fn contents(&self, oid: &Arc<str>, cancel: &CancelToken) -> Result<Option<Bytes>, GitError> {
        if let Some(hit) = self.inner.state.lock().cached(oid) {
            return Ok(Some(hit));
        }
        let git = self.batch_git(cancel).await?;
        let (tx, answer) = oneshot::channel();
        let _waiting = self.request(&git, Request::Contents(oid.clone(), tx))?;
        let answer = tokio::select! {
            answer = answer => answer.map_err(|_| GitError::Closed)??,
            () = cancel.cancelled() => return Err(GitError::Cancelled),
        };
        if let Some(data) = &answer {
            self.inner.state.lock().keep(oid, data);
        }
        Ok(answer)
    }

    async fn worktree_form(
        &self,
        raw: Bytes,
        oid: Arc<str>,
        path: PathBuf,
        cancel: CancelToken,
    ) -> Result<Bytes, GitError> {
        refuse_lfs_pointer(&raw)?;
        // A host's blob is read as git stores it: the filters are the host's.
        if crate::remote::is_remote(&self.inner.repo.paths().worktree) {
            return Ok(raw);
        }
        let inner = Arc::clone(&self.inner);
        let ctx = self.inner.repo.ctx();
        let untrusted = ctx.runner.untrusted(&cancel).await?;
        let form = ctx
            .core
            .cpu
            .run(Prio::Io, cancel.clone(), move |_| {
                let repo = inner.gix()?.to_thread_local();
                to_worktree_form(&repo, raw, &oid, &path, untrusted.as_deref())
            })
            .await
            .map_err(|_| GitError::Cancelled)??;
        match form {
            WorktreeForm::Bytes(data) => Ok(data),
            WorktreeForm::Filter(inv) => {
                ctx.counters.git_calls.fetch_add(1, Ordering::SeqCst);
                ctx.runner
                    .run(&inv, cancel)
                    .await?
                    .complete_stdout("cat-file --filters")
            }
        }
    }

    fn request(&self, git: &BatchGit, request: Request) -> Result<Waiting, GitError> {
        let now = self.inner.repo.ctx().core.clock.now();
        let remote = crate::remote::is_remote(&self.inner.repo.paths().worktree);
        let prefix = match &request {
            Request::Info(..) => "info ",
            Request::Contents(..) if remote => "contents ",
            Request::Contents(..) => "",
        };
        let line = Bytes::from(format!("{prefix}{}\n", request.id()));
        let interactive = self.interactive;
        self.inner
            .state
            .lock()
            .request(request, line, now, interactive, || self.start(git, now))
    }

    fn start(&self, git: &BatchGit, last_request: Instant) -> Process {
        let ctx = self.inner.repo.ctx();
        ctx.counters.git_calls.fetch_add(1, Ordering::SeqCst);
        let interactive = self.interactive;
        let reader = Arc::new(Mutex::new(Reader {
            waited_for: interactive,
            ..Reader::default()
        }));
        let inv = git.inv.clone();
        let sink = Box::new(Sink(Arc::clone(&reader)));
        let job = ctx
            .runner
            .spawn(&git.program, &inv, sink, CancelToken::detached());
        let id = job.id();
        let cache = Arc::downgrade(&self.inner);
        let clock = Arc::clone(&ctx.core.clock);
        let silence = ctx.core.config.read_silence;
        let changed = reader.lock().changed.clone();
        ctx.core.rt.spawn(async move {
            let stop = CancelToken::detached();
            let mut visible = None;
            let mut show_at = None;
            loop {
                let (wake, timeout) = {
                    let Some(cache) = cache.upgrade() else { break };
                    let mut state = cache.state.lock();
                    let Some(process) = state.slot(interactive).as_ref().filter(|p| p.job.id() == id) else {
                        break;
                    };
                    let mut reader = process.reader.lock();
                    let now = clock.now();
                    let idle_at = process.last_request + BATCH_IDLE;
                    let idle = reader.idle();
                    if stop.is_cancelled() {
                        reader.fail(GitError::Cancelled);
                    }
                    let timeout = reader.deadline(silence);
                    if reader.failure.is_some() || idle && (!reader.waiting.is_empty() || now >= idle_at) {
                        drop(reader);
                        state.slot(interactive).take();
                        break;
                    }
                    let mut wake = if now < idle_at { idle_at } else { now + BATCH_IDLE };
                    if idle {
                        visible = None;
                        show_at = None;
                    } else if visible.is_none() {
                        let due = *show_at.get_or_insert(now + crate::repo::lanes::READ_INDICATOR_DELAY);
                        if now >= due {
                            let read = inv.clone();
                            let _ = read.observe();
                            read.started(&process.job, None);
                            let guard = crate::repo::lanes::track_read(cache.repo.ctx(), &read, &stop);
                            visible = Some((read, guard));
                        } else {
                            wake = wake.min(due);
                        }
                    }
                    (wake, timeout)
                };
                tokio::select! {
                    () = clock.sleep_until(wake) => {}
                    () = changed.notified() => {}
                    () = stop.cancelled() => {}
                    () = async { if let Some(at) = timeout { tokio::time::sleep_until(at).await; } }, if timeout.is_some() => {}
                }
            }
        });
        Process {
            job,
            reader,
            last_request,
        }
    }
}

impl Inner {
    fn gix(&self) -> Result<gix::ThreadSafeRepository, GitError> {
        // gix caches pack mappings. A Windows file buffer may retain this cache for its entire
        // visit, so let each operation release its repository as soon as the read finishes.
        let ctx = self.repo.ctx();
        if ned_platform::RUNNING_ON_WINDOWS {
            return gix_reads::open(&ctx.paths.worktree, ctx.core.config.local_config_only)
                .map(gix::Repository::into_sync);
        }
        let mut gix = self.gix.lock();
        if let Some(cached) = &*gix
            && cached.current()
        {
            return Ok(cached.repo.clone());
        }
        let repo = gix_reads::open(&ctx.paths.worktree, ctx.core.config.local_config_only)?;
        let index_path = repo.index_path();
        let repo = repo.into_sync();
        *gix = index_path.metadata().ok().map(|m| CachedRepo {
            repo: repo.clone(),
            index_path,
            index: stat_of(&m),
        });
        Ok(repo)
    }
}

impl State {
    fn slot(&mut self, interactive: bool) -> &mut Option<Process> {
        &mut self.processes[usize::from(interactive)]
    }

    /// A new job can exit inside spawn. Replace abandoned readers before the monitor runs
    /// so a retry never queues behind the read it gave up on.
    fn request(
        &mut self,
        request: Request,
        line: Bytes,
        now: Instant,
        interactive: bool,
        start: impl FnOnce() -> Process,
    ) -> Result<Waiting, GitError> {
        let slot = &mut self.processes[usize::from(interactive)];
        if slot.as_ref().is_some_and(|p| {
            let reader = p.reader.lock();
            reader.failure.is_some() || !reader.waiting.is_empty() && reader.idle()
        }) {
            *slot = None;
        }
        let process = slot.get_or_insert_with(|| {
            self.started += 1;
            start()
        });
        // Queue and write under the same lock so an exit cannot miss the slot.
        let mut reader = process.reader.lock();
        if let Some(failure) = &reader.failure {
            let error = process
                .job
                .start_error()
                .cloned()
                .map_or_else(|| failure.clone(), GitError::Job);
            drop(reader);
            *slot = None;
            return Err(error);
        }
        if reader.waiting.is_empty() {
            reader.progress = Some(tokio::time::Instant::now());
            reader.changed.notify_one();
        }
        reader.waiting.push_back(request);
        if let Err(err) = process.job.write(line) {
            reader.waiting.pop_back();
            return Err(GitError::Job(err));
        }
        process.last_request = now;
        if matches!(reader.waiting.back(), Some(Request::Contents(..))) {
            self.asked += 1;
        }
        Ok(Waiting(reader.changed.clone()))
    }

    fn cached(&mut self, oid: &str) -> Option<Bytes> {
        self.uses += 1;
        let kept = self.blobs.get_mut(oid)?;
        kept.used = self.uses;
        Some(kept.data.clone())
    }

    fn keep(&mut self, oid: &Arc<str>, data: &Bytes) {
        self.uses += 1;
        let used = self.uses;
        if let Some(kept) = self.blobs.get_mut(oid) {
            kept.used = used;
            return;
        }
        self.bytes += data.len();
        let kept = Kept {
            data: data.clone(),
            used,
        };
        self.blobs.insert(Arc::clone(oid), kept);
        while self.bytes > CACHE_BYTES && self.blobs.len() > 1 {
            let oldest = self
                .blobs
                .iter()
                .min_by_key(|(_, kept)| kept.used)
                .map(|(oid, _)| Arc::clone(oid));
            let Some(gone) = oldest.and_then(|oid| self.blobs.remove(&oid)) else {
                break;
            };
            self.bytes -= gone.data.len();
        }
    }
}

pub(crate) async fn index_entry(
    ctx: &RepoCtx,
    path: &Path,
    cancel: &CancelToken,
) -> Result<Option<Entry>, GitError> {
    let worktree = ctx.paths.worktree.clone();
    if crate::remote::is_remote(&worktree) {
        return tokio::select! {
            entry = crate::remote::blob_entry(&worktree, ":", path, MAX_BLOB) => entry,
            () = cancel.cancelled() => Err(GitError::Cancelled),
        };
    }
    let (local, path) = (ctx.core.config.local_config_only, path.to_owned());
    ctx.core
        .cpu
        .run(Prio::Io, cancel.clone(), move |_| {
            blob_entry(&gix_reads::open(&worktree, local)?, ":", &path)
        })
        .await
        .map_err(|_| GitError::Cancelled)?
}

pub(crate) async fn head_entry(
    ctx: &RepoCtx,
    path: &Path,
    cancel: &CancelToken,
) -> Result<Option<Entry>, GitError> {
    let worktree = ctx.paths.worktree.clone();
    if crate::remote::is_remote(&worktree) {
        let Some(commit) = named(ctx, "HEAD", cancel).await? else {
            return Ok(None);
        };
        return tokio::select! {
            entry = crate::remote::blob_entry(&worktree, &commit, path, MAX_BLOB) => entry,
            () = cancel.cancelled() => Err(GitError::Cancelled),
        };
    }
    let (local, path) = (ctx.core.config.local_config_only, path.to_owned());
    ctx.core
        .cpu
        .run(Prio::Io, cancel.clone(), move |_| {
            let repo = gix_reads::open(&worktree, local)?;
            if repo.head().map_err(GitError::repository)?.is_unborn() {
                return Ok(None);
            }
            blob_entry(&repo, "HEAD", &path)
        })
        .await
        .map_err(|_| GitError::Cancelled)?
}

async fn named(ctx: &RepoCtx, name: &str, cancel: &CancelToken) -> Result<Option<Arc<str>>, GitError> {
    let read = Invocation::read(["rev-parse", "-q", "--verify", name]);
    let out = lanes::read(ctx, &read, cancel.clone()).await?;
    if out.code() == Some(1) {
        return Ok(None);
    }
    let oid = out.complete_stdout("rev-parse")?;
    Ok(Some(Arc::from(String::from_utf8_lossy(oid.trim_ascii()))))
}

fn blob_entry(repo: &gix::Repository, rev: &str, path: &Path) -> Result<Option<Entry>, GitError> {
    let found = if rev == ":" {
        let index = repo.index_or_empty().map_err(GitError::repository)?;
        index
            .entry_by_path(slashed(path)?.as_bstr())
            .filter(|e| !e.mode.is_submodule() && !e.mode.is_sparse())
            .map(|e| (e.id, e.mode.bits()))
    } else {
        let tree = repo
            .rev_parse_single(rev)
            .map_err(GitError::repository)?
            .object()
            .map_err(GitError::repository)?
            .peel_to_tree()
            .map_err(GitError::repository)?;
        tree.lookup_entry_by_path(path)
            .map_err(GitError::repository)?
            .filter(|e| e.mode().is_blob_or_symlink())
            .map(|e| (e.object_id(), u32::from(e.mode().value())))
    };
    let Some((id, mode)) = found else {
        return Ok(None);
    };
    // Reject oversized blobs before cat-file has to stream the entire body.
    let size = repo.find_header(id).map_err(GitError::repository)?.size();
    check_blob_size(path, size, MAX_BLOB)?;
    Ok(Some(Entry {
        oid: Arc::from(id.to_string()),
        mode,
    }))
}

pub(crate) fn check_blob_size(path: &Path, size: u64, limit: usize) -> Result<(), GitError> {
    if size > limit as u64 {
        return Err(GitError::repository(format!(
            "{} is {size} bytes (blob limit {limit} bytes)",
            path.display()
        )));
    }
    Ok(())
}

fn blob_by_id(repo: &gix::Repository, id: &str) -> Result<Option<(Arc<str>, u64)>, GitError> {
    let Ok(prefix) = gix::hash::Prefix::from_hex(id) else {
        return Ok(None);
    };
    let Some(Ok(oid)) = repo
        .objects
        .lookup_prefix(prefix, None)
        .map_err(GitError::repository)?
    else {
        return Ok(None);
    };
    let header = repo.find_header(oid).map_err(GitError::repository)?;
    if header.kind() != gix::object::Kind::Blob {
        return Ok(None);
    }
    Ok(Some((Arc::from(oid.to_string()), header.size())))
}

/// Disabled smudging can return a pointer even for a hydrated checkout. Never edit against it.
fn refuse_lfs_pointer(raw: &[u8]) -> Result<(), GitError> {
    if lfs_pointer(raw) {
        return Err(GitError::repository("LFS base unavailable for hunk operations"));
    }
    Ok(())
}

/// LFS extension records can precede the object ID.
fn lfs_pointer(raw: &[u8]) -> bool {
    if raw.len() > 1024 {
        return false;
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        return false;
    };
    let mut lines = text.lines();
    matches!(
        lines.next(),
        Some("version https://git-lfs.github.com/spec/v1" | "version https://hawser.github.com/spec/v1")
    ) && lines.any(|line| {
        line.strip_prefix("oid sha256:")
            .is_some_and(|oid| oid.len() == 64 && oid.bytes().all(|byte| byte.is_ascii_hexdigit()))
    })
}

struct BatchGit {
    program: ProgramKey,
    inv: Invocation,
}

enum WorktreeForm {
    Bytes(Bytes),
    Filter(Invocation),
}

fn to_worktree_form(
    repo: &gix::Repository,
    raw: Bytes,
    oid: &str,
    path: &Path,
    untrusted: Option<&Programs>,
) -> Result<WorktreeForm, GitError> {
    let (pipeline, _index) = repo.filter_pipeline(None).map_err(GitError::repository)?;
    let (mut pipeline, mut attrs) = pipeline.into_parts();
    let rela = repo_path(path)?;
    let rel = rela.as_bytes().as_bstr();
    let entry = attrs
        .at_entry(rel, None, &repo.objects)
        .map_err(GitError::repository)?;
    // A gix driver can block a worker on its pipes. The job service can cancel Git and its filter.
    let drivers = std::mem::take(&mut pipeline.options_mut().drivers);
    if !drivers.is_empty() {
        let mut filter = gix::attrs::search::Outcome::default();
        filter.initialize_with_selection(&Default::default(), ["filter"]);
        entry.matching_attributes(&mut filter);
        let external = filter
            .iter_selected()
            .find_map(|attr| match attr.assignment.state {
                gix::attrs::StateRef::Value(name) => drivers.iter().find(|driver| {
                    driver.name.as_bstr() == name.as_bstr()
                        && (driver.smudge.is_some() || driver.process.is_some())
                }),
                _ => None,
            });
        if let Some(driver) = external {
            // Silently skipping the filter would give the diff the wrong base.
            if let Some(programs) = untrusted.filter(|p| p.names_filter(driver.name.as_bstr())) {
                return Err(programs.filter_refused(driver.name.as_bstr()));
            }
            // Git can silently return the original bytes when a configured filter fails to start.
            let mut required = OsString::from("--config-env=filter.");
            required.push(driver.name.to_os_str().map_err(GitError::repository)?);
            required.push(".required=NED_GIT_FILTER_REQUIRED");
            let mut path_arg = OsString::from("--path=");
            path_arg.push(rela.to_os_string());
            let inv = Invocation::read(["cat-file".into(), "--filters".into(), path_arg, oid.into()])
                .global(required)
                .env("NED_GIT_FILTER_REQUIRED", Some("true".into()));
            // Avoid LFS downloads and unbounded expansion of small blobs.
            return Ok(WorktreeForm::Filter(
                inv.env("GIT_LFS_SKIP_SMUDGE", Some("1".into())).limit(MAX_BLOB),
            ));
        }
    }
    let outcome = pipeline
        .convert_to_worktree(
            &raw,
            rel,
            &mut |_, selection| {
                entry.matching_attributes(selection);
            },
            Default::default(),
        )
        .map_err(GitError::repository)?;
    let converted = match outcome {
        ToWorktreeOutcome::Unchanged(_) => raw,
        ToWorktreeOutcome::Buffer(bytes) => Bytes::from(ident_as_git_writes(bytes, oid)),
        ToWorktreeOutcome::Process(_) => return Err(GitError::repository("unexpected external filter")),
    };
    Ok(WorktreeForm::Bytes(converted))
}

/// gix-filter 0.36 omits the space before the final `$` in Git's `$Id: <oid> $`.
fn ident_as_git_writes(converted: &[u8], oid: &str) -> Vec<u8> {
    let short = format!("$Id: {oid}$");
    let finder = memchr::memmem::Finder::new(short.as_bytes());
    let mut out = Vec::with_capacity(converted.len() + 8);
    let mut rest = converted;
    while let Some(at) = finder.find(rest) {
        let end = at + short.len();
        out.extend_from_slice(&rest[..end - 1]);
        out.extend_from_slice(b" $");
        rest = &rest[end..];
    }
    out.extend_from_slice(rest);
    out
}

pub fn repo_path(path: &Path) -> Result<RepoPath, GitError> {
    Ok(RepoPath::from_bytes(&slashed(path)?))
}

fn slashed(path: &Path) -> Result<Vec<u8>, GitError> {
    let mut out = Vec::with_capacity(path.as_os_str().len());
    for part in path.components() {
        let Component::Normal(part) = part else {
            return Err(GitError::NotARepository(path.to_owned()));
        };
        if !out.is_empty() {
            out.push(b'/');
        }
        out.extend_from_slice(part.as_encoded_bytes());
    }
    Ok(out)
}

pub fn is_object_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Default)]
struct Reader {
    waiting: VecDeque<Request>,
    changed: Arc<Notify>,
    waited_for: bool,
    progress: Option<tokio::time::Instant>,
    buf: BytesMut,
    body: Option<usize>,
    /// A tree or oversized blob is discarded incrementally, then answered after its delimiter.
    skip: Option<(usize, Answer)>,
    stderr: Vec<u8>,
    /// Also answers the first request if the process exits before it can be queued.
    failure: Option<GitError>,
}

impl Reader {
    /// Preserve unanswered slots for ordering, but only live callers need the process.
    fn idle(&self) -> bool {
        self.waiting.iter().all(Request::closed)
    }

    /// Only output resets the deadline. New requests must not prolong a stalled read.
    fn deadline(&mut self, silence: Duration) -> Option<tokio::time::Instant> {
        if self.waiting.is_empty() || self.failure.is_some() || self.waited_for {
            return None;
        }
        let due = self.progress?.checked_add(silence)?;
        if tokio::time::Instant::now() >= due {
            self.fail(GitError::repository(format!(
                "git {COMMAND} timed out after {} seconds without output",
                silence.as_secs()
            )));
        }
        Some(due)
    }

    fn feed(&mut self, bytes: &[u8]) {
        if self.failure.is_some() || bytes.is_empty() {
            return;
        }
        self.progress = Some(tokio::time::Instant::now());
        self.buf.extend_from_slice(bytes);
        while !self.buf.is_empty() {
            if let Some((remaining, result)) = self.skip.take() {
                let dropped = remaining.min(self.buf.len());
                self.buf.advance(dropped);
                if self.buf.is_empty() {
                    self.skip = Some((remaining - dropped, result));
                    return;
                }
                if self.buf[0] != b'\n' {
                    return self.malformed();
                }
                self.buf.advance(1);
                self.answer(result);
                continue;
            }
            if let Some(size) = self.body {
                if self.buf.len() <= size {
                    return;
                }
                if self.buf[size] != b'\n' {
                    return self.malformed();
                }
                let data = self.buf.split_to(size).freeze();
                self.buf.advance(1);
                self.body = None;
                self.answer(Ok(Some(data)));
                continue;
            }
            let Some(end) = memchr::memchr(b'\n', &self.buf) else {
                // A full SHA-256 id, the type and a decimal size fit in 96 bytes.
                if self.buf.len() > 96 {
                    self.malformed();
                }
                return;
            };
            let header = self.buf.split_to(end + 1);
            if !self.header(&header[..end]) {
                return self.malformed();
            }
        }
        if self.waiting.is_empty() {
            self.changed.notify_one();
        }
    }

    fn header(&mut self, line: &[u8]) -> bool {
        let Some(expected) = self.waiting.front() else {
            return false;
        };
        let Some((oid, kind, size)) = parse_header(line) else {
            if !matches!(
                line.strip_prefix(expected.id().as_bytes()),
                Some(b" missing" | b" ambiguous")
            ) {
                return false;
            }
            self.answer(Ok(None));
            return true;
        };
        match expected {
            Request::Info(..) => {
                if let Some(Request::Info(id, tx)) = self.waiting.pop_front() {
                    // Git can resolve a hexadecimal ref name before a short object id.
                    let matches = oid.get(..id.len()).is_some_and(|s| s.eq_ignore_ascii_case(&id));
                    let blob = (matches && kind == "blob").then(|| (Arc::from(oid), size as u64));
                    let _ = tx.send(Ok(blob));
                }
            }
            Request::Contents(id, _) if !oid.eq_ignore_ascii_case(id) => return false,
            Request::Contents(..) if kind == "blob" && size <= MAX_BLOB => {
                self.buf.reserve((size + 1).saturating_sub(self.buf.len()));
                self.body = Some(size);
            }
            Request::Contents(..) => {
                let result = if kind == "blob" {
                    Err(GitError::BlobTooLarge { size })
                } else {
                    Ok(None)
                };
                self.skip = Some((size, result));
            }
        }
        true
    }

    fn answer(&mut self, answer: Answer) {
        if let Some(waiting) = self.waiting.pop_front() {
            waiting.answer(answer);
        }
    }

    fn malformed(&mut self) {
        self.fail(GitError::parse(COMMAND, "invalid batch response"));
    }

    fn fail(&mut self, failure: GitError) {
        for waiting in self.waiting.drain(..) {
            waiting.answer(Err(failure.clone()));
        }
        self.failure = Some(failure);
        self.changed.notify_one();
    }

    fn end(&mut self, info: &ExitInfo) {
        let message = String::from_utf8_lossy(&self.stderr).trim().to_owned();
        let failure = GitError::Failed {
            command: Arc::from(COMMAND),
            status: info.status,
            message: Arc::from(if message.is_empty() {
                "git ended"
            } else {
                message.as_str()
            }),
            stdout: Bytes::new(),
            stderr: Bytes::from(std::mem::take(&mut self.stderr)),
        };
        self.fail(failure);
    }
}

fn parse_header(line: &[u8]) -> Option<(&str, &str, usize)> {
    let line = std::str::from_utf8(line).ok()?;
    let mut parts = line.rsplitn(3, ' ');
    let digits = parts.next()?;
    let kind = parts.next()?;
    if !matches!(kind, "blob" | "tree" | "commit" | "tag") || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let size = digits.parse().ok()?;
    let oid = parts.next()?;
    is_object_id(oid).then_some((oid, kind, size))
}

struct Sink(Arc<Mutex<Reader>>);

impl OutputSink for Sink {
    fn batch(&mut self, batch: OutputBatch) {
        let mut reader = self.0.lock();
        if batch.stream == OutputStream::Stderr {
            let text = batch.bytes.trim_ascii_end();
            let last = text.rsplit(|&b| b == b'\n').next().unwrap_or(text);
            reader.stderr = last.to_vec();
        } else {
            reader.feed(&batch.bytes);
        }
    }

    fn exited(&mut self, info: &ExitInfo) {
        self.0.lock().end(info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID: &str = "0123456789abcdef0123456789abcdef01234567";

    fn reader() -> (Reader, Vec<oneshot::Receiver<Answer>>) {
        let mut reader = Reader::default();
        let answers = (0..3)
            .map(|_| {
                let (tx, rx) = oneshot::channel();
                reader.waiting.push_back(Request::Contents(OID.into(), tx));
                rx
            })
            .collect();
        (reader, answers)
    }

    #[test]
    fn abandoned_slots_allow_idle_shutdown_but_keep_their_place_while_a_reader_waits() {
        let (mut batch, mut answers) = reader();
        let mut last = answers.pop().unwrap();
        drop(answers);
        assert!(!batch.idle());
        batch.feed(format!("{OID} missing\n{OID} missing\n{OID} blob 1\nx\n").as_bytes());
        assert_eq!(last.try_recv().unwrap(), Ok(Some(Bytes::from_static(b"x"))));

        let (hung, answers) = reader();
        drop(answers);
        assert!(hung.idle(), "no live caller needs the hung batch");
    }

    #[test]
    fn answers_come_in_order_whatever_the_chunks() {
        let (mut reader, mut answers) = reader();
        let output = format!("{OID} blob 3\nab\n\n{OID} missing\n{OID} tree 2\nxy\n");
        for byte in output.as_bytes() {
            reader.feed(std::slice::from_ref(byte));
        }
        let blob = answers[0].try_recv().expect("answered").expect("no error");
        assert_eq!(blob, Some(Bytes::from_static(b"ab\n")));
        assert_eq!(answers[1].try_recv().expect("answered"), Ok(None));
        assert_eq!(
            answers[2].try_recv().expect("answered"),
            Ok(None),
            "a tree is no blob"
        );
        assert!(reader.buf.is_empty() && reader.body.is_none() && reader.skip.is_none());
    }

    #[test]
    fn contents_nobody_is_served_are_dropped_as_they_come() {
        let (mut reader, mut answers) = reader();
        let big = MAX_BLOB + 1;
        reader.feed(format!("{OID} blob {big}\n").as_bytes());
        let chunk = vec![b'x'; 1 << 20];
        let mut left = big;
        while left > 0 {
            let n = left.min(chunk.len());
            reader.feed(&chunk[..n]);
            left -= n;
            assert!(reader.buf.len() <= chunk.len(), "nothing is collected");
        }
        reader.feed(b"\n");
        assert_eq!(
            answers[0].try_recv().expect("answered"),
            Err(GitError::BlobTooLarge { size: big })
        );
        reader.feed(format!("{OID} blob 1\nz\n").as_bytes());
        assert_eq!(
            answers[1].try_recv().expect("answered"),
            Ok(Some(Bytes::from_static(b"z")))
        );
    }

    fn null_process(now: Instant) -> Process {
        use ned_proc::{Capture, ChildContext, JobIo, JobSpec, Jobs, KillPolicy, Owner, Session};

        let reader = Arc::new(Mutex::new(Reader::default()));
        let spec = JobSpec {
            program: "git".into(),
            args: vec!["cat-file".into(), "--batch".into()],
            cwd: PathBuf::new(),
            context: ChildContext::Git,
            extra_env: Vec::new(),
            io: JobIo::Pipes {
                stdin: true,
                stdout: Capture::Stream,
                stderr: Capture::Stream,
            },
            input: None,
            label: COMMAND.into(),
            session: Session::Group,
            owner: Owner::Editor,
            kill: KillPolicy::immediate(),
            cancel: CancelToken::detached(),
            query_on_exit: false,
        };
        let job = Jobs::null().spawn(spec, Box::new(Sink(Arc::clone(&reader))));
        Process {
            job,
            reader,
            last_request: now,
        }
    }

    #[test]
    fn a_synchronous_spawn_failure_returns_once_per_request() {
        use ned_proc::JobError;

        let mut state = State::default();
        let now = Instant::now();
        let start = || null_process(now);
        for attempt in 1..=2 {
            let (tx, _rx) = oneshot::channel();
            let result = state.request(
                Request::Contents(OID.into(), tx),
                format!("{OID}\n").into(),
                now,
                false,
                start,
            );
            assert!(matches!(result, Err(GitError::Job(JobError::Unsupported))));
            assert_eq!(state.started, attempt);
            assert_eq!(state.asked, 0);
            assert!(state.processes.iter().all(Option::is_none));
        }
    }

    #[test]
    fn a_retry_never_queues_behind_a_read_its_callers_gave_up_on() {
        let now = Instant::now();
        for interactive in [true, false] {
            let mut state = State::default();
            let abandoned = null_process(now);
            {
                let mut reader = abandoned.reader.lock();
                reader.failure = None;
                reader.waited_for = interactive;
                let (tx, rx) = oneshot::channel();
                reader.waiting.push_back(Request::Contents(OID.into(), tx));
                drop(rx);
            }
            let abandoned_reader = Arc::clone(&abandoned.reader);
            *state.slot(interactive) = Some(abandoned);
            state.started = 1;
            let (tx, _rx) = oneshot::channel();
            let _ = state.request(
                Request::Contents(OID.into(), tx),
                format!("{OID}\n").into(),
                now,
                interactive,
                || null_process(now),
            );
            assert_eq!(
                state.started, 2,
                "the retry starts a fresh cat-file (interactive: {interactive})"
            );
            assert_eq!(
                abandoned_reader.lock().waiting.len(),
                1,
                "nothing joined the abandoned queue"
            );
        }
    }

    #[test]
    fn malformed_batch_output_fails_every_pending_request_without_shifting_slots() {
        let other = "f".repeat(40);
        for corrupt in [
            "unexpected output\n".to_owned(),
            format!("{other} missing\n"),
            format!("{other} blob 1\nx\n"),
            format!("{OID} ambiguous extra\n"),
            format!("{OID} blob 1\nx!"),
            format!("{OID} tree 1\nx!"),
            format!("{OID} bogus 1\nx\n"),
        ] {
            let (mut reader, mut answers) = reader();
            let (tx, rx) = oneshot::channel();
            reader
                .waiting
                .push_back(Request::Contents(other.clone().into(), tx));
            answers.push(rx);
            reader.feed(corrupt.as_bytes());
            reader.feed(format!("{OID} blob 1\na\n{other} blob 1\nb\n").as_bytes());
            assert!(reader.failure.is_some(), "{corrupt:?}");
            for answer in &mut answers {
                assert!(matches!(answer.try_recv(), Ok(Err(GitError::Parse { .. }))));
            }
        }
    }

    #[test]
    fn a_silent_batch_fails_all_waiters_but_output_renews_the_deadline() {
        let (mut reader, mut answers) = reader();
        let silence = Duration::from_secs(60);
        let stalled = tokio::time::Instant::now() - silence;
        reader.progress = Some(stalled);
        reader.feed(format!("{OID} blob 3\na").as_bytes());
        assert!(reader.deadline(silence).unwrap() > stalled + silence);
        assert!(reader.failure.is_none());
        reader.progress = Some(stalled);
        reader.waited_for = true;
        assert_eq!(reader.deadline(silence), None);
        assert!(reader.failure.is_none());
        reader.waited_for = false;
        assert!(reader.deadline(silence).is_some());
        for answer in &mut answers {
            assert!(
                answer
                    .try_recv()
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains("timed out")
            );
        }
        assert!(reader.failure.is_some());
    }

    #[test]
    fn a_cut_blob_cannot_answer_the_next_request() {
        let cut = format!("{OID} blob 100\ncontents 3\nxyz\n");
        for (stdout, stderr) in [(cut.as_str(), ""), ("", "fatal: bad object")] {
            let (mut reader, mut answers) = reader();
            reader.feed(stdout.as_bytes());
            reader.stderr = stderr.as_bytes().to_vec();
            reader.end(&ExitInfo::NOT_STARTED);
            assert!(reader.failure.is_some(), "{stdout:?} {stderr:?}");
            for answer in &mut answers {
                let Ok(Err(GitError::Failed { message, .. })) = answer.try_recv() else {
                    panic!("expected a failure for {stdout:?} {stderr:?}");
                };
                if !stderr.is_empty() {
                    assert_eq!(&*message, stderr);
                }
            }
        }
    }

    #[test]
    fn a_request_names_the_object_and_paths_are_slashed() {
        assert!(slashed(Path::new("../outside")).is_err());
        assert_eq!(
            repo_path(Path::new("src/a b.rs")).expect("a path").as_bytes(),
            b"src/a b.rs"
        );
        assert!(is_object_id(OID) && !is_object_id("HEAD") && !is_object_id(&OID[1..]));
    }
}
