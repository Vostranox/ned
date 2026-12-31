// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The pool, rayon and walkers share a budget sized to leave two CPUs for the core and UI
//! when possible. Interactive work gets a reserve because the core may be waiting for it.

use std::fmt;
use std::future::Future;
use std::panic;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use crossbeam_channel::{Receiver, Sender, unbounded};
use futures_util::future::{self, Either};
use parking_lot::{Condvar, Mutex};
use tokio::sync::oneshot;

use crate::cancel::{CancelToken, Cancelled};
use crate::thread::{Role, spawn_named};
use crate::trace::{self, PanicReport};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Prio {
    Interactive,
    /// Shared permits only, nice +5 on Linux.
    Background,
    /// Blocking I/O: its own workers, outside the CPU budget.
    Io,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolConfig {
    pub cpu_permits: usize,
    pub io_workers: usize,
}

impl PoolConfig {
    pub fn for_machine() -> Self {
        let cpus = thread::available_parallelism().map_or(4, |n| n.get());
        Self {
            cpu_permits: cpus.saturating_sub(2).max(1),
            io_workers: 4,
        }
    }

    /// Tests may run many headless harnesses at once.
    pub fn small() -> Self {
        Self {
            cpu_permits: 2,
            io_workers: 2,
        }
    }
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self::for_machine()
    }
}

#[derive(Clone)]
pub struct CpuBudget(Arc<BudgetShared>);

struct BudgetShared {
    size: usize,
    free: AtomicUsize,
    reserve_free: AtomicBool,
    waiting: AtomicUsize,
    lock: Mutex<()>,
    released: Condvar,
}

impl fmt::Debug for CpuBudget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CpuBudget")
            .field("size", &self.0.size)
            .field("free", &self.available())
            .finish_non_exhaustive()
    }
}

impl CpuBudget {
    pub fn new(permits: usize) -> Self {
        let size = permits.max(1);
        Self(Arc::new(BudgetShared {
            size,
            free: AtomicUsize::new(size),
            reserve_free: AtomicBool::new(true),
            waiting: AtomicUsize::new(0),
            lock: Mutex::new(()),
            released: Condvar::new(),
        }))
    }

    pub fn size(&self) -> usize {
        self.0.size
    }

    pub fn available(&self) -> usize {
        self.0.free.load(Ordering::SeqCst)
    }

    pub fn try_acquire(&self, prio: Prio) -> Option<CpuPermit> {
        let kind = match prio {
            Prio::Io => PermitKind::Uncounted,
            Prio::Background => self.take_shared()?,
            Prio::Interactive => self.take_shared().or_else(|| self.take_reserve())?,
        };
        Some(CpuPermit {
            budget: Arc::clone(&self.0),
            kind,
        })
    }

    /// Blocks the worker. Never call on the core or UI thread.
    pub fn acquire(&self, prio: Prio) -> CpuPermit {
        if let Some(permit) = self.try_acquire(prio) {
            return permit;
        }
        let mut guard = self.0.lock.lock();
        self.0.waiting.fetch_add(1, Ordering::SeqCst);
        let permit = loop {
            if let Some(permit) = self.try_acquire(prio) {
                break permit;
            }
            self.0.released.wait(&mut guard);
        };
        self.0.waiting.fetch_sub(1, Ordering::SeqCst);
        permit
    }

    fn take_shared(&self) -> Option<PermitKind> {
        let mut free = self.0.free.load(Ordering::SeqCst);
        while free > 0 {
            match self
                .0
                .free
                .compare_exchange_weak(free, free - 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Some(PermitKind::Shared),
                Err(now) => free = now,
            }
        }
        None
    }

    fn take_reserve(&self) -> Option<PermitKind> {
        self.0
            .reserve_free
            .swap(false, Ordering::SeqCst)
            .then_some(PermitKind::Reserved)
    }
}

#[must_use = "the permit is returned when dropped"]
pub struct CpuPermit {
    budget: Arc<BudgetShared>,
    kind: PermitKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PermitKind {
    Shared,
    Reserved,
    Uncounted,
}

impl fmt::Debug for CpuPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CpuPermit").field(&self.kind).finish()
    }
}

