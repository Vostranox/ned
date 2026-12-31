// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Synchronous reads see in-memory snapshots. The writer runs file I/O on the CPU pool.
//! Replay other instances' records in file order before applying pending local changes.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Component, Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime};

use futures_util::FutureExt;
use futures_util::future::{self, Either};
use ned_base::{CancelToken, Clock, CpuPool, Prio};
use parking_lot::{Mutex, ReentrantMutex, RwLock};
use regex::Regex;
use tokio::sync::Notify;

use crate::StoreError;
use crate::document::{DocSchema, Document, SaveOutcome};
use crate::journal::{Journal, Record, Seen};
use crate::schema::history::{Histories, HistoryRecord};

pub const HISTORY_LIMIT: usize = 5_000;

/// Lower-case `key=` and `auth=` are ordinary text. Upper-case names may hold secrets.
pub const DEFAULT_HISTORY_IGNORE: &str = concat!(
    r"(?i:password|passwd|passphrase|_pass|_pwd|token|secret|api[-_]?key)=",
    r"|\b(?:[A-Z0-9_]*_)?(?:[A-Z0-9]*(?:PASS|PWD|KEY)|AUTH|COOKIE|CREDS|CREDENTIALS?|JWT|OTP|PAT|PIN|PSK|PW)=",
);

const REFRESH_EVERY: Duration = Duration::from_secs(1);

const SYNC_EVERY: Duration = Duration::from_secs(30);

/// Compaction is due above twice the live record count, counting at least this many live records.
const COMPACT_AT_LEAST: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HistoryValue {
    pub value: Arc<str>,
    pub at: SystemTime,
}

impl HistoryValue {
    pub fn now(value: &str) -> Self {
        Self {
            value: Arc::from(value),
            at: SystemTime::now(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadedStores {
    pub histories: usize,
    pub documents: usize,
    pub read_only: Vec<String>,
    pub renamed_corrupt: Vec<PathBuf>,
}

impl LoadedStores {
    fn report_to(self, problems: &Problems) {
        for file in self.read_only {
            problems.say(format!("{file} is from a newer ned; changes will not be saved"));
        }
        for aside in self.renamed_corrupt {
            problems.corrupt(&aside);
        }
    }
}

/// Readers hold snapshots, so appending may clone the state.
pub trait JournalState: Default + Clone + Send + Sync + 'static {
    type Record: Record + Clone;
    const FILE: &'static str;

    /// Return `false` for a no-op so the record can be omitted after loading.
    fn apply(&mut self, record: Self::Record) -> bool;

    /// The records that rebuild the state, in order.
    fn snapshot(&self) -> Vec<Self::Record>;

    /// Number of records `snapshot` would write.
    fn live_records(&self) -> usize;

    /// Runs under the journal lock after reading other instances' records and before appending.
    fn drop_superseded(unwritten: &mut Vec<Self::Record>, read: &[Seen<Self::Record>]) {
        let _ = (unwritten, read);
    }
}

#[derive(Clone)]
pub struct StoreConfig {
    pub dir: PathBuf,
    pub cpu: CpuPool,
    pub clock: Arc<dyn Clock>,
    pub rt: tokio::runtime::Handle,
}

impl fmt::Debug for StoreConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreConfig")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct StoreService(Arc<Stores>);

struct Stores {
    files: Option<StoreConfig>,
    histories: Arc<JournalCell<Histories>>,
    journals: Mutex<HashMap<(String, TypeId), Arc<dyn Any + Send + Sync>>>,
    documents: Mutex<HashMap<(String, TypeId), Arc<dyn Any + Send + Sync>>>,
    /// A second type stays in memory because each would treat the other's file as corrupt.
    owners: Mutex<HashMap<PathBuf, TypeId>>,
    cells: Mutex<Vec<Arc<dyn StoreFile>>>,
    history_ignore: RwLock<Vec<Regex>>,
    /// [`StoreService::load_all`] ran: stores registered later load at once.
    loaded: AtomicBool,
    #[cfg(test)]
    before_insert: Option<fn(&Stores)>,
    writer: Arc<Writer>,
    problems: Problems,
}

#[derive(Default)]
struct Problems {
    said: Mutex<Vec<String>>,
    ready: Notify,
}

impl Problems {
    fn corrupt(&self, aside: &Path) {
        self.say(format!(
            "a corrupt state file was kept aside as {}",
            aside.display()
        ));
    }

    fn say(&self, problem: String) {
        self.said.lock().push(problem);
        self.ready.notify_one();
    }
}

impl fmt::Debug for StoreService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreService")
            .field("dir", &self.0.files.as_ref().map(|files| &files.dir))
            .field("histories", &self.0.histories.state.read().len())
            .field("documents", &self.0.documents.lock().len())
            .finish()
    }
}

impl Default for StoreService {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl StoreService {
    pub fn in_memory() -> Self {
        Self::build(None)
    }

    /// Loading waits for [`StoreService::load_all`] or the first read or write.
    pub fn open(config: StoreConfig) -> Self {
        Self::build(Some(config))
    }

    fn build(files: Option<StoreConfig>) -> Self {
        let file = PathBuf::from(Histories::FILE);
        let histories = Arc::new(JournalCell::<Histories>::new(Some(file.clone())));
        let ty = TypeId::of::<Histories>();
        let stores = Stores {
            cells: Mutex::new(if files.is_some() {
                vec![Arc::clone(&histories) as Arc<dyn StoreFile>]
            } else {
                Vec::new()
            }),
            journals: Mutex::new(HashMap::from([(
                (Histories::FILE.to_owned(), ty),
                Arc::clone(&histories) as Arc<dyn Any + Send + Sync>,
            )])),
            owners: Mutex::new(HashMap::from([(file, ty)])),
            histories,
            files,
            documents: Mutex::new(HashMap::new()),
            history_ignore: RwLock::new(Regex::new(DEFAULT_HISTORY_IGNORE).into_iter().collect()),
            loaded: AtomicBool::new(false),
            #[cfg(test)]
            before_insert: None,
            writer: Arc::new(Writer::default()),
            problems: Problems::default(),
        };
        Self(Arc::new(stores))
    }

    /// Only consecutive duplicates are suppressed.
    pub fn history_add(&self, h: &str, v: HistoryValue) {
        if v.value.is_empty()
            || self
                .0
                .history_ignore
                .read()
                .iter()
                .any(|re| re.is_match(&v.value))
        {
            return;
        }
        self.append_if(&self.0.histories, HistoryRecord::add(h, &v), |_| true);
    }

    pub fn history_remove(&self, h: &str, value: &str) {
        self.append_if(&self.0.histories, HistoryRecord::delete(h, value), |_| true);
    }

    /// History `h`, newest first. Records other ned instances appended show up at a later read.
    pub fn history(&self, h: &str) -> Vec<HistoryValue> {
        self.refresh(&self.0.histories);
        self.0.histories.state.read().get(h)
    }

    /// These patterns replace the default secret filter.
    /// An invalid pattern leaves the old set in place.
    pub fn set_history_ignore(&self, patterns: &[&str]) -> Result<(), regex::Error> {
        let compiled = patterns
            .iter()
            .map(|pattern| Regex::new(pattern))
            .collect::<Result<Vec<_>, _>>()?;
        *self.0.history_ignore.write() = compiled;
        Ok(())
    }

    /// `n` names `<state>/<n>.json` and may include subdirectories but never `..`.
    /// A second schema using the same file keeps its changes in memory only.
    pub fn document<D: DocSchema>(&self, n: &str) -> DocHandle<D> {
        let key = (n.to_owned(), TypeId::of::<D>());
        let mut documents = self.0.documents.lock();
        if let Some(cell) = documents
            .get(&key)
            .and_then(|cell| Arc::clone(cell).downcast::<DocCell<D>>().ok())
        {
            return self.doc_handle(cell);
        }
        let file = self.file_for(n, "json", TypeId::of::<D>());
        let cell = Arc::new(DocCell::<D>::new(file));
        documents.insert(key, Arc::clone(&cell) as Arc<dyn Any + Send + Sync>);
        drop(documents);
        if cell.file.is_some() {
            self.register(Arc::clone(&cell) as Arc<dyn StoreFile>);
        }
        self.doc_handle(cell)
    }

