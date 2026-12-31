// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The test thread acts as the UI for the same core thread `ned-editor` starts.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ned_app::assemble::{self, AssemblyConfig, ServiceContext, ServiceOverrides, UiParts};
use ned_app::headless::isolation;
use ned_app::headless::keys::{self, Typed};
use ned_app::runtime::{self, CoreFailure, CoreHooks, CoreInit, StartupPlan, StartupReport};
use ned_base::{CpuPool, InputSeq, PoolConfig, RealClock};
use ned_core::runtime::CoreSender;
use ned_display::{
    DisplayEvent, InputEvent, InputOrigin, KeyboardOpts, LifecycleEvent, MetricsTable, Rgba, Snapshot,
    TextSource, UiMsg, ViewContent, ViewSnap, chord_of,
};
use ned_platform::dirs::Dirs;
use ned_platform::proc;
use ned_platform::watch::WatchHub;
use ned_proc::Jobs;
use ned_store::{StoreConfig, StoreService};

use super::Private;

pub const WAIT: Duration = Duration::from_secs(20);

pub fn confirm_exit() -> &'static str {
    static PROMPT: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| format!("Really exit {}? (y or n)", ned_platform::PRODUCT_NAME));
    &PROMPT
}

/// The frame: 120 × 40 cells of 8 × 20 px.
const SIZE: (u32, u32) = (960, 800);

pub struct Spawned {
    pub ui: UiParts,
    /// Woken once per published snapshot.
    pub woken: mpsc::Receiver<()>,
    pub core: JoinHandle<()>,
    pub lane: CoreSender,
    jobs: Jobs,
    pub services: tokio::runtime::Runtime,
}

impl Spawned {
    /// The first signal leaves the test process running. Repeating it ends the process.
    pub fn exit_on_termination(&self) {
        runtime::exit_on_termination(
            self.services.handle(),
            self.lane.clone(),
            Arc::clone(&self.ui.interrupt),
        )
        .expect("the termination signals are taken");
    }
}

pub fn real_services() -> ServiceOverrides {
    ServiceOverrides {
        jobs: Some(Arc::new(|cx: &ServiceContext<'_>| {
            Jobs::start(cx.rt.clone(), Arc::clone(cx.env)).expect("the job service starts")
        })),
        inspector: Some(Arc::new(|_: &ServiceContext<'_>| proc::inspector())),
        watch: Some(Arc::new(|cx: &ServiceContext<'_>| {
            WatchHub::start(Arc::clone(cx.clock)).expect("the watch hub starts")
        })),
        store: Some(Arc::new(|cx: &ServiceContext<'_>| {
            StoreService::open(StoreConfig {
                dir: cx.dirs.state().to_path_buf(),
                cpu: cx.cpu.clone(),
                clock: Arc::clone(cx.clock),
                rt: cx.rt.clone(),
            })
        })),
        ..ServiceOverrides::default()
    }
}

/// Uses inert services.
pub fn spawn(private: &Private, plan: StartupPlan, hooks: CoreHooks) -> Spawned {
    spawn_on(private, plan, hooks, ServiceOverrides::default())
}

pub fn spawn_on(
    private: &Private,
    plan: StartupPlan,
    hooks: CoreHooks,
    overrides: ServiceOverrides,
) -> Spawned {
    let (core_parts, ui, woken, services) = parts(private, overrides);
    let lane = core_parts.services.core.clone();
    let jobs = core_parts.services.jobs.clone();
    let core = runtime::spawn_core(CoreInit {
        parts: core_parts,
        startup: plan,
        hooks,
    })
    .expect("the core thread starts");
    Spawned {
        ui,
        woken,
        core,
        lane,
        jobs,
        services,
    }
}