impl Drop for CpuPermit {
    fn drop(&mut self) {
        match self.kind {
            PermitKind::Shared => {
                self.budget.free.fetch_add(1, Ordering::SeqCst);
            }
            PermitKind::Reserved => self.budget.reserve_free.store(true, Ordering::SeqCst),
            PermitKind::Uncounted => return,
        }
        // A waiter registers under the lock before its last check, so taking the lock here orders this
        // release either before that check or after its wait began.
        if self.budget.waiting.load(Ordering::SeqCst) > 0 {
            let _guard = self.budget.lock.lock();
            self.budget.released.notify_all();
        }
    }
}

trait Job: Send {
    fn live(&self) -> bool;

    fn failed(self: Box<Self>, error: &std::io::Error);

    fn run(self: Box<Self>);
}

struct PoolJob<T, F> {
    f: F,
    tok: CancelToken,
    tx: oneshot::Sender<Result<T, PanicReport>>,
    in_flight: InFlightGuard,
}

impl<T, F> Job for PoolJob<T, F>
where
    T: Send + 'static,
    F: FnOnce(&CancelToken) -> T + Send + 'static,
{
    fn live(&self) -> bool {
        !self.tx.is_closed() && !self.tok.is_cancelled()
    }

    fn failed(self: Box<Self>, error: &std::io::Error) {
        if self.live() {
            let _ = self.tx.send(Err(PanicReport {
                message: format!("Could not start a pool worker: {error}"),
                location: None,
                backtrace: None,
            }));
        }
    }

    fn run(self: Box<Self>) {
        let PoolJob {
            f,
            tok,
            tx,
            in_flight,
        } = *self;
        // Build the report here while the panic site is available on this thread.
        let result = trace::catch(|| f(&tok));
        let _ = tx.send(result);
        drop(in_flight);
    }
}

#[derive(Clone)]
pub struct CpuPool(Arc<PoolShared>);

#[derive(Clone)]
struct PoolShared {
    budget: CpuBudget,
    interactive: Lane,
    background: Lane,
    io: Lane,
    in_flight: Arc<AtomicUsize>,
}

#[derive(Clone)]
struct Lane {
    tx: Sender<Box<dyn Job>>,
    queue: Arc<LaneQueue>,
}

/// Workers must never own a sender or the queue won't disconnect when the pool drops.
struct LaneQueue {
    prio: Prio,
    rx: Receiver<Box<dyn Job>>,
    budget: CpuBudget,
    spawner: Spawner,
    /// Workers started or requested from the spawner.
    workers: Mutex<usize>,
    idle: AtomicUsize,
    max_workers: usize,
}

impl fmt::Debug for CpuPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CpuPool")
            .field("budget", &self.0.budget)
            .field("in_flight", &self.in_flight())
            .finish_non_exhaustive()
    }
}

impl CpuPool {
    /// Create the pool on the main thread so the spawner inherits its priority.
    pub fn new(config: PoolConfig) -> Self {
        let budget = CpuBudget::new(config.cpu_permits);
        let size = budget.size();
        let spawner = Spawner::start();
        Self(Arc::new(PoolShared {
            interactive: Lane::new(Prio::Interactive, size + 1, &budget, &spawner),
            background: Lane::new(Prio::Background, size, &budget, &spawner),
            io: Lane::new(Prio::Io, config.io_workers.max(1), &budget, &spawner),
            budget,
            in_flight: Arc::new(AtomicUsize::new(0)),
        }))
    }

    /// Shares CPU workers, the budget and idle tracking, with a separate queue and workers for
    /// blocking I/O. A cancelled file read can hold a worker until the system call returns.
    pub fn with_separate_io(&self) -> Self {
        let io = &self.0.io.queue;
        Self(Arc::new(PoolShared {
            io: Lane::new(Prio::Io, io.max_workers, &self.0.budget, &io.spawner),
            ..(*self.0).clone()
        }))
    }

