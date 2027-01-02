// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The test thread runs the core on a `LocalSet`. Keys are queued before the core runs
//! to quiet. [`Harness::settle`] also advances timers on the manual clock.

use std::cell::RefCell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use ned_base::{Clock, CpuPool, FrameId, ManualClock, PoolConfig, RealClock, ViewId};
use ned_core::AsyncCx;
use ned_core::cx::Cx;
use ned_core::event::EventKind;
use ned_core::registry::OwnerClass;
use ned_core::runtime::{PublishedViews, Stall, TaskScope};
use ned_display::{CorePhase, InputOrigin, MetricsTable, Snapshot, TextSource, UiMsg};
use ned_lua::unit::{self, UnitOptions, UserSchemes};
use parking_lot::Mutex;
use tokio::runtime::Runtime;
use tokio::task::LocalSet;

use super::fakes::FakeUi;
use super::fixtures::Fixture;
use super::isolation::Isolation;
use super::keys::{self, Typed};
use super::screen;
use super::settle::{self, Timeout};
use crate::assemble::{self, AssemblyConfig, ServiceOverrides};
use crate::runtime;

/// `NED_TEST_SETTLE_SECS` raises wall-clock limits for slow machines.
const SETTLE_LIMIT: Duration = Duration::from_secs(20);

const CALL_LIMIT: Duration = Duration::from_secs(10);

const AREA_KEYS: &str = include_str!("../../../../tests/support/area-keys.lua");

pub(super) fn settle_limit() -> Duration {
    raised(
        SETTLE_LIMIT,
        std::env::var("NED_TEST_SETTLE_SECS").ok().as_deref(),
    )
}

pub(super) fn call_limit() -> Duration {
    raised(CALL_LIMIT, std::env::var("NED_TEST_SETTLE_SECS").ok().as_deref())
}

fn raised(limit: Duration, secs: Option<&str>) -> Duration {
    secs.and_then(|secs| secs.parse().ok())
        .map_or(limit, Duration::from_secs)
}

/// Short waits may be expected to expire. Only extend the timeouts that guard against hangs.
pub(super) fn wait_limit(limit: Duration, settle: Duration) -> Duration {
    if limit < SETTLE_LIMIT {
        limit
    } else {
        limit.max(settle)
    }
}

/// One step preparing a fixture can queue behind other tests' I/O.
pub(super) const FIXTURE_STEP: Duration = Duration::from_secs(60);

pub const CELL: (u16, u16) = (8, 20);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ClockMode {
    #[default]
    Manual,
    Real,
}

#[derive(Clone, Debug)]
pub struct HarnessOpts {
    pub cols: u16,
    /// Rows of the frame (the echo area included).
    pub rows: u16,
    pub clock: ClockMode,
    /// Files of the project fixture: relative path and contents.
    pub files: Vec<(String, String)>,
    pub services: ServiceOverrides,
    /// Benches use the machine budget instead of the default two permits.
    pub cpu: Option<PoolConfig>,
    /// Use the runner's private home to show `~/…` paths. PNG scenes need an empty home.
    pub fixture_in_home: bool,
    /// Use the scheme `tests/support/area-keys.lua` until the test chooses one.
    pub area_keys: bool,
}

impl Default for HarnessOpts {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            clock: ClockMode::Manual,
            files: Vec::new(),
            services: ServiceOverrides::default(),
            cpu: None,
            fixture_in_home: true,
            area_keys: true,
        }
    }
}

/// The scheme is no file of the user's, so forget its source once it is in force.
fn use_area_keys(core: &AsyncCx) {
    const NAME: &str = "harness";
    let mut schemes = UserSchemes::default();
    schemes.insert(format!("{NAME}.lua"), Arc::from(AREA_KEYS));
    let _ = core.update(|cx| cx.editor().ext.insert(schemes));
    let opts = UnitOptions {
        class: OwnerClass::Scheme,
        ..UnitOptions::startup()
    };
    let report = unit::run_source(
        core,
        &unit::scheme_unit(NAME),
        unit::scheme_source(NAME).as_bytes(),
        &opts,
    );
    assert!(report.ok(), "{}", report.lines().join("\n"));
    let _ = core.update(|cx| cx.editor().ext.insert(UserSchemes::default()));
}

#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    #[error("cannot set up the harness: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Assemble(#[from] assemble::AssembleError),
}