pub fn parts(
    private: &Private,
    overrides: ServiceOverrides,
) -> (
    assemble::CoreParts,
    UiParts,
    mpsc::Receiver<()>,
    tokio::runtime::Runtime,
) {
    assemble::init_process();
    let services = runtime::services_runtime().expect("the services runtime starts");
    let (woke, woken) = mpsc::channel();
    let (core_parts, ui) = assemble::parts(AssemblyConfig {
        clock: Arc::new(RealClock),
        services_rt: services.handle().clone(),
        cpu: CpuPool::new(PoolConfig::for_machine()),
        dirs: Dirs::under(private.root(), private.app()).expect("private directories"),
        cwd: private.project(),
        size_px: SIZE,
        scale: 1.0,
        metrics: MetricsTable::default(),
        wake_ui: Arc::new(move || {
            let _ = woke.send(());
        }),
        services: overrides,
    });
    // Its terminals, git and compilers run with the private home under a plain `cargo test` too.
    isolation::isolate_children_in(private.root(), &core_parts.services.env);
    (core_parts, ui, woken, services)
}

pub struct CoreUi {
    ui: UiParts,
    woken: mpsc::Receiver<()>,
    shown: Arc<Snapshot>,
    next_seq: u64,
    core: Option<JoinHandle<()>>,
    exited: mpsc::Receiver<Result<(), CoreFailure>>,
    ended: Option<Result<(), CoreFailure>>,
    lane: CoreSender,
    jobs: Jobs,
    services: tokio::runtime::Runtime,
}

impl CoreUi {
    /// `started` runs on the core thread at `startup.done`. Returns without waiting for the resize.
    pub fn start(
        private: &Private,
        plan: StartupPlan,
        started: Box<dyn FnOnce(&StartupReport) + Send>,
    ) -> CoreUi {
        Self::start_on(private, plan, started, ServiceOverrides::default())
    }

    pub fn start_on(
        private: &Private,
        plan: StartupPlan,
        started: Box<dyn FnOnce(&StartupReport) + Send>,
        overrides: ServiceOverrides,
    ) -> CoreUi {
        private.ends_with_its_windows().expect("settings.toml is written");
        let (exited_tx, exited) = mpsc::channel();
        let hooks = CoreHooks {
            early: Box::new(|_| {}),
            started,
            exited: Box::new(move |ended| {
                let _ = exited_tx.send(ended);
            }),
        };
        let spawned = spawn_on(private, plan, hooks, overrides);
        let mut core_ui = CoreUi {
            ui: spawned.ui,
            woken: spawned.woken,
            shown: Arc::new(Snapshot::default()),
            next_seq: 1,
            core: Some(spawned.core),
            exited,
            ended: None,
            lane: spawned.lane,
            jobs: spawned.jobs,
            services: spawned.services,
        };
        let frame = core_ui
            .wait_for("the first frame", |s| !s.frames.is_empty())
            .frames[0]
            .id;
        core_ui.ui.input.send(UiMsg::Resize {
            frame,
            size_px: SIZE,
            scale: 1.0,
        });
        core_ui
    }

    /// Returns the last press's sequence number. Interrupt keys call `on_quit_key` before dispatch.
    pub fn keys(&mut self, spec: &str) -> InputSeq {
        let presses = keys::presses(spec).expect("a valid key description");
        let mut last = InputSeq(0);
        for key in presses {
            last = self.send(Typed::Key(key));
        }
        last
    }

    pub fn type_text(&mut self, text: &str) -> InputSeq {
        let mut last = InputSeq(0);
        for typed in keys::typing(text) {
            last = self.send(typed);
        }
        last
    }

    fn send(&mut self, typed: Typed) -> InputSeq {
        let seq = InputSeq(self.next_seq);
        self.next_seq += 1;
        let event = match typed {
            Typed::Key(key) => {
                let chord = chord_of(&key, &KeyboardOpts::default()).expect("the key has a chord");
                let quit = chord.interrupts(&self.interrupt_keys());
                InputEvent::Key {
                    seq,
                    interrupt: if quit {
                        self.ui.interrupt.on_quit_key()
                    } else {
                        None
                    },
                    key,
                    chord,
                    bypassed: false,
                    origin: InputOrigin::Interactive,
                }
            }
            Typed::Text(text) => InputEvent::Text {
                seq,
                text: text.into_boxed_str(),
                source: TextSource::Ime,
            },
        };
        self.ui.input.send(UiMsg::Input(event));
        seq
    }