    pub fn journal<S: JournalState>(&self) -> JournalHandle<S> {
        let file = self.claim(Path::new(S::FILE), TypeId::of::<S>());
        self.journal_cell(S::FILE.to_owned(), file)
    }

    /// `n` names `<state>/<n>.jsonl`. A second type using the same file stays in memory.
    pub fn journal_named<S: JournalState>(&self, n: &str) -> JournalHandle<S> {
        let file = self.file_for(n, "jsonl", TypeId::of::<S>());
        self.journal_cell(format!("{n}.jsonl"), file)
    }

    /// Changes made before loading stay on top.
    pub async fn load_all(&self) -> LoadedStores {
        let Some(files) = &self.0.files else {
            return LoadedStores::default();
        };
        self.0.loaded.store(true, Ordering::SeqCst);
        let stores = Arc::clone(&self.0);
        let dir = files.dir.clone();
        let job = files.cpu.run(Prio::Io, CancelToken::never(), move |_| {
            let mut report = LoadedStores::default();
            let cells = stores.cells.lock().clone();
            for cell in cells {
                // Bulk loading is best effort. Individual loads log errors and can retry.
                let _ = cell.load(&dir, &mut report);
            }
            report.histories = stores.histories.state.read().len();
            report
        });
        let report = contained(job, "loading the stores").await.unwrap_or_default();
        self.schedule();
        report
    }

    /// Bypass document save delays and sync journals. A timeout only logs a warning.
    pub async fn flush(&self, deadline: Duration) {
        let Some(files) = &self.0.files else {
            return;
        };
        let late = files.clock.sleep(deadline);
        let now = files.clock.now();
        let mut cells = self.0.cells.lock().clone();
        cells.retain(|cell| cell.unwritten());
        // A lock can outlast the deadline. Queue documents first and let other
        // files proceed even if the ordinary writer is waiting on the same lock.
        cells.sort_by_key(|cell| cell.is_journal());
        let cpu = files.cpu.with_separate_io();
        let jobs = cells.into_iter().map(|cell| {
            let stores = Arc::clone(&self.0);
            let job = cpu.run(Prio::Io, CancelToken::never(), move |_| {
                stores.write_cell(cell.as_ref(), now, true);
            });
            contained(job, "writing a store")
        });
        let written = pin!(future::join_all(jobs));
        if let Either::Right(_) = future::select(written, late).await {
            tracing::warn!(target: "ned_store", "the stores could not be written within {deadline:?}");
        }
    }

    /// Report each failure once until the operation succeeds. Retry writes on the next change,
    /// syncs at the next interval and both at exit.
    pub async fn problems(&self) -> Vec<String> {
        loop {
            // `notify_one` preserves a wake-up between the take and wait.
            let ready = self.0.problems.ready.notified();
            let said = std::mem::take(&mut *self.0.problems.said.lock());
            if !said.is_empty() {
                return said;
            }
            ready.await;
        }
    }

    /// Delayed writes count as idle once their deadline is armed so the harness can advance its clock.
    pub fn is_idle(&self) -> bool {
        match &self.0.files {
            None => true,
            Some(files) => self.0.writer.is_idle(|| files.clock.now()),
        }
    }

    /// The services runtime must keep running so the writer can reach idle.
    pub async fn until_idle(&self) {
        let Some(files) = &self.0.files else {
            return;
        };
        let writer = &self.0.writer;
        loop {
            // Register before checking to avoid missing the idle notification.
            let mut rested = pin!(writer.rested.notified());
            rested.as_mut().enable();
            if writer.is_idle(|| files.clock.now()) {
                return;
            }
            rested.await;
        }
    }

    fn doc_handle<D: DocSchema>(&self, cell: Arc<DocCell<D>>) -> DocHandle<D> {
        DocHandle {
            cell,
            service: Arc::downgrade(&self.0),
        }
    }

    fn journal_cell<S: JournalState>(&self, key: String, file: Option<PathBuf>) -> JournalHandle<S> {
        let key = (key, TypeId::of::<S>());
        let mut journals = self.0.journals.lock();
        if let Some(cell) = journals
            .get(&key)
            .and_then(|cell| Arc::clone(cell).downcast::<JournalCell<S>>().ok())
        {
            return JournalHandle {
                cell,
                service: self.clone(),
            };
        }
        let cell = Arc::new(JournalCell::<S>::new(file));
        journals.insert(key, Arc::clone(&cell) as Arc<dyn Any + Send + Sync>);
        drop(journals);
        if cell.file.is_some() {
            self.register(Arc::clone(&cell) as Arc<dyn StoreFile>);
        }
        JournalHandle {
            cell,
            service: self.clone(),
        }
    }

    fn file_for(&self, n: &str, extension: &str, ty: TypeId) -> Option<PathBuf> {
        match file_of(n, extension) {
            Some(file) => self.claim(&file, ty),
            None => {
                if self.0.files.is_some() {
                    tracing::warn!(target: "ned_store", "the store name `{n}` is no file name; it is kept in memory");
                }
                None
            }
        }
    }

    fn claim(&self, file: &Path, ty: TypeId) -> Option<PathBuf> {
        let owner = *self.0.owners.lock().entry(file.to_path_buf()).or_insert(ty);
        if owner == ty {
            return Some(file.to_path_buf());
        }
        if self.0.files.is_some() {
            tracing::warn!(
                target: "ned_store",
                "{} is kept by a store of another type; this one is kept in memory",
                file.display()
            );
        }
        None
    }

    fn register(&self, cell: Arc<dyn StoreFile>) {
        let Some(files) = &self.0.files else {
            return;
        };
        // Either load_all will snapshot this cell or registration sees its loaded flag.
        let mut cells = self.0.cells.lock();
        if self.0.loaded.load(Ordering::SeqCst) {
            cell.want_load(files.clock.now());
        }
        #[cfg(test)]
        if let Some(before_insert) = self.0.before_insert {
            before_insert(&self.0);
        }
        cells.push(cell);
        drop(cells);
        self.schedule();
    }

    fn append_if<S: JournalState>(
        &self,
        cell: &JournalCell<S>,
        record: S::Record,
        current: impl FnOnce(&S) -> bool,
    ) -> bool {
        let now = self.0.files.as_ref().map(|files| files.clock.now());
        let added = cell.append(record, now, current);
        if added && now.is_some() {
            self.schedule();
        }
        added
    }

    fn refresh<S: JournalState>(&self, cell: &JournalCell<S>) {
        if let Some(files) = &self.0.files
            && cell.want_refresh(files.clock.now())
        {
            self.schedule();
        }
    }

    fn schedule(&self) {
        let Some(files) = &self.0.files else {
            return;
        };
        let writer = &self.0.writer;
        let mut running = writer.running.lock();
        writer.wanted.fetch_add(1, Ordering::SeqCst);
        if *running {
            writer.wake.notify_one();
            return;
        }
        *running = true;
        files
            .rt
            .spawn(write_loop(Arc::downgrade(&self.0), Arc::clone(writer)));
    }
}

impl Stores {
    fn next_due(&self) -> Option<Instant> {
        self.cells.lock().iter().filter_map(|cell| cell.due()).min()
    }

    fn write_due(&self, now: Instant) {
        let cells = self.cells.lock().clone();
        for cell in cells {
            if cell.due().is_some_and(|at| at <= now) {
                self.write_cell(cell.as_ref(), now, false);
            }
        }
    }