pub struct Harness {
    pub(super) spawned: Vec<super::ext::proc::Spawned>,
    pub(super) typing: super::ext::term::Typing,
    local: LocalSet,
    core: AsyncCx,
    ui: FakeUi,
    published: PublishedViews,
    clock: Option<ManualClock>,
    cpu: CpuPool,
    rt: Runtime,
    services: Runtime,
    fixture: Fixture,
    isolation: Isolation,
    pub(super) settle_limit: Duration,
}

impl std::fmt::Debug for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Harness")
            .field("dirs", self.isolation.dirs())
            .field("fixture", &self.fixture)
            .finish_non_exhaustive()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // Most tests never run editor.exit. Keep the service alive through the
        // jobs' kill policies, even when an assertion unwinds the test.
        let jobs = &self.core.services().jobs;
        if !jobs.is_drained() {
            jobs.kill_all();
            self.services.block_on(runtime::jobs_ended(jobs, call_limit()));
        }
    }
}

impl Harness {
    /// Starts in `scratch` in the project fixture, without startup hooks.
    pub fn new(opts: HarnessOpts) -> Result<Harness, HarnessError> {
        assemble::init_process();
        let mut isolation = Isolation::new()?;
        let fixtures = isolation.fixture_root(opts.fixture_in_home);
        let fixture = Fixture::new(&fixtures, &opts.files)?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let services = runtime::services_runtime_with(2)?;
        let cpu = CpuPool::new(opts.cpu.unwrap_or_else(PoolConfig::small));
        let (clock, manual): (Arc<dyn Clock>, _) = match opts.clock {
            ClockMode::Manual => {
                let manual = ManualClock::new();
                (Arc::new(manual.clone()), Some(manual))
            }
            ClockMode::Real => (Arc::new(RealClock), None),
        };
        let wakes = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&wakes);
        let metrics = MetricsTable::fixed(CELL.0, CELL.1, 15);
        let size_px = (
            u32::from(opts.cols) * u32::from(CELL.0),
            u32::from(opts.rows) * u32::from(CELL.1),
        );
        let config = AssemblyConfig {
            clock,
            services_rt: services.handle().clone(),
            cpu: cpu.clone(),
            dirs: isolation.dirs().clone(),
            cwd: fixture.dir().to_path_buf(),
            size_px,
            scale: 1.0,
            metrics,
            wake_ui: Arc::new(move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
            services: opts.services,
        };
        let (core_parts, ui_parts) = assemble::parts(config);
        isolation.isolate_children(&core_parts.services.env);
        // Tests invoke POSIX tools by name. On Windows, use Git for Windows when available.
        for (name, value) in ned_platform::test_tools::harness_posix_env() {
            core_parts.services.env.set_user_var(name, Some(value));
        }
        let local = LocalSet::new();
        let core_loop = local.block_on(&rt, async { assemble::build_core(core_parts) })?;
        let core = core_loop.core().clone();
        if opts.area_keys {
            use_area_keys(&core);
        }
        // The harness skips normal startup, so enter the running phase immediately.
        let _ = core.update(|cx| {
            cx.editor().set_phase(CorePhase::Running);
            // Stop root searches at both boundaries so fixtures cannot inherit the build tree's project.
            // The runner's home can put a fixture outside the private root.
            cx.editor().projects.insert(fixtures, None);
            cx.editor().projects.insert(isolation.root().to_path_buf(), None);
        });
        let published = core_loop.published();
        local.spawn_local(core_loop.run());
        let mut harness = Harness {
            spawned: Vec::new(),
            typing: Default::default(),
            local,
            core,
            ui: FakeUi::new(ui_parts, wakes),
            published,
            clock: manual,
            cpu,
            rt,
            services,
            fixture,
            isolation,
            settle_limit: settle_limit(),
        };
        harness.start_ui(size_px);
        harness.settle();
        Ok(harness)
    }

    /// Fires the startup hooks omitted by [`Harness::new`], giving them the fixture setup deadline.
    pub fn startup_done(&mut self) {
        self.core
            .update(|cx| cx.emit(EventKind::StartupDone, None, Vec::new()))
            .unwrap_or_else(|e| panic!("{e}"));
        self.quiet_within(FIXTURE_STEP);
    }

    /// The initial resize wakes the core to publish its first frame.
    fn start_ui(&mut self, size_px: (u32, u32)) {
        let frame = self.core.read(|r| r.editor().focused_frame()).ok().flatten();
        if let Some(frame) = frame {
            self.ui.send(UiMsg::Resize {
                frame,
                size_px,
                scale: 1.0,
            });
        }
    }