    pub fn exit_on_termination(&self) {
        runtime::exit_on_termination(
            self.services.handle(),
            self.lane.clone(),
            Arc::clone(&self.ui.interrupt),
        )
        .expect("the termination signals are taken");
    }

    /// The rescue index survives shutdown and updates even on batches without a snapshot.
    pub fn rescued(&self, name: &str) -> Option<String> {
        self.ui
            .rescue
            .load()
            .by_name(name)
            .map(|b| b.text.slice(0..b.text.len()).to_string())
    }

    pub fn close(&mut self) {
        let snapshot = self.wait(|s| !s.frames.is_empty());
        let frame = &snapshot.frames[0];
        self.ui
            .input
            .send(UiMsg::Lifecycle(LifecycleEvent::CloseRequested {
                frame: frame.id,
                attachment: frame.window.attachment,
            }));
    }

    pub fn lifecycle(&mut self, event: LifecycleEvent) {
        self.wait(|s| !s.frames.is_empty());
        self.ui.input.send(UiMsg::Lifecycle(event));
    }

    pub fn lifecycle_windowless(&mut self, event: LifecycleEvent) {
        self.wait(|s| s.windowless);
        self.ui.input.send(UiMsg::Lifecycle(event));
    }

    pub fn display(&mut self, event: DisplayEvent) {
        self.wait(|s| !s.frames.is_empty());
        self.ui.input.send(UiMsg::Display(event));
    }

    /// Simulate X11 `DestroyNotify`. The window is already gone when the core gets the event.
    pub fn lose_window(&mut self) {
        let snapshot = self.wait(|s| !s.frames.is_empty());
        let frame = &snapshot.frames[0];
        self.ui.input.send(UiMsg::Lifecycle(LifecycleEvent::WindowLost {
            frame: frame.id,
            attachment: frame.window.attachment,
        }));
    }

    fn take_pending(&mut self) {
        if self.ui.snapshots.pending() {
            self.shown = self.ui.snapshots.take();
            for pending in &self.shown.on_present {
                pending.shown(Instant::now());
            }
            if let Some((_, id)) = self.shown.unseen_question {
                self.ui.input.send(UiMsg::QuestionShown(id));
            }
        }
    }

    #[track_caller]
    pub fn wait(&mut self, done: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
        self.wait_for("a matching snapshot", done)
    }

    #[track_caller]
    pub fn wait_for(&mut self, what: &str, done: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
        let deadline = Instant::now() + WAIT;
        loop {
            self.take_pending();
            if done(&self.shown) {
                return Arc::clone(&self.shown);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "waited {} s for {what}, last input {:?}, echo {:?}, core finished: {}",
                WAIT.as_secs(),
                self.shown.input_seq,
                echo_text(&self.shown),
                self.core.as_ref().is_some_and(JoinHandle::is_finished),
            );
            if let Err(mpsc::RecvTimeoutError::Disconnected) =
                self.woken.recv_timeout(left.min(Duration::from_millis(50)))
            {
                // The last snapshot may still be pending after disconnect.
                self.take_pending();
                if done(&self.shown) {
                    return Arc::clone(&self.shown);
                }
                if self.ended.is_none() {
                    self.ended = self.exited.try_recv().ok();
                }
                panic!(
                    "the core stopped waking the UI before {what}: it ended {:?}, echo {:?}",
                    self.ended,
                    echo_text(&self.shown)
                );
            }
        }
    }

    #[track_caller]
    pub fn wait_text(&mut self, seq: InputSeq, name: &str, done: impl Fn(&str) -> bool) {
        self.wait_for(&format!("text in {name:?} after {seq:?}"), |s| {
            s.input_seq >= seq && buffer_text(s, name).is_some_and(|text| done(&text))
        });
    }

    #[track_caller]
    pub fn wait_echo(&mut self, seq: InputSeq, text: &str) {
        self.wait_for(&format!("echo {text:?} after {seq:?}"), |s| {
            s.input_seq >= seq && echo_text(s).contains(text)
        });
    }

