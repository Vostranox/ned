// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Spans record on the thread that drops them. Each thread updates its own histogram
//! without locking after registration.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SpanId {
    /// One input event, from the core's receive to its dispatch result.
    InputDispatch,
    /// One command segment.
    Command,
    LuaCallback,
    EventDelivery,
    /// One service `Apply` closure or `BatchApply` applier call.
    ServiceApply,
    Redisplay,
    BuildView,
    Publish,
    UiApply,
    UiPrepare,
    /// The UI acquiring a frame's surface image, which waits while the display holds every image.
    UiAcquire,
    UiSubmit,
    UiPresent,
    TermExtract,
    ParseJob,
    Highlight,
    GateWait,
    CoreBatch,
    /// Zero-length mark for presentation probes. Count only successful presents, once per frame.
    UiPresented,
    /// Time from present to display, measured by platform presentation timestamps.
    UiScanout,
    /// From UI input to the first displayed frame showing its effect.
    KeyToScanout,
    /// A key with no frame timestamp carries over to the next frame. Record a zero-length mark.
    KeyCarried,
    /// Gap between consecutive presentation timestamps for the same window.
    UiShownGap,
}

impl SpanId {
    /// Keep declaration order so `ALL[id.index()]` gives `id`.
    pub const ALL: [SpanId; 23] = [
        SpanId::InputDispatch,
        SpanId::Command,
        SpanId::LuaCallback,
        SpanId::EventDelivery,
        SpanId::ServiceApply,
        SpanId::Redisplay,
        SpanId::BuildView,
        SpanId::Publish,
        SpanId::UiApply,
        SpanId::UiPrepare,
        SpanId::UiAcquire,
        SpanId::UiSubmit,
        SpanId::UiPresent,
        SpanId::TermExtract,
        SpanId::ParseJob,
        SpanId::Highlight,
        SpanId::GateWait,
        SpanId::CoreBatch,
        SpanId::UiPresented,
        SpanId::UiScanout,
        SpanId::KeyToScanout,
        SpanId::KeyCarried,
        SpanId::UiShownGap,
    ];

    const COUNT: usize = Self::ALL.len();

    pub const fn name(self) -> &'static str {
        match self {
            SpanId::InputDispatch => "input_dispatch",
            SpanId::Command => "command",
            SpanId::LuaCallback => "lua_callback",
            SpanId::EventDelivery => "event_delivery",
            SpanId::ServiceApply => "service_apply",
            SpanId::Redisplay => "redisplay",
            SpanId::BuildView => "build_view",
            SpanId::Publish => "publish",
            SpanId::UiApply => "ui_apply",
            SpanId::UiPrepare => "ui_prepare",
            SpanId::UiAcquire => "ui_acquire",
            SpanId::UiSubmit => "ui_submit",
            SpanId::UiPresent => "ui_present",
            SpanId::TermExtract => "term_extract",
            SpanId::ParseJob => "parse_job",
            SpanId::Highlight => "highlight",
            SpanId::GateWait => "gate_wait",
            SpanId::CoreBatch => "core_batch",
            SpanId::UiPresented => "ui_presented",
            SpanId::UiScanout => "ui_scanout",
            SpanId::KeyToScanout => "key_to_scanout",
            SpanId::KeyCarried => "key_carried",
            SpanId::UiShownGap => "ui_shown_gap",
        }
    }

    pub const fn budget(self) -> Option<Duration> {
        match self {
            // The p99 budget is 4 ms of core time per input event.
            SpanId::InputDispatch | SpanId::Command => Some(Duration::from_millis(4)),
            // The 50 ms budget matches the default traceback threshold (`perf.trace_ms`).
            SpanId::LuaCallback => Some(Duration::from_millis(50)),
            SpanId::ServiceApply => Some(Duration::from_millis(2)),
            SpanId::CoreBatch => Some(Duration::from_millis(16)),
            // The budgets match a cold `BuildView` and a full `UiApply` redraw.
            SpanId::BuildView => Some(Duration::from_micros(300)),
            SpanId::Publish => Some(Duration::from_micros(5)),
            SpanId::UiApply => Some(Duration::from_millis(1)),
            SpanId::UiSubmit => Some(Duration::from_micros(300)),
            SpanId::TermExtract => Some(Duration::from_micros(100)),
            SpanId::Highlight => Some(Duration::from_micros(300)),
            SpanId::EventDelivery
            | SpanId::Redisplay
            | SpanId::ParseJob
            | SpanId::GateWait
            | SpanId::UiPrepare
            | SpanId::UiAcquire
            | SpanId::UiPresent
            | SpanId::UiPresented
            | SpanId::UiScanout
            | SpanId::KeyToScanout
            | SpanId::KeyCarried
            | SpanId::UiShownGap => None,
        }
    }

    const fn index(self) -> usize {
        self as usize
    }
}

#[must_use = "a span measures until it is dropped"]
#[derive(Debug)]
pub struct Span {
    id: SpanId,
    start: Instant,
}

#[inline]
pub fn span(id: SpanId) -> Span {
    Span {
        id,
        start: Instant::now(),
    }
}

impl Span {
    pub fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        record(self.id, self.start.elapsed());
    }
}

pub fn record(id: SpanId, took: Duration) {
    // `try_with` fails only during thread teardown, when the measurement no longer matters.
    let _ = STATS.try_with(|stats| stats.spans[id.index()].record(id, took));
    if let Some(observer) = OBSERVERS[id.index()].get() {
        observer(took);
    }
}

pub type SpanObserver = Box<dyn Fn(Duration) + Send + Sync>;

static OBSERVERS: [OnceLock<SpanObserver>; SpanId::COUNT] = [const { OnceLock::new() }; SpanId::COUNT];