    /// Running jobs must poll the token. A worker panic resumes in the awaiting task
    /// with the worker's [`PanicReport`], preserving its location and backtrace.
    /// Dropping the result future lets workers skip queued work. It cannot stop a running job.
    pub fn run<T, F>(
        &self,
        prio: Prio,
        tok: CancelToken,
        f: F,
    ) -> impl Future<Output = Result<T, Cancelled>> + Send + 'static + use<T, F>
    where
        T: Send + 'static,
        F: FnOnce(&CancelToken) -> T + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        self.0.lane(prio).submit(Box::new(PoolJob {
            f,
            tok: tok.clone(),
            tx,
            in_flight: InFlightGuard::enter(&self.0.in_flight),
        }));
        async move {
            let cancelled = pin!(tok.cancelled());
            match future::select(rx, cancelled).await {
                Either::Left((Ok(Ok(value)), _)) => Ok(value),
                Either::Left((Ok(Err(report)), _)) => panic::resume_unwind(Box::new(report)),
                // A worker that skips a cancelled job drops the sender without sending a result.
                Either::Left((Err(_), _)) | Either::Right(_) => Err(Cancelled),
            }
        }
    }

    pub fn budget(&self) -> CpuBudget {
        self.0.budget.clone()
    }

    pub fn in_flight(&self) -> usize {
        self.0.in_flight.load(Ordering::SeqCst)
    }

    pub fn is_idle(&self) -> bool {
        self.in_flight() == 0
    }
}

impl PoolShared {
    fn lane(&self, prio: Prio) -> &Lane {
        match prio {
            Prio::Interactive => &self.interactive,
            Prio::Background => &self.background,
            Prio::Io => &self.io,
        }
    }
}

impl Lane {
    fn new(prio: Prio, max_workers: usize, budget: &CpuBudget, spawner: &Spawner) -> Self {
        let (tx, rx) = unbounded();
        Self {
            tx,
            queue: Arc::new(LaneQueue {
                prio,
                rx,
                budget: budget.clone(),
                spawner: spawner.clone(),
                workers: Mutex::new(0),
                idle: AtomicUsize::new(0),
                max_workers,
            }),
        }
    }

    fn submit(&self, job: Box<dyn Job>) {
        if self.tx.send(job).is_err() {
            // Unreachable while the lane lives: it owns the receiver.
            return;
        }
        self.queue.grow();
    }
}

impl LaneQueue {
    /// Check after both enqueue and dequeue so work arriving as the last idle worker takes
    /// a job cannot go unnoticed.
    fn grow(self: &Arc<Self>) {
        if self.rx.len() <= self.idle.load(Ordering::SeqCst) {
            return;
        }
        let mut workers = self.workers.lock();
        if *workers >= self.max_workers {
            return;
        }
        let index = *workers;
        *workers += 1;
        drop(workers);
        self.spawner.request(Arc::clone(self), index);
    }

    fn start_worker(self: Arc<Self>, index: usize) {
        let (name, role) = match self.prio {
            Prio::Interactive => (format!("ned-cpu-i{index}"), Role::CpuInteractive),
            Prio::Background => (format!("ned-cpu-b{index}"), Role::CpuBackground),
            Prio::Io => (format!("ned-cpu-io{index}"), Role::Io),
        };
        let queue = Arc::clone(&self);
        if let Err(error) = spawn_named(name, role, move || queue.work()) {
            self.start_failed(error);
        }
    }

    fn start_failed(&self, error: std::io::Error) {
        let mut workers = self.workers.lock();
        *workers -= 1;
        if *workers != 0 {
            return;
        }
        // A later submit can start a new worker. Only take the jobs already waiting, and
        // release the lock before waking their callers or dropping their captures.
        let stranded: Vec<_> = self.rx.try_iter().take(self.rx.len()).collect();
        drop(workers);
        for job in stranded {
            job.failed(&error);
        }
    }

    fn work(self: Arc<Self>) {
        loop {
            self.idle.fetch_add(1, Ordering::SeqCst);
            let job = self.rx.recv();
            self.idle.fetch_sub(1, Ordering::SeqCst);
            let Ok(job) = job else {
                return;
            };
            self.grow();
            // Don't keep abandoned jobs in flight during a long wait for a permit.
            if !job.live() {
                continue;
            }
            let _permit = self.budget.acquire(self.prio);
            // The caller may have dropped the future or cancelled while we waited.
            if job.live() {
                job.run();
            }
        }
    }
}

/// Linux workers inherit their creator's nice value and can't lower it without privilege.
/// A dedicated spawner keeps interactive workers from inheriting a submitter's nice +5.
#[derive(Clone)]
struct Spawner(Option<Sender<(Arc<LaneQueue>, usize)>>);

impl Spawner {
    fn start() -> Self {
        let (tx, rx) = unbounded::<(Arc<LaneQueue>, usize)>();
        let started = spawn_named("ned-cpu-spawn".into(), Role::CpuSpawner, move || {
            for (lane, index) in rx {
                lane.start_worker(index);
            }
        });
        Self(started.is_ok().then_some(tx))
    }