    fn write_cell(&self, cell: &dyn StoreFile, now: Instant, all: bool) {
        let Some(files) = &self.files else {
            return;
        };
        let mut report = LoadedStores::default();
        if let Some(problem) = cell.write(&files.dir, now, all, &mut report) {
            self.problems.say(problem);
        }
        report.report_to(&self.problems);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rest {
    Working,
    /// `seen` is the last `wanted` count checked. `None` means the task ended.
    Waiting {
        seen: u64,
        until: Option<Instant>,
    },
}

#[derive(Debug)]
struct Writer {
    running: Mutex<bool>,
    wanted: AtomicU64,
    rest: Mutex<Rest>,
    wake: Notify,
    rested: Notify,
}

impl Default for Writer {
    fn default() -> Self {
        Self {
            running: Mutex::new(false),
            wanted: AtomicU64::new(0),
            rest: Mutex::new(Rest::Waiting { seen: 0, until: None }),
            wake: Notify::new(),
            rested: Notify::new(),
        }
    }
}

impl Writer {
    /// Wake-ups may arrive late, so only the writer's state determines idleness.
    fn is_idle(&self, now: impl FnOnce() -> Instant) -> bool {
        let rest = *self.rest.lock();
        match rest {
            Rest::Working => false,
            Rest::Waiting { seen, until } => {
                seen == self.wanted.load(Ordering::SeqCst) && until.is_none_or(|at| at > now())
            }
        }
    }

    fn waits(&self, seen: u64, until: Option<Instant>) {
        *self.rest.lock() = Rest::Waiting { seen, until };
        self.rested.notify_waiters();
    }
}

async fn write_loop(stores: Weak<Stores>, writer: Arc<Writer>) {
    loop {
        let Some(service) = stores.upgrade() else {
            break;
        };
        let Some((clock, cpu)) = service
            .files
            .as_ref()
            .map(|files| (Arc::clone(&files.clock), files.cpu.clone()))
        else {
            break;
        };
        // Every change counted up to here is in what `next_due` sees.
        let seen = writer.wanted.load(Ordering::SeqCst);
        let Some(due) = service.next_due() else {
            let mut running = writer.running.lock();
            if writer.wanted.load(Ordering::SeqCst) == seen {
                *running = false;
                writer.waits(seen, None);
                return;
            }
            continue;
        };
        // The service is not kept alive while the task waits.
        drop(service);
        let mut sleep = pin!(clock.sleep_until(due));
        let mut woken = pin!(writer.wake.notified());
        // Armed before the task counts as idle: a manual clock then knows the deadline.
        if futures_util::poll!(sleep.as_mut()).is_pending()
            && futures_util::poll!(woken.as_mut()).is_pending()
        {
            writer.waits(seen, Some(due));
            future::select(sleep, woken).await;
            *writer.rest.lock() = Rest::Working;
        }
        let Some(service) = stores.upgrade() else {
            break;
        };
        let now = clock.now();
        let job = cpu.run(Prio::Io, CancelToken::never(), move |_| service.write_due(now));
        let _ = contained(job, "writing the stores").await;
    }
    *writer.running.lock() = false;
    writer.waits(writer.wanted.load(Ordering::SeqCst), None);
}

fn logged(problem: String) -> String {
    tracing::error!(target: "ned_store", "{problem}");
    problem
}

async fn contained<T>(
    job: impl Future<Output = Result<T, ned_base::Cancelled>>,
    what: &str,
) -> Result<T, String> {
    match AssertUnwindSafe(job).catch_unwind().await {
        Ok(result) => result.map_err(|err| err.to_string()),
        Err(panic) => {
            let panic = ned_base::trace::report(&*panic);
            Err(logged(format!("{what} panicked: {panic}")))
        }
    }
}

fn file_of(n: &str, extension: &str) -> Option<PathBuf> {
    let path = Path::new(n);
    let inside = !n.is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)));
    inside.then(|| PathBuf::from(format!("{n}.{extension}")))
}

trait StoreFile: Send + Sync {
    fn is_journal(&self) -> bool;

    fn load(&self, dir: &Path, report: &mut LoadedStores) -> Result<(), StoreError>;

    fn want_load(&self, now: Instant);

    fn due(&self) -> Option<Instant>;

    /// Exit flush includes failed writes waiting for the next change.
    fn unwritten(&self) -> bool;

    /// `all` also requests durability. Report only new failures.
    fn write(&self, dir: &Path, now: Instant, all: bool, report: &mut LoadedStores) -> Option<String>;
}

struct JournalCell<S: JournalState> {
    file: Option<PathBuf>,
    state: RwLock<Arc<S>>,
    pending: Mutex<PendingRecords<S::Record>>,
    io: Mutex<JournalIo<S>>,
    loaded: AtomicBool,
}

struct PendingRecords<R> {
    records: Vec<R>,
    /// The writer took the batch but has not yet committed it or queued it for retry.
    writing: bool,
    since: Option<Instant>,
    refreshed: Option<Instant>,
    /// Start of the [`SYNC_EVERY`] delay before an fsync, reset after a failed sync.
    unsynced: Option<Instant>,
}

struct JournalIo<S: JournalState> {
    journal: Option<Journal<S::Record>>,
    /// Folded in file order. Reapply pending records on top when other instances append.
    synced: S,
    read_only: bool,
    load_failed: bool,
    failing: bool,
    sync_failing: bool,
}

impl<S: JournalState> JournalCell<S> {
    fn new(file: Option<PathBuf>) -> Self {
        Self {
            file,
            state: RwLock::new(Arc::new(S::default())),
            pending: Mutex::new(PendingRecords {
                records: Vec::new(),
                writing: false,
                since: None,
                refreshed: None,
                unsynced: None,
            }),
            io: Mutex::new(JournalIo {
                journal: None,
                synced: S::default(),
                read_only: false,
                failing: false,
                load_failed: false,
                sync_failing: false,
            }),
            loaded: AtomicBool::new(false),
        }
    }

    /// Keep `current` and `apply` under one lock so a replay cannot invalidate the check.
    fn append(&self, record: S::Record, now: Option<Instant>, current: impl FnOnce(&S) -> bool) -> bool {
        // Lock pending before state, as in `swap_state`.
        let mut pending = self.pending.lock();
        let mut state = self.state.write();
        if !current(&state) {
            return false;
        }
        // A deletion that looks empty before load may remove a persisted entry.
        if !Arc::make_mut(&mut state).apply(record.clone())
            && (now.is_none() || self.file.is_none() || self.loaded.load(Ordering::SeqCst))
        {
            return false;
        }
        if self.file.is_some()
            && let Some(now) = now
        {
            pending.records.push(record);
            pending.since.get_or_insert(now);
        }
        true
    }

    fn snapshot(&self) -> Arc<S> {
        Arc::clone(&self.state.read())
    }

    fn want_refresh(&self, now: Instant) -> bool {
        if self.file.is_none() {
            return false;
        }
        let mut pending = self.pending.lock();
        if pending
            .refreshed
            .is_some_and(|at| now.saturating_duration_since(at) < REFRESH_EVERY)
        {
            return false;
        }
        pending.refreshed = Some(now);
        pending.since.get_or_insert(now);
        true
    }

    fn load_locked(
        &self,
        dir: &Path,
        file: &Path,
        io: &mut JournalIo<S>,
        report: &mut LoadedStores,
    ) -> Result<(), StoreError> {
        if self.loaded.load(Ordering::SeqCst) {
            return Ok(());
        }
        let path = dir.join(file);
        let result = self.load_journal(&path, file, io, report);
        if let Err(err) = &result
            && !io.load_failed
        {
            tracing::warn!(target: "ned_store", "cannot read {}: {err}", path.display());
        }
        io.load_failed = result.is_err();
        result
    }

