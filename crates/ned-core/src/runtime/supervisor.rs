// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The stall oracle uses thread CPU time where available and wall time otherwise.
//! A slow batch names its longest stage and any work that took at least half of that stage.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::collections::hash_map::Entry;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{Clock, RealClock};
use rustc_hash::FxHashMap;

use crate::registry::{RegisterError, Registrar};

pub const STALLS_KEPT: usize = 64;

const WARNING_INTERVAL: Duration = Duration::from_secs(60);

/// Repeated calls of one handler share a warning.
#[derive(Debug, PartialEq, Eq, Hash)]
enum SlowKind {
    Batch,
    Apply,
    Poll,
    Handler(Arc<str>),
}

#[derive(Debug)]
struct Warning {
    last: Instant,
    count: u64,
    worst: Stall,
}

impl Warning {
    fn record(&mut self, sample: &Stall) {
        if self.count == 0 || sample.took > self.worst.took {
            self.worst = sample.clone();
        }
        self.count += 1;
    }

    fn log(&mut self, kind: &SlowKind, now: Instant) {
        tracing::warn!(target: "ned_core", "{}", self.summary(kind, now));
        self.count = 0;
        self.last = now;
    }

    fn summary(&self, kind: &SlowKind, now: Instant) -> String {
        let count = self.count;
        let seconds = now.duration_since(self.last).max(WARNING_INTERVAL).as_secs();
        let (label, singular, plural) = match kind {
            SlowKind::Batch => ("stall", "batch", "batches"),
            SlowKind::Apply => ("stall", "service call", "service calls"),
            SlowKind::Poll => ("stall", "task poll", "task polls"),
            SlowKind::Handler(label) => (&**label, "call", "calls"),
        };
        let unit = if count == 1 { singular } else { plural };
        let origin = match (kind, &self.worst.slowest) {
            (SlowKind::Apply | SlowKind::Poll, _) => format!(" ({})", self.worst.what),
            (_, Some(slowest)) => format!("; {slowest}"),
            _ => String::new(),
        };
        format!(
            "{label}: {count} {unit} over {} ms in the last {seconds} s, worst {:.1} ms{origin}",
            self.worst.limit.as_millis(),
            self.worst.took.as_secs_f64() * 1e3
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stall {
    pub what: Arc<str>,
    pub took: Duration,
    pub limit: Duration,
    pub slowest: Option<Arc<str>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    Wake,
    Window,
    Input,
    Services,
    Timers,
    Events,
    Background,
    Publish,
    Redisplay,
}

impl Stage {
    const ALL: [Stage; 9] = [
        Stage::Wake,
        Stage::Window,
        Stage::Input,
        Stage::Services,
        Stage::Timers,
        Stage::Events,
        Stage::Background,
        Stage::Publish,
        Stage::Redisplay,
    ];

    const fn name(self) -> &'static str {
        match self {
            Stage::Wake => "waking",
            Stage::Window => "window messages",
            Stage::Input => "input",
            Stage::Services => "services",
            Stage::Timers => "timers",
            Stage::Events => "event handlers",
            Stage::Background => "background steps",
            Stage::Publish => "publishing",
            Stage::Redisplay => "redisplay",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WorkName {
    Origin(&'static str),
    Label(Arc<str>),
    View(Arc<str>),
}

impl fmt::Display for WorkName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkName::Origin(name) => f.write_str(name),
            WorkName::Label(name) => f.write_str(name),
            WorkName::View(buffer) => write!(f, "drawing {buffer}"),
        }
    }
}

/// Each subscription keeps its name and totals together. Timing it needs no lookup or allocation.
#[derive(Debug, Default)]
pub(crate) struct HandlerTime {
    pub(crate) name: Arc<str>,
    /// The last batch that ran the handler in each stage and its total for that stage.
    stages: [Cell<(u64, Duration)>; Stage::ALL.len()],
}

impl HandlerTime {
    pub(crate) fn new(name: Arc<str>) -> Self {
        Self {
            name,
            stages: Default::default(),
        }
    }
}

#[derive(Debug, Default)]
struct StageWork {
    busy: Duration,
    handler: Option<(WorkName, Duration)>,
    named: Vec<(WorkName, Duration)>,
}

/// Stage boundaries use the busy time since the start of the batch. Only a slow batch makes text.
#[derive(Debug, Default)]
struct BatchWork {
    current: Option<(Stage, Stopwatch)>,
    elapsed: Duration,
    stages: [StageWork; Stage::ALL.len()],
}

impl BatchWork {
    fn begin(&mut self, first: Stage, start: Stopwatch) {
        self.current = Some((first, start));
        self.elapsed = Duration::ZERO;
        for stage in &mut self.stages {
            stage.busy = Duration::ZERO;
            stage.handler = None;
            stage.named.clear();
        }
    }

    fn enter(&mut self, stage: Stage) {
        if let Some((current, start)) = self.current
            && current != stage
        {
            self.finish_stage(start.busy(), Some(stage));
        }
    }

    fn finish_stage(&mut self, elapsed: Duration, next: Option<Stage>) -> bool {
        let Some((stage, start)) = self.current else {
            return false;
        };
        self.stages[stage as usize].busy += elapsed.saturating_sub(self.elapsed);
        self.elapsed = elapsed;
        self.current = next.map(|stage| (stage, start));
        true
    }

    fn name(&mut self, name: WorkName, busy: Duration) {
        let Some((stage, _)) = self.current else {
            return;
        };
        let named = &mut self.stages[stage as usize].named;
        match named.iter_mut().find(|(known, _)| *known == name) {
            Some((_, total)) => *total += busy,
            None => named.push((name, busy)),
        }
    }

    fn handler(&mut self, batch: u64, handler: &HandlerTime, busy: Duration) {
        let Some((stage, _)) = self.current else {
            return;
        };
        let slot = &handler.stages[stage as usize];
        let (last, previous) = slot.get();
        let total = if last == batch { previous + busy } else { busy };
        slot.set((batch, total));
        let leader = &mut self.stages[stage as usize].handler;
        if leader.as_ref().is_none_or(|(_, best)| total > *best) {
            *leader = Some((WorkName::Label(Arc::clone(&handler.name)), total));
        }
    }

    fn slowest(&self) -> Option<String> {
        let stage = Stage::ALL
            .into_iter()
            .max_by_key(|stage| self.stages[*stage as usize].busy)?;
        let work = &self.stages[stage as usize];
        let busy = work.busy;
        let mut text = format!("{} took {:.1} ms", stage.name(), busy.as_secs_f64() * 1e3);
        let named = work.named.iter().chain(&work.handler);
        if let Some((name, took)) = named.max_by_key(|(_, took)| *took)
            && *took * 2 >= busy
        {
            text.push_str(&format!(", mostly {name}"));
        }
        Some(text)
    }
}

/// Use wall time for latency budgets and busy time for stall reports.
#[derive(Clone, Copy, Debug)]
pub struct Stopwatch {
    wall: Instant,
    cpu: Option<Duration>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Elapsed {
    pub(crate) wall: Duration,
    pub(crate) busy: Duration,
}

impl Elapsed {
    pub(crate) fn new(wall: Duration, cpu: Option<Duration>) -> Self {
        Self {
            wall,
            busy: cpu.unwrap_or(wall),
        }
    }
}

impl Stopwatch {
    pub fn start() -> Self {
        Self {
            wall: Instant::now(),
            cpu: ned_platform::thread_cpu_time(),
        }
    }

    pub fn wall(&self) -> Duration {
        self.wall.elapsed()
    }

    /// The thread's CPU time since the start, or wall time without a thread CPU clock.
    /// Read it on the thread that started the stopwatch.
    pub fn busy(&self) -> Duration {
        self.cpu_elapsed().unwrap_or_else(|| self.wall())
    }

    fn cpu_elapsed(&self) -> Option<Duration> {
        let start = self.cpu?;
        Some(ned_platform::thread_cpu_time()?.saturating_sub(start))
    }

    pub(crate) fn elapsed(&self) -> Elapsed {
        Elapsed::new(self.wall(), self.cpu_elapsed())
    }
}

#[derive(Debug, Default)]
pub struct StallOracle {
    batches: Cell<u64>,
    busy: Cell<Duration>,
    worst_batch: Cell<Duration>,
    worst_apply: Cell<Duration>,
    worst_poll: Cell<Duration>,
    stalls: RefCell<VecDeque<Stall>>,
    stall_count: Cell<u64>,
    work: RefCell<BatchWork>,
    warnings: RefCell<FxHashMap<SlowKind, Warning>>,
    /// Avoid scanning the warning table on every turn.
    next_warning: Cell<Option<Instant>>,
}

impl StallOracle {
    pub fn batch_limit() -> Duration {
        Self::scaled(Duration::from_millis(16))
    }

    pub fn apply_limit() -> Duration {
        Self::scaled(Duration::from_millis(4))
    }

    fn scaled(limit: Duration) -> Duration {
        if cfg!(debug_assertions) { limit * 10 } else { limit }
    }

    pub(crate) fn begin_batch(&self, first: Stage, start: Stopwatch) {
        self.work.borrow_mut().begin(first, start);
    }

    pub(crate) fn enter(&self, stage: Stage) {
        self.work.borrow_mut().enter(stage);
    }

    pub(crate) fn name_work(&self, name: WorkName, busy: Duration) {
        self.work.borrow_mut().name(name, busy);
    }

    pub fn record_batch(&self, took: Duration) {
        self.batch_with_clock(took, &RealClock);
    }

    fn batch_with_clock(&self, took: Duration, clock: &impl Clock) {
        self.batches.set(self.batches.get() + 1);
        self.busy.set(self.busy.get() + took);
        self.worst_batch.set(self.worst_batch.get().max(took));
        let named = self.work.borrow_mut().finish_stage(took, None);
        let limit = Self::batch_limit();
        let due = self.next_warning.get();
        if took <= limit && due.is_none() {
            return;
        }
        let now = clock.now();
        if took > limit {
            let sample = Stall {
                what: Arc::from("batch"),
                took,
                limit,
                slowest: named
                    .then(|| self.work.borrow().slowest())
                    .flatten()
                    .map(Arc::from),
            };
            self.stall(SlowKind::Batch, sample, now);
        }
        // A burst can end without another slow call. Report it on the next ordinary
        // turn after the interval, without waking an idle editor for logging.
        if due.is_some_and(|at| now >= at) {
            self.flush_warnings(now);
        }
    }

    pub fn record_apply(&self, origin: &str, took: Duration) {
        self.worst_apply.set(self.worst_apply.get().max(took));
        if took > Self::apply_limit() {
            let sample = Stall {
                what: Arc::from(origin),
                took,
                limit: Self::apply_limit(),
                slowest: None,
            };
            self.stall(SlowKind::Apply, sample, Instant::now());
        }
    }

    /// A poll between turns occupies the core by itself, so it gets the same limit as a batch.
    pub fn record_poll(&self, task: &str, took: Duration) {
        self.busy.set(self.busy.get() + took);
        self.worst_poll.set(self.worst_poll.get().max(took));
        if took > Self::batch_limit() {
            let sample = Stall {
                what: Arc::from(format!("task {task}")),
                took,
                limit: Self::batch_limit(),
                slowest: None,
            };
            self.stall(SlowKind::Poll, sample, Instant::now());
        }
    }

    pub fn batches(&self) -> u64 {
        self.batches.get()
    }

    /// Excludes time between batches and task polls.
    pub fn busy(&self) -> Duration {
        self.busy.get()
    }

    pub fn worst_batch(&self) -> Duration {
        self.worst_batch.get()
    }

    pub fn worst_apply(&self) -> Duration {
        self.worst_apply.get()
    }

    pub fn worst_poll(&self) -> Duration {
        self.worst_poll.get()
    }

    pub fn reset_worst(&self) {
        self.worst_batch.set(Duration::ZERO);
        self.worst_apply.set(Duration::ZERO);
        self.worst_poll.set(Duration::ZERO);
    }

    /// The newest stalls, at most [`STALLS_KEPT`], oldest first.
    pub fn stalls(&self) -> Vec<Stall> {
        self.stalls.borrow().iter().cloned().collect()
    }

    /// How many stalls there were, the ones no longer kept included.
    pub fn stall_count(&self) -> u64 {
        self.stall_count.get()
    }

    fn stall(&self, kind: SlowKind, sample: Stall, now: Instant) {
        self.warn(kind, &sample, now);
        self.stall_count.set(self.stall_count.get() + 1);
        let mut stalls = self.stalls.borrow_mut();
        if stalls.len() == STALLS_KEPT {
            stalls.pop_front();
        }
        stalls.push_back(sample);
    }

    /// The batch uses busy time. A separate warning reports slow calls by wall time.
    pub(crate) fn record_handler(&self, handler: &HandlerTime, elapsed: Elapsed, limit: Duration) {
        self.work
            .borrow_mut()
            .handler(self.batches.get(), handler, elapsed.busy);
        if elapsed.wall <= limit {
            return;
        }
        let sample = Stall {
            what: Arc::clone(&handler.name),
            took: elapsed.wall,
            limit,
            slowest: None,
        };
        let kind = SlowKind::Handler(Arc::clone(&handler.name));
        self.warn(kind, &sample, Instant::now());
    }

    fn warn(&self, kind: SlowKind, sample: &Stall, now: Instant) {
        match self.warnings.borrow_mut().entry(kind) {
            Entry::Vacant(slot) => {
                let mut warning = Warning {
                    last: now,
                    count: 1,
                    worst: sample.clone(),
                };
                warning.log(slot.key(), now);
                slot.insert(warning);
                if self.next_warning.get().is_none() {
                    self.next_warning.set(Some(now + WARNING_INTERVAL));
                }
            }
            Entry::Occupied(mut slot) => slot.get_mut().record(sample),
        }
    }

    fn flush_warnings(&self, now: Instant) {
        let mut next = None;
        self.warnings.borrow_mut().retain(|kind, warning| {
            if now.duration_since(warning.last) >= WARNING_INTERVAL {
                if warning.count == 0 {
                    return false;
                }
                warning.log(kind, now);
            }
            let due = warning.last + WARNING_INTERVAL;
            next = Some(next.map_or(due, |at: Instant| at.min(due)));
            true
        });
        self.next_warning.set(next);
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