    fn request(&self, lane: Arc<LaneQueue>, index: usize) {
        let unsent = match &self.0 {
            Some(tx) => tx.send((lane, index)).err().map(|e| e.into_inner()),
            None => Some((lane, index)),
        };
        if let Some((lane, index)) = unsent {
            lane.start_worker(index);
        }
    }
}

struct InFlightGuard(Arc<AtomicUsize>);

impl InFlightGuard {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(counter))
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn block_on<F: Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn pool(cpu_permits: usize) -> CpuPool {
        CpuPool::new(PoolConfig {
            cpu_permits,
            io_workers: 1,
        })
    }

    fn settle(pool: &CpuPool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pool.is_idle() {
            assert!(Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn held_start() -> (CpuPool, Receiver<(Arc<LaneQueue>, usize)>) {
        let mut pool = pool(1);
        let (start, requests) = unbounded();
        let lane = &mut Arc::get_mut(&mut pool.0).unwrap().background;
        Arc::get_mut(&mut lane.queue).unwrap().spawner = Spawner(Some(start));
        (pool, requests)
    }

    #[test]
    fn a_failed_first_worker_releases_waiting_jobs_and_the_next_submit_can_retry() {
        let (pool, requests) = held_start();
        let submit = || pool.run(Prio::Background, CancelToken::detached(), |_| 42);
        let jobs = [submit(), submit()];
        let (lane, _) = requests.try_recv().unwrap();
        lane.start_failed(std::io::Error::other("worker unavailable"));
        assert!(pool.is_idle());
        for job in jobs {
            let report = trace::catch(|| block_on(job)).unwrap_err();
            assert!(report.message.contains("worker unavailable"));
        }
        let next = submit();
        let (lane, index) = requests.try_recv().unwrap();
        lane.start_worker(index);
        assert_eq!(block_on(next), Ok(42));
    }

    fn wait_for_waiter(budget: &CpuBudget) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while budget.0.waiting.load(Ordering::SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "the worker never waited for the permit"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn jobs_cancelled_while_waiting_for_a_permit_never_run() {
        let pool = pool(1);
        let held = pool.budget().acquire(Prio::Background);
        let tok = CancelToken::detached();
        let ran = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&ran);
        let job = pool.run(Prio::Background, tok.clone(), move |_| {
            flag.store(true, Ordering::SeqCst)
        });
        wait_for_waiter(&pool.budget());
        tok.cancel();
        drop(held);
        assert_eq!(block_on(job), Err(Cancelled));
        settle(&pool, "the cancelled job left the pool");
        assert_eq!(pool.budget().available(), 1);
        assert!(!ran.load(Ordering::SeqCst));
    }

    #[test]
    fn a_job_panic_reports_the_job_site_on_the_awaiting_side() {
        trace::install_panic_hook();
        let pool = pool(1);
        // An earlier panic that no boundary reported leaves its site on this thread.
        assert!(panic::catch_unwind(|| panic!("unrelated")).is_err());
        let report = trace::catch(|| {
            block_on(pool.run(Prio::Interactive, CancelToken::detached(), |_| -> u8 {
                panic!("job failed on line {}", line!())
            }))
        })
        .unwrap_err();
        let line = report.message.rsplit(' ').next().unwrap_or_default();
        assert!(report.message.starts_with("job failed on line "));
        let location = report.location.as_deref().unwrap_or_default();
        assert!(location.contains("cpu_pool.rs"), "{location}");
        assert_eq!(location.split(':').nth(1), Some(line), "{location}");
        assert!(report.backtrace.is_some());
        assert_eq!(
            block_on(pool.run(Prio::Interactive, CancelToken::detached(), |_| 5)),
            Ok(5),
            "the worker survived the panic"
        );
    }

    #[test]
    fn interactive_work_gets_the_reserved_permit_when_the_budget_is_spent() {
        let budget = CpuBudget::new(1);
        let shared = budget.try_acquire(Prio::Background).unwrap();
        assert!(budget.try_acquire(Prio::Background).is_none());
        let reserved = budget.try_acquire(Prio::Interactive).unwrap();
        assert!(budget.try_acquire(Prio::Interactive).is_none());
        assert!(budget.try_acquire(Prio::Io).is_some());
        drop(reserved);
        drop(shared);
        assert_eq!(budget.available(), 1);
    }
}