    fn load_journal(
        &self,
        path: &Path,
        file: &Path,
        io: &mut JournalIo<S>,
        report: &mut LoadedStores,
    ) -> Result<(), StoreError> {
        let mut journal = match Journal::<S::Record>::open(path.to_owned()) {
            Ok(journal) => journal,
            Err(StoreError::NewerVersion { version, .. }) => {
                let mut fresh = S::default();
                Journal::<S::Record>::replay_newer(path, |record| {
                    fresh.apply(record);
                })?;
                tracing::warn!(
                    target: "ned_store",
                    "{} is from a newer ned (version {version}); changes will not be saved",
                    path.display()
                );
                report.read_only.push(file.to_string_lossy().into_owned());
                io.read_only = true;
                self.swap_state(fresh);
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        report
            .renamed_corrupt
            .extend(journal.renamed_aside().map(Path::to_path_buf));
        let mut fresh = S::default();
        let stats = journal.replay(|record| {
            fresh.apply(record);
        })?;
        if stats.skipped > 0 {
            tracing::warn!(
                target: "ned_store",
                "{}: {} unreadable lines skipped",
                path.display(),
                stats.skipped
            );
        }
        // A deletion may target a record missing only its newline. Keep all early operations
        // until the tail is complete so the next append cannot resurrect that record.
        let mut read_whole = true;
        if journal.ends_unfinished()
            && let Err(err) = journal.recover_tail(|event| match event {
                Seen::Reset => fresh = S::default(),
                Seen::Record(record) => {
                    fresh.apply(record);
                }
            })
        {
            tracing::warn!(target: "ned_store", "cannot complete the last line of {}: {err}", path.display());
            read_whole = false;
        }
        io.synced = fresh.clone();
        self.swap_in(fresh, read_whole);
        io.journal = Some(journal);
        Ok(())
    }

    fn swap_state(&self, base: S) {
        self.swap_in(base, true);
    }

    fn swap_in(&self, mut base: S, whole: bool) {
        let mut pending = self.pending.lock();
        let first = !self.loaded.load(Ordering::SeqCst);
        // Initial replay and whole-file compaction can also replace the base
        // beneath a snapshot queued before the read finished.
        if !pending.records.is_empty() && (!first || base.live_records() != 0) {
            S::drop_superseded(&mut pending.records, &[Seen::Reset]);
        }
        pending
            .records
            .retain(|record| base.apply(record.clone()) || !first || !whole);
        *self.state.write() = Arc::new(base);
        self.loaded.store(true, Ordering::SeqCst);
    }

    fn write_locked(&self, io: &mut JournalIo<S>, file: &Path, now: Instant) -> Result<(), StoreError> {
        let Some(journal) = io.journal.as_mut() else {
            return Ok(());
        };
        let mut records = {
            let mut pending = self.pending.lock();
            pending.since = None;
            pending.writing = !pending.records.is_empty();
            std::mem::take(&mut pending.records)
        };
        let seen = std::cell::RefCell::new(Vec::new());
        let result = journal
            .sync_settled(
                &mut records,
                |event| seen.borrow_mut().push(event),
                |mine| S::drop_superseded(mine, &seen.borrow()),
            )
            .map(drop);
        let result = self.finish_batch(io, now, records, seen.into_inner(), result);
        self.pending.lock().writing = false;
        result?;
        self.compact_if_due(io, file);
        Ok(())
    }

    /// The cursor already covers every event received, even when the following append failed.
    fn finish_batch(
        &self,
        io: &mut JournalIo<S>,
        now: Instant,
        records: Vec<S::Record>,
        seen: Vec<Seen<S::Record>>,
        result: Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let mut written = records;
        if let Err(err) = &result {
            if matches!(err, StoreError::NewerVersion { .. }) {
                io.read_only = true;
                self.pending.lock().unsynced = None;
                return result;
            }
            let committed = match err {
                StoreError::PartialAppend { written, .. } => *written,
                _ => 0,
            };
            self.requeue(written.split_off(committed));
        }
        if !written.is_empty() {
            self.pending.lock().unsynced.get_or_insert(now);
        }
        let foreign = !seen.is_empty();
        if foreign {
            // The same reads can supersede retries and records queued during this write.
            S::drop_superseded(&mut self.pending.lock().records, &seen);
        }
        for event in seen {
            match event {
                Seen::Reset => io.synced = S::default(),
                Seen::Record(record) => {
                    io.synced.apply(record);
                }
            }
        }
        for record in written {
            io.synced.apply(record);
        }
        if foreign {
            self.swap_state(io.synced.clone());
        }
        result
    }

    /// Retry the unwritten tail before records queued during the write to preserve replay order.
    fn requeue(&self, mut records: Vec<S::Record>) {
        let mut pending = self.pending.lock();
        records.append(&mut pending.records);
        pending.records = records;
    }

    fn compact_if_due(&self, io: &mut JournalIo<S>, file: &Path) {
        let live = io.synced.live_records();
        let Some(journal) = io.journal.as_mut() else {
            return;
        };
        if journal.lines() <= 2 * live.max(COMPACT_AT_LEAST) {
            return;
        }
        let mut rebuilt = S::default();
        let compacted = journal.compact(|all| {
            for record in all {
                rebuilt.apply(record);
            }
            rebuilt.snapshot()
        });
        match compacted {
            Ok(_) => {
                io.synced = rebuilt.clone();
                self.swap_state(rebuilt);
            }
            Err(err) => tracing::warn!(target: "ned_store", "cannot compact {}: {err}", file.display()),
        }
    }
}

impl<S: JournalState> StoreFile for JournalCell<S> {
    fn is_journal(&self) -> bool {
        true
    }

    fn load(&self, dir: &Path, report: &mut LoadedStores) -> Result<(), StoreError> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        if self.loaded.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.load_locked(dir, file, &mut self.io.lock(), report)
    }

    fn want_load(&self, now: Instant) {
        self.pending.lock().since.get_or_insert(now);
    }

    fn due(&self) -> Option<Instant> {
        let pending = self.pending.lock();
        let sync = pending.unsynced.and_then(|since| since.checked_add(SYNC_EVERY));
        pending.since.into_iter().chain(sync).min()
    }

    fn unwritten(&self) -> bool {
        let pending = self.pending.lock();
        pending.writing || !pending.records.is_empty() || pending.unsynced.is_some()
    }

    fn write(&self, dir: &Path, now: Instant, all: bool, report: &mut LoadedStores) -> Option<String> {
        let file = self.file.as_ref()?;
        let mut io = self.io.lock();
        if let Err(err) = self.load_locked(dir, file, &mut io, report) {
            let mut pending = self.pending.lock();
            pending.since = None;
            if !pending.records.is_empty() && !io.failing {
                io.failing = true;
                return Some(logged(format!("could not save {err}")));
            }
            return None;
        }
        let path = dir.join(file);
        if io.read_only {
            // The session keeps these changes in memory. Never overwrite a newer journal format.
            let mut pending = self.pending.lock();
            pending.records.clear();
            pending.since = None;
            pending.unsynced = None;
            return None;
        }
        let mut problem = None;
        match self.write_locked(&mut io, &path, now) {
            Ok(()) => io.failing = false,
            Err(err) if !io.failing => {
                io.failing = true;
                problem = Some(logged(format!("could not save {err}")));
            }
            Err(_) => {}
        }
        let unsynced = self.pending.lock().unsynced;
        let sync_due =
            unsynced.is_some_and(|since| all || since.checked_add(SYNC_EVERY).is_some_and(|at| at <= now));
        if sync_due && let Some(journal) = &io.journal {
            let synced = journal.flush_to_disk();
            // Even after fsync, other editors cannot read a record missing its newline.
            self.pending.lock().unsynced = (synced.is_err() || journal.ends_unfinished()).then_some(now);
            match synced {
                Ok(()) => io.sync_failing = false,
                // A write failure takes precedence. A later pass can report a persistent sync failure.
                Err(err) if !io.sync_failing && problem.is_none() => {
                    io.sync_failing = true;
                    problem = Some(logged(format!("could not sync {err}")));
                }
                Err(_) => {}
            }
        }
        problem
    }
}

struct DocCell<D: DocSchema> {
    file: Option<PathBuf>,
    value: RwLock<(Arc<D>, u64)>,
    /// Serialize updates, loads and merges. The flag detects nested updates on the same thread.
    updating: ReentrantMutex<std::cell::Cell<bool>>,
    /// Last update handled by the writer, including session-only edits to a newer file.
    settled: AtomicU64,
    wanted: Mutex<DocWanted>,
    io: Mutex<DocIo<D>>,
    loaded: AtomicBool,
    /// Its file could not be read. [`DocHandle::get`] stops asking for it, but [`DocHandle::read`]
    /// or the next change can retry.
    load_failed: AtomicBool,
}

#[derive(Clone, Copy, Debug, Default)]
struct DocWanted {
    load: Option<Instant>,
    /// The first unsaved change starts the delay so later edits cannot postpone the save.
    change: Option<Instant>,
}

struct DocIo<D: DocSchema> {
    doc: Option<Document<D>>,
    /// Only updates actually written to disk may be replaced on refresh.
    persisted: u64,
    read_only: bool,
    failing: bool,
}

struct UpdateDone<'a>(&'a std::cell::Cell<bool>);

impl Drop for UpdateDone<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl<D: DocSchema> DocCell<D> {
    fn new(file: Option<PathBuf>) -> Self {
        Self {
            file,
            value: RwLock::new((Arc::new(D::default()), 0)),
            updating: ReentrantMutex::new(std::cell::Cell::new(false)),
            settled: AtomicU64::new(0),
            wanted: Mutex::new(DocWanted::default()),
            io: Mutex::new(DocIo {
                doc: None,
                persisted: 0,
                read_only: false,
                failing: false,
            }),
            loaded: AtomicBool::new(false),
            load_failed: AtomicBool::new(false),
        }
    }