    pub fn keys(&mut self, spec: &str) -> &mut Self {
        self.send_keys(spec, InputOrigin::Interactive)
    }

    /// A replaying holder of the input gate never expires.
    pub fn replay(&mut self, spec: &str) -> &mut Self {
        self.send_keys(spec, InputOrigin::Replay)
    }

    fn send_keys(&mut self, spec: &str, origin: InputOrigin) -> &mut Self {
        let presses = keys::presses(spec).unwrap_or_else(|e| panic!("bad key description `{spec}`: {e}"));
        for key in presses {
            self.ui.key(key, origin);
        }
        self.quiet()
    }

    pub fn type_text(&mut self, text: &str) -> &mut Self {
        self.queue_text(text);
        self.quiet()
    }

    fn queue_text(&mut self, text: &str) {
        for typed in keys::typing(text) {
            match typed {
                Typed::Key(key) => self.ui.key(key, InputOrigin::Interactive),
                Typed::Text(text) => self.ui.text(&text, TextSource::Ime),
            }
        }
    }

    /// The pair counts wheel notches when discrete, otherwise cells of touchpad travel.
    pub fn wheel(&mut self, cells: (f32, f32), discrete: bool) -> &mut Self {
        let focused = self
            .core
            .read(|r| {
                let ed = r.editor();
                let frame = ed.focused_frame()?;
                Some((frame, ed.focused_view(frame)?))
            })
            .ok()
            .flatten();
        if let Some((frame, view)) = focused {
            return self.wheel_at(frame, view, cells, discrete);
        }
        self.quiet()
    }

    /// Scrolls the window under the pointer without giving it the keyboard focus.
    pub(super) fn wheel_at(
        &mut self,
        frame: FrameId,
        view: ViewId,
        cells: (f32, f32),
        discrete: bool,
    ) -> &mut Self {
        self.ui.wheel(frame, view, cells, discrete);
        self.quiet()
    }

    pub fn send(&mut self, msg: UiMsg) -> &mut Self {
        self.ui.send(msg);
        self.quiet()
    }

    /// Queue input ahead of the next batch of keys without giving the core a turn.
    pub fn queue(&mut self, msg: UiMsg) -> &mut Self {
        self.ui.send(msg);
        self
    }

    pub fn hold_snapshots(&mut self, holding: bool) -> &mut Self {
        self.ui.hold(holding);
        self.quiet()
    }

    pub fn interrupt(&mut self) -> &mut Self {
        self.keys(&self.core().interrupt_key().to_string())
    }

    /// Flush the watch hub first to include changes the OS still holds back (50 ms on FSEvents).
    /// Advance to sleepers up to [`settle::MAX_ADVANCE`], skipping recurring watch polls.
    pub fn settle(&mut self) -> &mut Self {
        self.core.services().watch.flush();
        self.local
            .block_on(
                &self.rt,
                settle::settled(
                    &self.core,
                    &mut self.ui,
                    &self.cpu,
                    self.clock.as_ref(),
                    self.settle_limit,
                ),
            )
            .unwrap_or_else(|e| panic!("{e}"));
        self
    }

    /// A zero limit checks the current screen once without settling.
    pub fn wait_settled(&mut self, mut ready: impl FnMut(&Self) -> bool, limit: Duration) -> bool {
        super::ext::poll_until(limit, Duration::from_millis(5), |left| {
            (limit.is_zero() || self.settle_within(left).is_ok()) && ready(self)
        })
    }

    pub(crate) fn settle_within(&mut self, limit: Duration) -> Result<(), Timeout> {
        let Self {
            local,
            core,
            ui,
            clock,
            cpu,
            rt,
            settle_limit,
            ..
        } = self;
        let started = std::time::Instant::now();
        core.services().watch.flush();
        local.block_on(rt, async {
            tokio::time::timeout(
                limit.saturating_sub(started.elapsed()),
                settle::settled(core, ui, cpu, clock.as_ref(), *settle_limit),
            )
            .await
            .map_err(|_| settle::timeout(core, limit, "waiting for the editor".into()))?
        })
    }

    /// Panics with the real clock.
    pub fn advance(&mut self, d: Duration) -> &mut Self {
        let Some(clock) = &self.clock else {
            panic!("advance needs ClockMode::Manual");
        };
        clock.advance(d);
        self.quiet()
    }