/// The first observer wins. It runs on the measuring thread after each recording.
pub fn observe(id: SpanId, observer: SpanObserver) -> bool {
    OBSERVERS[id.index()].set(observer).is_ok()
}

/// Log₂ buckets of nanoseconds: bucket `i` counts runs in `[2^i, 2^(i+1))` ns. Bucket 0 also counts 0 ns.
const BUCKETS: usize = 64;

#[derive(Debug)]
struct SpanStats {
    count: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
    over_budget: AtomicU64,
    buckets: [AtomicU64; BUCKETS],
}

impl SpanStats {
    fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            total_ns: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
            over_budget: AtomicU64::new(0),
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    fn record(&self, id: SpanId, took: Duration) {
        let ns = u64::try_from(took.as_nanos()).unwrap_or(u64::MAX);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.total_ns.fetch_add(ns, Ordering::Relaxed);
        self.max_ns.fetch_max(ns, Ordering::Relaxed);
        self.buckets[bucket_of(ns)].fetch_add(1, Ordering::Relaxed);
        if id.budget().is_some_and(|budget| took > budget) {
            self.over_budget.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn reset(&self) {
        for counter in [&self.count, &self.total_ns, &self.max_ns, &self.over_budget] {
            counter.store(0, Ordering::Relaxed);
        }
        for bucket in &self.buckets {
            bucket.store(0, Ordering::Relaxed);
        }
    }
}

fn bucket_of(ns: u64) -> usize {
    (u64::BITS - 1).saturating_sub(ns.max(1).leading_zeros()) as usize
}

#[derive(Debug)]
struct ThreadStats {
    spans: [SpanStats; SpanId::COUNT],
}

/// Retain counters after thread exit so reports include finished work.
/// This stays small because spans run on long-lived threads.
static THREADS: Mutex<Vec<Arc<ThreadStats>>> = Mutex::new(Vec::new());

thread_local! {
    static STATS: Arc<ThreadStats> = {
        let stats = Arc::new(ThreadStats { spans: std::array::from_fn(|_| SpanStats::new()) });
        THREADS.lock().push(Arc::clone(&stats));
        stats
    };
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanSummary {
    pub id: SpanId,
    pub count: u64,
    pub over_budget: u64,
    /// Both percentiles use the bucket's upper edge, capped at `max`.
    pub p50: Duration,
    pub p99: Duration,
    pub max: Duration,
    pub total: Duration,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PerfReport {
    pub spans: Vec<SpanSummary>,
}

pub fn report() -> PerfReport {
    let threads = THREADS.lock().clone();
    let spans = SpanId::ALL
        .into_iter()
        .filter_map(|id| summarize(id, threads.iter().map(|t| &t.spans[id.index()])))
        .collect();
    PerfReport { spans }
}

pub fn reset() {
    for thread in THREADS.lock().iter() {
        for stats in &thread.spans {
            stats.reset();
        }
    }
}

fn summarize<'a>(id: SpanId, stats: impl Iterator<Item = &'a SpanStats>) -> Option<SpanSummary> {
    let (mut count, mut over_budget, mut total, mut max) = (0, 0, 0u64, 0);
    let mut buckets = [0u64; BUCKETS];
    for s in stats {
        count += s.count.load(Ordering::Relaxed);
        over_budget += s.over_budget.load(Ordering::Relaxed);
        total = total.saturating_add(s.total_ns.load(Ordering::Relaxed));
        max = max.max(s.max_ns.load(Ordering::Relaxed));
        for (sum, bucket) in buckets.iter_mut().zip(&s.buckets) {
            *sum += bucket.load(Ordering::Relaxed);
        }
    }
    // A writer may have incremented count without reaching its bucket yet.
    let samples = buckets.iter().sum();
    (count > 0).then(|| SpanSummary {
        id,
        count,
        over_budget,
        p50: percentile(&buckets, samples, 50).min(Duration::from_nanos(max)),
        p99: percentile(&buckets, samples, 99).min(Duration::from_nanos(max)),
        max: Duration::from_nanos(max),
        total: Duration::from_nanos(total),
    })
}

fn percentile(buckets: &[u64; BUCKETS], count: u64, pct: u64) -> Duration {
    let rank = (count * pct).div_ceil(100).max(1);
    let mut seen = 0;
    for (i, n) in buckets.iter().enumerate() {
        seen += n;
        if seen >= rank {
            return Duration::from_nanos(1u64.checked_shl(i as u32 + 1).unwrap_or(u64::MAX));
        }
    }
    Duration::ZERO
}

/// Newest input's timestamps in [`monotonic_us`] units. Zero means "not reached".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageTimes {
    pub ui_recv: u64,
    pub core_start: u64,
    pub cmd_done: u64,
    pub built: u64,
    pub published: u64,
}

/// Microseconds since the process's first call; one clock for every thread.
pub fn monotonic_us() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = *EPOCH.get_or_init(Instant::now);
    u64::try_from(epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// The nearest-rank percentile of a benchmark's raw timings, or zero for an empty sample.
pub fn bench_percentile(times: &[Duration], pct: usize) -> Duration {
    let mut sorted = times.to_vec();
    sorted.sort();
    let rank = (sorted.len() * pct).div_ceil(100).max(1);
    sorted.get(rank - 1).copied().unwrap_or_default()
}

/// `limit` must match a limit name for `budget` in `tests/perf/budgets.d/`.
pub fn bench_report(budget: &str, limit: &str, value: f64, unit: &str) {
    println!("{}", bench_line(budget, limit, value, unit));
}

fn bench_line(budget: &str, limit: &str, value: f64, unit: &str) -> String {
    format!("NED-BENCH {budget} {limit} {value} {unit}")
}