    /// A private copy lets `f` read the document, but publishing it would undo a nested update.
    fn update(&self, f: impl FnOnce(&mut D), now: Option<Instant>) {
        let updating = self.updating.lock();
        assert!(
            !updating.replace(true),
            "a document was updated from inside its own update"
        );
        let _done = UpdateDone(&updating);
        let mut value = Arc::clone(&self.value.read().0);
        f(Arc::make_mut(&mut value));
        {
            let mut current = self.value.write();
            current.0 = value;
            current.1 += 1;
        }
        if self.file.is_some()
            && let Some(now) = now
        {
            self.wanted.lock().change.get_or_insert(now);
        }
    }

    /// Loads and merges preserve the version. Serialize them with updates but allow reads during the merge.
    fn replace_with(&self, next: impl FnOnce(&D, u64) -> D) {
        let _updates = self.updating.lock();
        let (current, version) = {
            let value = self.value.read();
            (Arc::clone(&value.0), value.1)
        };
        let replaced = next(&current, version);
        self.value.write().0 = Arc::new(replaced);
    }

    fn save_due(&self) -> Option<Instant> {
        self.wanted
            .lock()
            .change
            .and_then(|since| since.checked_add(D::SAVE_DELAY))
    }

    fn load_locked(
        &self,
        dir: &Path,
        file: &Path,
        io: &mut DocIo<D>,
        report: &mut LoadedStores,
    ) -> Result<(), StoreError> {
        if self.loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        self.reload_locked(dir, file, io, report)
    }

    fn reload_locked(
        &self,
        dir: &Path,
        file: &Path,
        io: &mut DocIo<D>,
        report: &mut LoadedStores,
    ) -> Result<(), StoreError> {
        let path = dir.join(file);
        let doc = match Document::<D>::open(path.clone()) {
            Ok(doc) => doc,
            Err(err) => {
                if !self.load_failed.swap(true, Ordering::SeqCst) {
                    tracing::warn!(target: "ned_store", "cannot read {}: {err}", path.display());
                }
                return Err(err);
            }
        };
        self.load_failed.store(false, Ordering::SeqCst);
        report
            .renamed_corrupt
            .extend(doc.renamed_aside().map(Path::to_path_buf));
        if !doc.is_read_only() {
            report.documents += 1;
        } else if !io.read_only {
            tracing::warn!(
                target: "ned_store",
                "{} is from a newer ned; changes will not be saved",
                path.display()
            );
            report.read_only.push(file.to_string_lossy().into_owned());
        }
        io.read_only = doc.is_read_only();
        let disk = doc.get().clone();
        self.replace_with(|current, version| {
            if version == io.persisted {
                disk
            } else {
                D::merge(current.clone(), disk)
            }
        });
        io.doc = Some(doc);
        self.loaded.store(true, Ordering::Release);
        Ok(())
    }

    fn save_locked(&self, io: &mut DocIo<D>) -> Result<(), StoreError> {
        let (value, version) = {
            let current = self.value.read();
            (Arc::clone(&current.0), current.1)
        };
        if version == self.settled.load(Ordering::SeqCst) {
            return Ok(());
        }
        let Some(doc) = io.doc.as_mut() else {
            return Ok(());
        };
        doc.set((*value).clone());
        match doc.save()? {
            SaveOutcome::Written => {}
            SaveOutcome::Merged => {
                let merged = doc.get().clone();
                self.replace_with(|current, now| {
                    if now == version {
                        merged
                    } else {
                        D::merge(current.clone(), merged)
                    }
                });
            }
            SaveOutcome::ReadOnly => io.read_only = true,
        }
        if !io.read_only {
            io.persisted = version;
        }
        self.settled.store(version, Ordering::SeqCst);
        Ok(())
    }
}

impl<D: DocSchema> StoreFile for DocCell<D> {
    fn is_journal(&self) -> bool {
        false
    }

    fn load(&self, dir: &Path, report: &mut LoadedStores) -> Result<(), StoreError> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        if self.loaded.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.load_locked(dir, file, &mut self.io.lock(), report)
    }

    fn want_load(&self, now: Instant) {
        self.wanted.lock().load.get_or_insert(now);
    }

    fn due(&self) -> Option<Instant> {
        let load = self.wanted.lock().load;
        load.into_iter().chain(self.save_due()).min()
    }

    fn unwritten(&self) -> bool {
        self.value.read().1 != self.settled.load(Ordering::SeqCst)
    }

    fn write(&self, dir: &Path, now: Instant, all: bool, report: &mut LoadedStores) -> Option<String> {
        let file = self.file.as_ref()?;
        let mut io = self.io.lock();
        let loaded = self.load_locked(dir, file, &mut io, report);
        let due = all || self.save_due().is_some_and(|at| at <= now);
        {
            let mut wanted = self.wanted.lock();
            wanted.load = None;
            if due {
                wanted.change = None;
            }
        }
        // A failed load prevents merging. Retry on the next change or at exit.
        if !due {
            return None;
        }
        let result = if let Err(err) = loaded {
            Err(err)
        } else if io.read_only {
            // A newer ned's document: the changes live in memory for the session.
            self.settled.store(self.value.read().1, Ordering::SeqCst);
            Ok(())
        } else {
            self.save_locked(&mut io)
        };
        let mut problem = None;
        match result {
            Ok(()) => io.failing = false,
            Err(err) if !io.failing => {
                io.failing = true;
                problem = Some(logged(format!("could not save {err}")));
            }
            Err(_) => {}
        }
        // Changes during a save get a fresh delay. A failed save waits for a change or exit.
        if !io.failing && self.unwritten() {
            self.wanted.lock().change.get_or_insert(now);
        }
        problem
    }
}

pub struct DocHandle<D: DocSchema> {
    cell: Arc<DocCell<D>>,
    service: Weak<Stores>,
}

impl<D: DocSchema> Clone for DocHandle<D> {
    fn clone(&self) -> Self {
        Self {
            cell: Arc::clone(&self.cell),
            service: Weak::clone(&self.service),
        }
    }
}

impl<D: DocSchema + fmt::Debug> fmt::Debug for DocHandle<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = Arc::clone(&self.cell.value.read().0);
        f.debug_tuple("DocHandle").field(&value).finish()
    }
}

impl<D: DocSchema> DocHandle<D> {
    /// Before loading, returns the default plus local changes and requests a load unless one failed.
    pub fn get(&self) -> Arc<D> {
        if !self.cell.loaded.load(Ordering::Relaxed) {
            self.ask_load();
        }
        Arc::clone(&self.cell.value.read().0)
    }