    /// A terminal buffer can appear before the job service reports a failed launch.
    #[track_caller]
    pub fn wait_terminal(&mut self, seq: InputSeq, name: &str) {
        let jobs = self.jobs.clone();
        self.wait_for(&format!("a running process in {name:?} after {seq:?}"), |s| {
            let Some(buffer) = s.buffers.by_name(name) else {
                return false;
            };
            s.input_seq >= seq
                && jobs.list().iter().any(|job| {
                    job.pty && job.owner == ned_proc::Owner::Buffer(buffer.id) && job.pid.is_some()
                })
        });
    }

    pub fn interrupt_keys(&self) -> Arc<ned_display::InterruptKeys> {
        self.ui.snapshots.interrupt_keys()
    }

    pub fn interrupt(&self) -> &ned_base::InterruptState {
        &self.ui.interrupt
    }

    /// Whether the core thread ends within `limit`; how it ended is kept for [`CoreUi::finish`].
    pub fn exits_within(&mut self, limit: Duration) -> bool {
        if self.ended.is_none() {
            self.ended = self.exited.recv_timeout(limit).ok();
        }
        self.ended.is_some()
    }

    pub fn quit(mut self) {
        self.lifecycle(LifecycleEvent::QuitRequested {
            source: ned_display::QuitSource::Menu,
        });
        self.wait(|s| echo_text(s).contains(confirm_exit()));
        self.keys("y");
        self.finish();
    }

    pub fn finish(mut self) {
        assert!(self.exits_within(WAIT), "the exit sequence ends");
        if let Some(Err(failure)) = &self.ended {
            panic!("the core thread failed: {failure}");
        }
        if let Some(core) = self.core.take() {
            core.join().expect("the core thread ends cleanly");
        }
    }
}

pub fn buffer_text(s: &Snapshot, name: &str) -> Option<String> {
    s.buffers
        .by_name(name)
        .map(|b| b.text.slice(0..b.text.len()).to_string())
}

fn selected(s: &Snapshot) -> Option<&ViewSnap> {
    s.frames.first()?.views.iter().find(|v| v.selected).map(|v| &**v)
}

pub fn shown_buffer(s: &Snapshot) -> Option<String> {
    let ViewContent::Text(text) = &selected(s)?.content else {
        return None;
    };
    s.buffers.get(text.buffer).map(|b| b.name.to_string())
}

/// The rows of the selected window: their text and, per byte of it, the colour drawing it.
pub(crate) fn rows(s: &Snapshot) -> Vec<(String, Vec<Option<Rgba>>)> {
    view_rows(s, true)
}

pub(crate) fn view_rows(s: &Snapshot, selected: bool) -> Vec<(String, Vec<Option<Rgba>>)> {
    let Some(view) = s
        .frames
        .first()
        .and_then(|f| f.views.iter().find(|v| v.selected == selected))
    else {
        return Vec::new();
    };
    let ViewContent::Text(text) = &view.content else {
        return Vec::new();
    };
    text.rows
        .iter()
        .map(|row| {
            let mut colours = vec![None; row.text.len()];
            for run in row.runs.iter() {
                let (from, to) = (run.text.0 as usize, run.text.1 as usize);
                let fg = s.styles.get(run.style).fg;
                for slot in colours.iter_mut().take(to.min(row.text.len())).skip(from) {
                    *slot = Some(fg);
                }
            }
            (row.text.to_string(), colours)
        })
        .collect()
}

pub fn echo_text(s: &Snapshot) -> String {
    let mut text = String::new();
    for frame in &s.frames {
        for row in &frame.echo.rows {
            text.push_str(&row.text);
            text.push('\n');
        }
        if let Some(prompt) = &frame.echo.prompt
            && let ViewContent::Text(view) = &prompt.content
        {
            for row in &view.rows {
                text.push_str(&row.text);
                text.push('\n');
            }
        }
    }
    text
}

pub fn wait_for_file(path: &Path, done: impl Fn(&str) -> bool) {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if fs::read_to_string(path).is_ok_and(|text| done(&text)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{} never satisfied the wait", path.display());
}