    /// A zero limit checks `p` once without running the core.
    pub fn wait_for(&mut self, p: impl Fn(&Harness) -> bool, limit: Duration) -> Result<(), Timeout> {
        let limit = wait_limit(limit, self.settle_limit);
        let started = std::time::Instant::now();
        loop {
            if !limit.is_zero() {
                self.try_quiet(limit.saturating_sub(started.elapsed()).min(self.settle_limit))?;
            }
            if p(self) && (limit.is_zero() || started.elapsed() <= limit) {
                return Ok(());
            }
            if started.elapsed() >= limit {
                return Err(settle::timeout(
                    &self.core,
                    limit,
                    "waiting for a condition".into(),
                ));
            }
            // The sleep is created inside the runtime: tokio timers need its context.
            self.local.block_on(&self.rt, async {
                tokio::time::sleep(Duration::from_millis(2).min(limit.saturating_sub(started.elapsed())))
                    .await;
            });
        }
    }

    pub fn update<R>(&mut self, f: impl FnOnce(&mut Cx<'_>) -> R) -> R {
        let core = &self.core;
        let result = self
            .local
            .block_on(&self.rt, async move { core.update(f) })
            .unwrap_or_else(|e| panic!("{e}"));
        self.quiet();
        result
    }

    /// Run outside any editor borrow on the core's `LocalSet`. `None` means the core went quiet
    /// while the task was still waiting, for example on the manual clock.
    pub fn run<T, F>(&mut self, name: &str, start: impl FnOnce(AsyncCx) -> F) -> Option<T>
    where
        T: 'static,
        F: Future<Output = T> + 'static,
    {
        let output = Rc::new(RefCell::new(None));
        let slot = Rc::clone(&output);
        let task = start(self.core.clone());
        let core = &self.core;
        self.local.block_on(&self.rt, async move {
            core.spawn(TaskScope::Detached, name, async move {
                *slot.borrow_mut() = Some(task.await);
            });
        });
        self.quiet();
        output.take()
    }

    fn quiet(&mut self) -> &mut Self {
        self.quiet_within(self.settle_limit)
    }

    fn quiet_within(&mut self, limit: Duration) -> &mut Self {
        self.try_quiet(limit).unwrap_or_else(|e| panic!("{e}"));
        self
    }

    fn try_quiet(&mut self, limit: Duration) -> Result<(), Timeout> {
        let real_time = self.clock.is_none();
        let Self {
            local,
            core,
            ui,
            cpu,
            rt,
            ..
        } = self;
        local.block_on(rt, settle::quiet(core, ui, cpu, real_time, limit))
    }

    pub(crate) fn finish_exit(&mut self) -> Result<(), String> {
        let asked = self
            .core
            .read(|r| {
                r.editor()
                    .ext
                    .get::<crate::server::Ending>()
                    .is_some_and(|e| e.asked)
            })
            .map_err(|e| e.to_string())?;
        if !asked {
            return Err("editor.exit did not finish".into());
        }
        self.core
            .update(ned_core::server::decide_end)
            .map_err(|e| e.to_string())?;
        self.local.block_on(&self.rt, runtime::exit_sequence(&self.core));
        Ok(())
    }

    pub fn screen(&self) -> String {
        self.ui.screen()
    }

    pub(super) fn frame_screen(&self, id: FrameId) -> Option<String> {
        let snapshot = self.snapshot();
        let frame = snapshot.frames.iter().find(|frame| frame.id == id)?;
        Some(screen::frame_text(snapshot, frame, &self.ui.terminal_rows()))
    }

    pub fn snapshot(&self) -> &Arc<Snapshot> {
        self.ui.shown()
    }

    /// The UI takes the newest snapshot, so one published before it looked can go unseen.
    pub fn shown_to_tasks(&self) -> Arc<Mutex<Arc<Snapshot>>> {
        self.ui.shown_to_tasks()
    }

    pub fn interrupt_keys(&self) -> Arc<ned_display::InterruptKeys> {
        self.ui.parts().snapshots.interrupt_keys()
    }

    /// Include the current line first.
    pub fn record_cursor(&mut self) -> &mut Self {
        self.ui.record_cursor();
        self
    }

    /// Stops recording.
    pub fn cursor_lines(&mut self) -> Vec<String> {
        self.ui.take_cursor_lines()
    }

    /// Include the current screen first.
    pub fn record_screens(&mut self) -> &mut Self {
        self.ui.record_screens();
        self
    }

    /// Measures input through the first recorded frame containing the edit, including
    /// time blocked in dispatch or waiting for the core to make progress.
    pub(super) fn edit_latency(&mut self, typed: &str, visible: &str) -> Option<Duration> {
        let start = std::time::Instant::now();
        self.queue_text(typed);
        let clock = self.clock.as_ref()?;
        let began = clock.now();
        loop {
            let painted = |ui: &FakeUi| ui.first_frame(start, visible).is_some();
            let left = self.settle_limit.checked_sub(start.elapsed())?;
            let run = settle::quiet_until(&self.core, &mut self.ui, &self.cpu, false, left, painted);
            self.local
                .block_on(&self.rt, run)
                .unwrap_or_else(|e| panic!("{e}"));
            if let Some(at) = self.ui.first_frame(start, visible) {
                return Some(at.duration_since(start));
            }
            let next = clock.next_deadline()?;
            if next.saturating_duration_since(began) > settle::MAX_ADVANCE {
                return None;
            }
            clock.advance_to(next);
        }
    }

    /// Stops recording.
    pub fn screens(&mut self) -> Vec<String> {
        self.ui.take_screens()
    }

    /// Include the current snapshot first.
    pub fn record_snapshots(&mut self) -> &mut Self {
        self.ui.record_snapshots();
        self
    }

    /// Stops recording.
    pub fn snapshots(&mut self) -> Vec<Arc<Snapshot>> {
        self.ui.take_snapshots()
    }

    /// Panics if the buffer does not exist.
    pub fn buffer(&self, name: &str) -> String {
        self.buffer_text(name)
            .unwrap_or_else(|| panic!("no buffer named `{name}`"))
    }

    pub(super) fn buffer_text(&self, name: &str) -> Option<String> {
        self.core
            .read(|r| {
                let ed = r.editor();
                ed.buffers
                    .by_name(name)
                    .and_then(|b| ed.buffers.get(b))
                    .map(|b| b.text().slice(0..b.text().len()).to_string())
            })
            .ok()
            .flatten()
    }

    /// Excludes the prompt line. A pending prefix or key hint can appear here instead of a message.
    pub fn echo(&self) -> Option<String> {
        self.core
            .read(|r| {
                let ed = r.editor();
                let frame = ed.focused_frame()?;
                ed.frames.get(frame)?.echo.shown().map(|text| text.into_owned())
            })
            .ok()
            .flatten()
    }

    pub fn publishes(&self) -> u64 {
        self.core.services().publisher.published()
    }

    pub fn wakeups(&self) -> u64 {
        self.core.stats().wakeups()
    }

    pub fn stalls(&self) -> Vec<Stall> {
        self.core.stalls().stalls()
    }

    /// `NED_BLESS=1` overwrites the golden.
    pub fn assert_screen(&self, golden: &str) {
        let path = golden_dir().join(format!("{golden}.txt"));
        screen::check_golden(&path, &self.screen()).unwrap_or_else(|e| panic!("{e}"));
    }

    pub fn core(&self) -> &AsyncCx {
        &self.core
    }

    pub fn fixture(&self) -> &Fixture {
        &self.fixture
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.fixture.path(relative)
    }

    pub fn published(&self) -> &PublishedViews {
        &self.published
    }

    pub fn isolation(&self) -> &Isolation {
        &self.isolation
    }

    /// Let service timers progress at wall-clock speed while the test thread waits.
    pub(super) async fn with_running_clock<T>(&self, task: impl Future<Output = T>) -> T {
        let Some(clock) = &self.clock else {
            return task.await;
        };
        let start = std::time::Instant::now();
        let began = clock.now();
        let mut task = std::pin::pin!(task);
        loop {
            if let Ok(value) = tokio::time::timeout(Duration::from_millis(10), task.as_mut()).await {
                return value;
            }
            clock.advance_to(began + start.elapsed());
        }
    }

    pub fn services_runtime(&self) -> &Runtime {
        &self.services
    }
}

fn golden_dir() -> PathBuf {
    workspace().join("tests/golden/screen")
}

pub(crate) fn workspace() -> PathBuf {
    let Some(root) = ned_platform::path::checkout_root() else {
        return PathBuf::new();
    };
    std::env::var_os("CARGO_MANIFEST_DIR").map_or_else(
        || root.to_path_buf(),
        |manifest| workspace_root(Path::new(&manifest)),
    )
}

fn workspace_root(manifest: &Path) -> PathBuf {
    manifest
        .ancestors()
        .find(|dir| dir.join("crates").is_dir() && dir.join("Cargo.toml").is_file())
        .map_or_else(|| manifest.to_path_buf(), Path::to_path_buf)
}