    pub fn is_loaded(&self) -> bool {
        self.cell.loaded.load(Ordering::Acquire)
            || self.cell.file.is_none()
            || self.service.upgrade().is_none_or(|stores| stores.files.is_none())
    }

    /// For synchronous load units only. Tasks use `read`.
    pub fn load_blocking(&self) -> Result<(), StoreError> {
        if !self.is_loaded()
            && let Some(stores) = self.service.upgrade()
            && let Some(files) = &stores.files
        {
            let mut report = LoadedStores::default();
            self.cell.load(&files.dir, &mut report)?;
            report.report_to(&stores.problems);
        }
        Ok(())
    }

    /// Retries a failed load on the next call.
    pub async fn read(&self) -> Result<Arc<D>, String> {
        if self.is_loaded() {
            return Ok(self.get());
        }
        self.read_from_disk(false).await
    }

    /// Include changes saved by other instances, preserving unsaved local updates.
    pub async fn read_fresh(&self) -> Result<Arc<D>, String> {
        self.read_from_disk(true).await
    }

    async fn read_from_disk(&self, refresh: bool) -> Result<Arc<D>, String> {
        if let Some(service) = self.service.upgrade()
            && let (Some(files), Some(file)) = (&service.files, &self.cell.file)
        {
            let dir = files.dir.clone();
            let file = file.clone();
            let stores = Arc::clone(&service);
            let cell = Arc::clone(&self.cell);
            files
                .cpu
                .run(Prio::Io, CancelToken::never(), move |_| {
                    let mut report = LoadedStores::default();
                    let loaded = if refresh {
                        cell.reload_locked(&dir, &file, &mut cell.io.lock(), &mut report)
                    } else {
                        cell.load_locked(&dir, &file, &mut cell.io.lock(), &mut report)
                    };
                    report.report_to(&stores.problems);
                    loaded
                })
                .await
                .map_err(|err| err.to_string())?
                .map_err(|err| err.to_string())?;
        }
        Ok(self.get())
    }

    fn ask_load(&self) {
        if self.cell.file.is_none() {
            return;
        }
        let Some(service) = self.service.upgrade().map(StoreService) else {
            return;
        };
        let Some(files) = &service.0.files else {
            return;
        };
        if self.cell.load_failed.load(Ordering::SeqCst) || self.cell.wanted.lock().load.is_some() {
            return;
        }
        self.cell.want_load(files.clock.now());
        service.schedule();
    }

    /// Capture this update count as `made_at` when preparing a value for [`DocHandle::replace_saved`].
    pub fn version(&self) -> u64 {
        self.cell.value.read().1
    }

    /// Publish only after saving. Return `false` without writing if `made_at` is already stale
    /// when the write starts.
    pub async fn replace_saved(&self, value: D, made_at: u64) -> Result<bool, String> {
        let service = self.service.upgrade().ok_or("The store has closed")?;
        let Some(files) = &service.files else {
            let mut current = true;
            self.cell.replace_with(|newer, version| {
                current = version == made_at;
                if current { value } else { newer.clone() }
            });
            return Ok(current);
        };
        let stores = Arc::clone(&service);
        let file = files
            .dir
            .join(self.cell.file.as_ref().ok_or("Document has no state file")?);
        let cell = Arc::clone(&self.cell);
        files
            .cpu
            .run(Prio::Io, CancelToken::never(), move |_| {
                let mut io = cell.io.lock();
                let version = cell.value.read().1;
                if version != made_at {
                    return Ok(false);
                }
                let doc = match &mut io.doc {
                    Some(doc) => doc,
                    slot @ None => {
                        let doc = Document::open(file.clone()).map_err(|err| err.to_string())?;
                        if let Some(aside) = doc.renamed_aside() {
                            stores.problems.corrupt(aside);
                        }
                        slot.insert(doc)
                    }
                };
                doc.set(value);
                if doc.save().map_err(|err| err.to_string())? == SaveOutcome::ReadOnly {
                    return Err(format!("{} is read-only", file.display()));
                }
                // A concurrent update gets the next write. Readers keep their old snapshot during I/O.
                cell.replace_with(|current, now| {
                    if now == version {
                        cell.settled.store(version, Ordering::SeqCst);
                        doc.get().clone()
                    } else {
                        D::merge(current.clone(), doc.get().clone())
                    }
                });
                io.persisted = version;
                io.read_only = false;
                io.failing = false;
                cell.loaded.store(true, Ordering::SeqCst);
                Ok(true)
            })
            .await
            .map_err(|err| err.to_string())?
    }

    /// Updates run one at a time. Reads inside `f` see the previous value.
    /// Updating the same document inside `f` panics and leaves the value unchanged.
    pub fn update(&self, f: impl FnOnce(&mut D)) {
        let service = self.service.upgrade().map(StoreService);
        let now = service
            .as_ref()
            .and_then(|service| service.0.files.as_ref())
            .map(|files| files.clock.now());
        self.cell.update(f, now);
        if let Some(service) = service {
            service.schedule();
        }
    }
}

pub struct JournalHandle<S: JournalState> {
    cell: Arc<JournalCell<S>>,
    service: StoreService,
}

impl<S: JournalState> Clone for JournalHandle<S> {
    fn clone(&self) -> Self {
        Self {
            cell: Arc::clone(&self.cell),
            service: self.service.clone(),
        }
    }
}

impl<S: JournalState> fmt::Debug for JournalHandle<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JournalHandle")
            .field("file", &self.cell.file)
            .finish_non_exhaustive()
    }
}

impl<S: JournalState> JournalHandle<S> {
    pub fn is_loaded(&self) -> bool {
        self.cell.loaded.load(Ordering::Acquire) || self.cell.file.is_none() || self.service.0.files.is_none()
    }

    /// For synchronous load units only. Tasks use `load`.
    pub fn load_blocking(&self) -> Result<(), StoreError> {
        let Some(files) = &self.service.0.files else {
            return Ok(());
        };
        let mut report = LoadedStores::default();
        let result = self.cell.load(&files.dir, &mut report);
        report.report_to(&self.service.0.problems);
        result
    }

    /// Wait for the initial replay without waiting for unrelated stores.
    pub async fn load(&self) -> Result<(), StoreError> {
        if self.cell.loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        let (Some(files), Some(file)) = (&self.service.0.files, &self.cell.file) else {
            return Ok(());
        };
        let handle = self.clone();
        let job = files
            .cpu
            .run(Prio::Io, CancelToken::never(), move |_| handle.load_blocking());
        contained(job, "loading a journal")
            .await
            .map_err(|message| StoreError::Io {
                path: files.dir.join(file),
                kind: ned_base::ErrorKind::Io,
                message,
            })?
    }

    pub fn append(&self, record: S::Record) {
        self.append_if(record, |_| true);
    }

    /// Check the snapshot and append under the same lock as replay.
    pub fn append_if(&self, record: S::Record, current: impl FnOnce(&S) -> bool) -> bool {
        self.service.append_if(&self.cell, record, current)
    }

    /// `f` can append to the same journal while reading its snapshot. Other instances' records
    /// appear on a later read.
    pub fn read<T>(&self, f: impl FnOnce(&S) -> T) -> T {
        self.service.refresh(&self.cell);
        f(&self.cell.snapshot())
    }
}

impl JournalHandle<crate::schema::recent::RecentFiles> {
    /// Forgets a missing file only if no visit or replay superseded the check.
    pub fn forget_if_current(&self, path: &Path, visit: u64) -> bool {
        // Record the visit we saw in case another editor visits before we write.
        // Drop the snapshot before appending to avoid copying the whole list.
        let seen = {
            let files = self.cell.snapshot();
            files
                .visited_at(path)
                .filter(|_| files.visit_number(path) == Some(visit))
        };
        let Some(seen) = seen else {
            return false;
        };
        let record = crate::schema::recent::RecentRecord::forget_seen(path, seen);
        self.append_if(record, |files| files.visit_number(path) == Some(visit))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::schema::recent::{RecentFiles, RecentRecord};

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    struct Marks {
        marks: Vec<String>,
    }

    impl DocSchema for Marks {
        const FORMAT: &'static str = "test-marks";
        const VERSION: u32 = 1;

        fn merge(mine: Self, _theirs: Self) -> Self {
            mine
        }

        fn migrate(v: serde_json::Value, _from: u32) -> Result<Self, StoreError> {
            serde_json::from_value(v).map_err(|e| StoreError::corrupt(Path::new(""), e))
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    struct OtherMarks {
        other: Vec<String>,
    }

    impl DocSchema for OtherMarks {
        const FORMAT: &'static str = "test-other-marks";
        const VERSION: u32 = 1;

        fn merge(mine: Self, _theirs: Self) -> Self {
            mine
        }

        fn migrate(v: serde_json::Value, _from: u32) -> Result<Self, StoreError> {
            serde_json::from_value(v).map_err(|e| StoreError::corrupt(Path::new(""), e))
        }
    }

    fn ends_in_time(body: impl FnOnce() + Send + 'static) {
        let (done, ended) = mpsc::channel();
        std::thread::spawn(move || {
            body();
            let _ = done.send(());
        });
        assert!(
            ended.recv_timeout(Duration::from_secs(10)).is_ok(),
            "the store deadlocked"
        );
    }

    #[test]
    fn histories_add_as_emacs_does_and_refuse_secrets() {
        let store = StoreService::in_memory();
        for v in ["a", "b", "b", "a", ""] {
            store.history_add("find-file", HistoryValue::now(v));
        }
        let values: Vec<_> = store.history("find-file").into_iter().map(|h| h.value).collect();
        assert_eq!(values, [Arc::from("a"), Arc::from("b"), Arc::from("a")]);
        assert!(store.history("other").is_empty());
        for secret in [
            "curl -H token=abc",
            "BORG_PASSPHRASE=abc borg list",
            "DB_PASS=abc ./run",
            "SSHPASS=abc sshpass -e ssh h",
            "MYSQL_PWD=abc mysql",
            "PASS=abc ./run",
            "DBPASS=abc ./run",
            "cd app && GITHUB_PAT=abc ./run",
            "env NPM_CREDS=abc npm ci",
            "GPG_PIN=abc ./run",
            "SESSION_COOKIE=abc ./run",
            "JWT=abc curl h",
            "HTTP_AUTH=abc ./run",
            "AWS_SECRET_ACCESS_KEY=abc aws s3 ls",
            "cmake -DAPP_KEY=abc .",
        ] {
            store.history_add("shell", HistoryValue::now(secret));
            assert!(store.history("shell").is_empty(), "{secret}");
        }
        for plain in [
            "make KEYBOARD=corne KEYMAP=default",
            "git log --author=me",
            "GIT_AUTHOR_NAME=me git commit",
            "key={item.id}",
            "COMPAT=1 make",
        ] {
            store.history_add("plain", HistoryValue::now(plain));
            assert_eq!(&*store.history("plain")[0].value, plain);
        }
        store.history_add("shell", HistoryValue::now("export API_KEY=x"));
        assert!(store.history("shell").is_empty(), "secrets are never kept");
        store.set_history_ignore(&["^ "]).unwrap();
        store.history_add("shell", HistoryValue::now("token=now-allowed"));
        store.history_add("shell", HistoryValue::now(" hidden"));
        assert_eq!(store.history("shell").len(), 1);
        assert!(store.set_history_ignore(&["("]).is_err());
        store.history_remove("find-file", "a");
        assert_eq!(store.history("find-file").len(), 1);
        assert!(store.is_idle());
    }

    #[test]
    fn document_files_stay_below_the_state_directory() {
        assert_eq!(file_of("menus", "json"), Some(PathBuf::from("menus.json")));
        assert_eq!(
            file_of("pkg/x/prefs", "json"),
            Some(PathBuf::from("pkg/x/prefs.json"))
        );
        for bad in ["", "../x", "/abs", "a/../b"] {
            assert_eq!(file_of(bad, "json"), None, "{bad}");
        }
    }

    #[test]
    fn startup_cannot_snapshot_between_the_load_check_and_registration() {
        let dir = std::env::temp_dir().join(format!("ned-register-{}", std::process::id()));
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let mut store = StoreService::open(StoreConfig {
            dir: dir.clone(),
            cpu: CpuPool::new(ned_base::PoolConfig::small()),
            clock: Arc::new(ned_base::ManualClock::new()),
            rt: rt.handle().clone(),
        });
        Arc::get_mut(&mut store.0).unwrap().before_insert = Some(|stores| {
            // Start load_all just after the registrar decided to leave loading to startup.
            assert!(!stores.loaded.swap(true, Ordering::SeqCst));
            assert!(
                stores.cells.try_lock().is_none(),
                "startup could miss the new store"
            );
        });
        let recent = store.journal::<RecentFiles>();
        assert!(store.0.loaded.load(Ordering::SeqCst));
        rt.block_on(store.load_all());
        assert!(recent.cell.loaded.load(Ordering::SeqCst));
        assert!(dir.join(RecentFiles::FILE).is_file());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_callbacks_can_read_and_append_but_cannot_repeat_an_update() {
        ends_in_time(|| {
            let store = StoreService::in_memory();
            let marks = store.document::<Marks>("bookmarks");
            let inner = marks.clone();
            let nested = std::panic::catch_unwind(AssertUnwindSafe(|| {
                marks.update(|_| inner.update(|m| m.marks.push("lost".into())));
            }));
            assert!(nested.is_err());
            assert!(marks.get().marks.is_empty(), "nothing changed");
            marks.update(|m| {
                m.marks.push("y".into());
                assert!(inner.get().marks.is_empty());
            });
            assert_eq!(marks.get().marks, ["y"]);

            let recent = store.journal::<RecentFiles>();
            let visit = RecentRecord::visit(Path::new("/a"), SystemTime::now());
            recent.read(|_| recent.append(visit));
            assert_eq!(recent.read(RecentFiles::len), 1);
        });
    }

    #[test]
    fn failed_writes_keep_a_reset_and_foreign_records_before_the_local_batch() {
        let record = |v| HistoryRecord::add("file", &HistoryValue::now(v));
        for committed in [0, 1] {
            let cell = JournalCell::<Histories>::new(Some(Histories::FILE.into()));
            let mut io = cell.io.lock();
            io.synced.apply(record("superseded"));
            cell.swap_state(io.synced.clone());
            let now = Instant::now();
            let error = StoreError::io(Path::new(Histories::FILE), &std::io::ErrorKind::WriteZero.into());
            let failure = if committed == 0 {
                error
            } else {
                StoreError::PartialAppend {
                    written: committed,
                    source: Box::new(error),
                }
            };
            let records = vec![record("a"), record("b")];
            let seen = vec![Seen::Reset, Seen::Record(record("foreign"))];
            cell.append(record("during"), Some(now), |_| true);
            assert!(
                cell.finish_batch(&mut io, now, records, seen, Err(failure))
                    .is_err()
            );
            let entries = cell.snapshot().get("file");
            let values: Vec<_> = entries.iter().map(|v| &*v.value).collect();
            assert_eq!(values, ["during", "b", "a", "foreign"]);
            let pending = cell.pending.lock();
            let retry: Vec<_> = pending.records.iter().map(|r| r.v.as_str()).collect();
            assert_eq!(retry, ["a", "b", "during"][committed..]);
            assert_eq!(pending.unsynced.is_some(), committed != 0);
        }
    }

    #[test]
    fn exit_flush_saves_other_stores_while_a_journal_or_document_is_locked() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let dir = ned_platform::test_tools::Scratch::new("flush-locks").unwrap();
        let store = StoreService::open(StoreConfig {
            dir: dir.to_path_buf(),
            cpu: CpuPool::new(ned_base::PoolConfig::small()),
            clock: Arc::new(ned_base::ManualClock::new()),
            rt: rt.handle().clone(),
        });
        let session = store.document::<Marks>("session");
        let history = dir.join(Histories::FILE);
        let document = dir.join("session.json");
        for lock_history in [true, false] {
            let (lock, other): (_, &dyn StoreFile) = if lock_history {
                (crate::lock::lock_file(&history).unwrap(), session.cell.as_ref())
            } else {
                (
                    crate::lock::lock_sibling(&document).unwrap(),
                    store.0.histories.as_ref(),
                )
            };
            session.update(|s| s.marks.push("here".into()));
            let name = if lock_history { "one" } else { "two" };
            store.history_add("file", HistoryValue::now(name));
            // Leave the ordinary writer parked on its runtime until the exit jobs have run.
            let mut flush = pin!(store.flush(Duration::from_secs(2)));
            assert!(flush.as_mut().now_or_never().is_none());
            let until = Instant::now() + Duration::from_secs(2);
            while other.unwritten() && Instant::now() < until {
                std::thread::yield_now();
            }
            let saved = !other.unwritten();
            drop(lock);
            rt.block_on(flush);
            assert!(
                saved,
                "another file waited for the lock (history locked: {lock_history})"
            );
        }
        assert!(std::fs::read_to_string(history).unwrap().contains("two"));
        assert_eq!(Document::<Marks>::open(document).unwrap().get().marks.len(), 2);
    }

    #[test]
    fn a_record_still_owing_its_newline_keeps_the_store_unwritten() {
        let dir = ned_platform::test_tools::Scratch::new("owed-newline").unwrap();
        let file = PathBuf::from(Histories::FILE);
        let cell = JournalCell::<Histories>::new(Some(file.clone()));
        let mut report = LoadedStores::default();
        cell.load(&dir, &mut report).unwrap();
        let now = Instant::now();
        {
            let mut io = cell.io.lock();
            let journal = io.journal.as_mut().unwrap();
            let record = HistoryRecord::add("file", &HistoryValue::now("a"));
            let err = journal.append_without_last_newline(&[record]);
            assert!(matches!(err, StoreError::PartialAppend { written: 1, .. }));
            cell.pending.lock().unsynced = Some(now);
        }
        let path = dir.join(&file);
        // Another editor holds the lock past the wait, so completing the line fails; the sync works.
        let holder = ned_platform::fs::ops::open_append(&path, 0o600).unwrap();
        assert!(ned_platform::fs::ops::try_lock(&holder).unwrap());
        cell.write(&dir, now, true, &mut report);
        assert!(cell.unwritten(), "the newline is still owed");
        drop(holder);
        cell.write(&dir, now, true, &mut report);
        assert!(!cell.unwritten());
        assert!(std::fs::read(&path).unwrap().ends_with(b"\n"));
    }

    #[test]
    fn early_removals_wait_for_a_last_line_the_load_could_not_complete() {
        let record = |v| HistoryRecord::add("file", &HistoryValue::now(v));
        let cell = JournalCell::<Histories>::new(Some(Histories::FILE.into()));
        let now = Instant::now();
        assert!(cell.append(HistoryRecord::delete("file", "secret"), Some(now), |_| true));
        let mut io = cell.io.lock();
        // The load read "keep"; "secret" is on the unfinished last line, and completing it failed.
        io.synced.apply(record("keep"));
        cell.swap_in(io.synced.clone(), false);
        let records = std::mem::take(&mut cell.pending.lock().records);
        assert_eq!(records.len(), 1, "the removal waits for the first write");
        let seen = vec![Seen::Record(record("secret"))];
        cell.finish_batch(&mut io, now, records, seen, Ok(())).unwrap();
        let entries = cell.snapshot().get("file");
        let values: Vec<_> = entries.iter().map(|v| &*v.value).collect();
        assert_eq!(values, ["keep"]);
    }

    #[test]
    fn a_checked_removal_appended_during_a_write_gives_way_to_a_visit_that_write_read() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let (file, other) = (Path::new("/f"), Path::new("/g"));
        let cell = JournalCell::<RecentFiles>::new(Some(RecentFiles::FILE.into()));
        let mut io = cell.io.lock();
        io.synced.apply(RecentRecord::visit(file, at));
        cell.swap_state(io.synced.clone());
        let now = Instant::now();
        assert!(cell.append(RecentRecord::forget_seen(file, at), Some(now), |_| true));
        // Another editor visited another file and this one again, all in the same second.
        let seen = vec![
            Seen::Record(RecentRecord::visit(other, at)),
            Seen::Record(RecentRecord::visit(file, at)),
        ];
        cell.finish_batch(&mut io, now, Vec::new(), seen, Ok(())).unwrap();
        assert!(
            cell.pending.lock().records.is_empty(),
            "the removal is not written"
        );
        assert_eq!(cell.snapshot().visited_at(file), Some(at));
    }

    #[test]
    fn a_waiting_loader_does_not_replay_over_read_only_session_changes() {
        let dir = std::env::temp_dir().join(format!("ned-journal-session-{}", std::process::id()));
        let file = Path::new(Histories::FILE);
        crate::atomic::write_state(&dir.join(file), b"{\"format\":\"ned.history\",\"version\":9}\n").unwrap();
        let cell = JournalCell::<Histories>::new(Some(file.to_owned()));
        let now = Instant::now();
        cell.append(
            HistoryRecord::add("search", &HistoryValue::now("mine")),
            Some(now),
            |_| true,
        );
        cell.write(&dir, now, false, &mut LoadedStores::default());
        assert!(cell.pending.lock().records.is_empty());
        // The loader passed the outer loaded check before the writer acquired the I/O lock.
        let mut report = LoadedStores::default();
        cell.load_locked(&dir, file, &mut cell.io.lock(), &mut report)
            .unwrap();
        assert!(report.read_only.is_empty());
        assert_eq!(cell.snapshot().newest("search").unwrap().value.as_ref(), "mine");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_load_waits_for_a_running_update_and_keeps_its_change() {
        let cell = Arc::new(DocCell::<Marks>::new(None));
        let (entered, in_update) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let updater = {
            let cell = Arc::clone(&cell);
            std::thread::spawn(move || {
                cell.update(
                    |m| {
                        entered.send(()).unwrap();
                        wait.recv().unwrap();
                        m.marks.push("mine".into());
                    },
                    None,
                );
            })
        };
        in_update.recv().unwrap();
        let loader = {
            let cell = Arc::clone(&cell);
            std::thread::spawn(move || {
                cell.replace_with(|current, _| {
                    let mut loaded = current.clone();
                    loaded.marks.push("disk".into());
                    loaded
                });
            })
        };
        // Give the loader a chance to try the merge while the update still holds its copy.
        std::thread::sleep(Duration::from_millis(20));
        go.send(()).unwrap();
        updater.join().unwrap();
        loader.join().unwrap();
        assert_eq!(cell.value.read().0.marks, ["mine", "disk"]);
    }

    #[test]
    fn named_journals_and_files_of_another_schema() {
        let store = StoreService::in_memory();
        let visits = store.journal_named::<RecentFiles>("pkg/demo/visits");
        visits.append(RecentRecord::visit(Path::new("/v"), SystemTime::now()));
        assert_eq!(
            store
                .journal_named::<RecentFiles>("pkg/demo/visits")
                .read(RecentFiles::len),
            1,
            "handles of one name share the state"
        );
        assert_eq!(store.journal::<RecentFiles>().read(RecentFiles::len), 0);
        assert_eq!(visits.cell.file, Some(PathBuf::from("pkg/demo/visits.jsonl")));

        let marks = store.document::<Marks>("shared");
        let other = store.document::<OtherMarks>("shared");
        assert_eq!(marks.cell.file, Some(PathBuf::from("shared.json")));
        assert_eq!(other.cell.file, None, "the second schema stays in memory");
        other.update(|o| o.other.push("kept".into()));
        assert_eq!(store.document::<OtherMarks>("shared").get().other, ["kept"]);
        assert_eq!(store.journal_named::<RecentFiles>("history").cell.file, None);
    }
}
