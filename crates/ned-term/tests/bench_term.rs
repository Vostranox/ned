// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Use the first UI wake after a key as the echo time. Sleep to stall the core without
//! adding busy-loop instructions to the benchmark.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread plays the UI: it blocks on the core's replies and its wakes, never on the core"
)]

mod common;

use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use ned_app::assemble::{self, AssemblyConfig, CoreParts, UiParts};
use ned_app::headless::ext;
use ned_app::headless::fixtures::Fixture;
use ned_app::headless::isolation::Isolation;
use ned_app::headless::{Harness, HarnessOpts};
use ned_app::runtime;
use ned_base::budget::bench_report;
use ned_base::{CpuPool, InputSeq, PoolConfig, RealClock, ViewId};
use ned_core::cx::Cx;
use ned_core::runtime::CoreSender;
use ned_core::term::TermWaker;
use ned_display::{
    InputEvent, InputOrigin, KeyInput, KeyboardOpts, LifecycleEvent, MetricsTable, QuitSource, RouteEpoch,
    Snapshot, TermRows, TermSource, TermState, UiMsg, chord_of,
};
use ned_term::manager::{self, Placement, TermKind, TermSpec};
use ned_term::pty_handler::reflow_bounded;
use ned_vt::{Backend, Compression, Effects, TermConfig, TermSize, TerminalBackend};
use parking_lot::FairMutex;
use tokio::runtime::Runtime;
use tokio::task::LocalSet;

/// The PTY actor's slice.
const SLICE: usize = 16 << 10;

const WAIT_LIMIT: Duration = Duration::from_secs(30);

/// Keep the input byte-for-byte identical across benchmark runs.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
}

fn log_lines(lines: usize) -> Vec<u8> {
    let mut rng = Lcg(0x5eed);
    let words = [
        "error",
        "warning",
        "compiling",
        "src/main.rs:12:5",
        "ok",
        "test",
        "fn",
        "=>",
        "0x7f3a",
    ];
    let mut out = Vec::with_capacity(lines * 90);
    for n in 0..lines {
        let coloured = rng.next() % 10 < 3;
        if coloured {
            out.extend_from_slice(format!("\x1b[{}m", 31 + rng.next() % 6).as_bytes());
        }
        let line = format!("{n:>7} ");
        let mut len = line.len();
        out.extend_from_slice(line.as_bytes());
        let target = 20 + usize::try_from(rng.next() % 140).expect("small");
        while len < target {
            let word = words[usize::try_from(rng.next()).expect("small") % words.len()];
            out.extend_from_slice(word.as_bytes());
            out.push(b' ');
            len += word.len() + 1;
        }
        if coloured {
            out.extend_from_slice(b"\x1b[0m");
        }
        out.extend_from_slice(b"\r\n");
    }
    out
}

fn big_scrollback() -> Backend {
    let mut t = Backend::new(&TermConfig {
        size: TermSize::new(160, 48, 8, 20),
        ..TermConfig::default()
    })
    .expect("a terminal");
    let mut effects = Effects::default();
    for slice in log_lines(100_000).chunks(SLICE) {
        t.feed(slice, &mut effects);
        effects.clear();
    }
    while t.compress_step() == Compression::Pending {}
    t
}

#[test]
#[ignore = "bench"]
fn b32_bounded_reflow_of_a_compressed_scrollback() {
    let vt = FairMutex::new(big_scrollback());
    let rows = vt.lock().scrollbar().total;
    assert!(rows > 100_000, "{rows} rows");
    let report =
        reflow_bounded(&vt, TermSize::new(120, 48, 8, 20), &mut Effects::default()).expect("a resize");
    println!(
        "restored {} storage pages in {:.1} ms (longest hold {:.3} ms), then reflowed in {:.1} ms",
        report.restore_reads,
        report.restore.as_secs_f64() * 1e3,
        report.longest_restore_hold.as_secs_f64() * 1e3,
        report.reflow.as_secs_f64() * 1e3
    );
    let longest = report.reflow.max(report.longest_restore_hold);
    bench_report("B32", "reflow_100k", longest.as_secs_f64() * 1e3, "ms");
}

struct Live {
    ui: UiParts,
    sender: CoreSender,
    woken: mpsc::Receiver<()>,
    echoes: mpsc::Receiver<Instant>,
    /// The core's route epoch, read as the UI reads it: an atomic, never through the core.
    route: RouteEpoch,
    shown: Arc<Snapshot>,
    next_seq: u64,
    last_routed: InputSeq,
    core_thread: Option<thread::JoinHandle<()>>,
    services: Runtime,
    _fixture: Fixture,
    _isolation: Isolation,
}

impl Live {
    fn start() -> Live {
        assemble::init_process();
        let isolation = Isolation::new().expect("private directories");
        let fixture = Fixture::new(isolation.root(), &[]).expect("the fixture is written");
        let services = runtime::services_runtime().expect("the services runtime starts");
        let (woke, woken) = mpsc::channel();
        let (echoed, echoes) = mpsc::channel();
        let size_px = (120 * 8, 40 * 20);
        let config = AssemblyConfig {
            clock: Arc::new(RealClock),
            services_rt: services.handle().clone(),
            cpu: CpuPool::new(PoolConfig::for_machine()),
            dirs: isolation.dirs().clone(),
            cwd: fixture.dir().to_path_buf(),
            size_px,
            scale: 1.0,
            metrics: MetricsTable::fixed(8, 20, 15),
            wake_ui: Arc::new(move || {
                let _ = woke.send(());
            }),
            services: ext::services("term"),
        };
        let (mut core_parts, ui) = assemble::parts(config);
        isolation.isolate_children(&core_parts.services.env);
        core_parts.term_waker = Some(TermWaker(Arc::new(move |_| {
            let _ = echoed.send(Instant::now());
        })));
        let sender = core_parts.services.core.clone();
        let route = core_parts.services.route.clone();
        let core_thread = thread::Builder::new()
            .name("ned-core".to_owned())
            .spawn(move || run_core(core_parts))
            .expect("the core thread starts");
        let mut live = Live {
            ui,
            sender,
            woken,
            echoes,
            route,
            shown: Arc::new(Snapshot::default()),
            next_seq: 1,
            last_routed: InputSeq(0),
            core_thread: Some(core_thread),
            services,
            _fixture: fixture,
            _isolation: isolation,
        };
        let frame = live
            .call(|cx| cx.editor().focused_frame())
            .expect("the editor has a frame");
        live.ui.input.send(UiMsg::Resize {
            frame,
            size_px,
            scale: 1.0,
        });
        live.wait(|s| !s.frames.is_empty());
        live
    }

    fn call<R: Send + 'static>(&self, f: impl FnOnce(&mut Cx<'_>) -> R + Send + 'static) -> R {
        self.services
            .block_on(self.sender.call("bench", f))
            .expect("the core runs")
    }

    fn take_snapshot(&mut self) {
        if self.ui.snapshots.pending() {
            self.shown = self.ui.snapshots.take();
        }
    }

    fn wait(&mut self, done: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
        loop {
            self.take_snapshot();
            if done(&self.shown) {
                return Arc::clone(&self.shown);
            }
            self.woken
                .recv_timeout(WAIT_LIMIT)
                .expect("the core publishes a snapshot in time");
        }
    }

    fn selected(&self) -> Option<ViewId> {
        self.shown
            .frames
            .first()?
            .views
            .iter()
            .find(|v| v.selected)
            .map(|v| v.id)
    }

    fn type_key(&mut self, key: KeyInput) -> bool {
        self.take_snapshot();
        let chord = chord_of(&key, &KeyboardOpts::default()).expect("the key has a chord");
        let epoch = self.route.load();
        let route = self.shown.term_route.clone().filter(|route| {
            Some(route.view) == self.selected()
                && self.shown.routed_seq >= self.last_routed
                && route.may_bypass(epoch, chord.key().as_ref())
        });
        let bypassed = route.is_some_and(|route| route.term.send_key(&key));
        let seq = InputSeq(self.next_seq);
        self.next_seq += 1;
        if !bypassed {
            self.last_routed = seq;
        }
        self.ui.input.send(UiMsg::Input(InputEvent::Key {
            seq,
            key,
            chord,
            interrupt: None,
            bypassed,
            origin: InputOrigin::Interactive,
        }));
        bypassed
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.ui
            .input
            .send(UiMsg::Lifecycle(LifecycleEvent::QuitRequested {
                source: QuitSource::Ended,
            }));
        if let Some(core) = self.core_thread.take() {
            // A failed call to the core may already be unwinding the bench.
            let joined = core.join();
            if !thread::panicking() {
                joined.expect("the core finished");
            }
        }
    }
}

fn run_core(parts: CoreParts) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the core runtime starts");
    let local = LocalSet::new();
    let core = local
        .block_on(&rt, async { assemble::build_core(parts) })
        .expect("the editor assembles");
    local.block_on(&rt, core.run());
}

fn percentile(mut values: Vec<f64>, p: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    let at = ((values.len() as f64 - 1.0) * p).round() as usize;
    values[at]
}

#[test]
#[ignore = "bench"]
fn b19_bypass_echo_under_a_busy_core() {
    const KEYS: usize = 240;
    const STALL_EVERY: usize = 60;
    const STALL: Duration = Duration::from_millis(300);
    const PACE: Duration = Duration::from_millis(15);
    let mut live = Live::start();
    let dir = live.call(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("a frame");
        let view = ed.focused_view(frame).expect("a view");
        ed.buffers
            .get(ed.views.get(view).expect("the view").buffer)
            .expect("the buffer")
            .dir
            .clone()
    });
    live.call(move |cx| {
        let spec = TermSpec {
            name: Arc::from("echo"),
            kind: TermKind::Command,
            argv: ned_platform::test_tools::posix_argv(&["cat"]),
            cwd: dir,
            env: common::posix_env(),
            placement: Placement::Window,
            state: TermState::Char,
            follow: false,
        };
        manager::spawn(cx, spec).expect("a terminal");
    });
    let shown = live.wait(|s| s.term_route.is_some());
    let route = shown.term_route.as_ref().expect("focused terminal");
    let deadline = Instant::now() + WAIT_LIMIT;
    live.type_key(KeyInput::spec("z")[0].clone());
    let mut rows = TermRows::default();
    loop {
        live.echoes
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("probe echo");
        if route.term.extract(&mut rows, true) == ned_display::Extracted::Rows
            && rows.row_text(0).starts_with('z')
        {
            break;
        }
        assert!(Instant::now() < deadline, "the probe never appeared");
    }
    while live.echoes.try_recv().is_ok() {}
    let keys = KeyInput::spec("a s d f j k l SPC");
    let (mut echoes, mut bypassed) = (Vec::with_capacity(KEYS), 0);
    for i in 0..KEYS {
        if i % STALL_EVERY == STALL_EVERY / 2 {
            live.sender.apply("bench-stall", |_| thread::sleep(STALL));
        }
        while live.echoes.try_recv().is_ok() {}
        let sent = Instant::now();
        bypassed += usize::from(live.type_key(keys[i % keys.len()].clone()));
        let echoed = live.echoes.recv_timeout(WAIT_LIMIT).expect("the echo");
        echoes.push(echoed.saturating_duration_since(sent).as_secs_f64() * 1e3);
        thread::sleep(PACE);
    }
    println!(
        "{bypassed} of {KEYS} keys bypassed the core; echo median {:.2} ms, max {:.2} ms",
        percentile(echoes.clone(), 0.5),
        percentile(echoes.clone(), 1.0)
    );
    assert!(bypassed > KEYS * 9 / 10, "the typing bypass carried the keys");
    bench_report("B19", "bypass_echo_p99", percentile(echoes, 0.99), "ms");
}

fn redraw_frames(frames: usize) -> Vec<Vec<u8>> {
    let mut rng = Lcg(0xc0de);
    (0..frames)
        .map(|_| {
            let mut out = b"\x1b[H".to_vec();
            for row in 0..48 {
                out.extend_from_slice(format!("\x1b[{};1H", row + 1).as_bytes());
                let mut len = 0;
                while len < 156 {
                    let styled = rng.next() % 10 < 3;
                    if styled {
                        out.extend_from_slice(format!("\x1b[1;{}m", 31 + rng.next() % 6).as_bytes());
                    }
                    let word = format!("w{:<4}", rng.next() % 10_000);
                    out.extend_from_slice(word.as_bytes());
                    out.push(b' ');
                    len += word.len() + 1;
                    if styled {
                        out.extend_from_slice(b"\x1b[0m");
                    }
                }
            }
            out
        })
        .collect()
}

fn extraction_median<'a>(
    shared: &dyn TermSource,
    feed: impl Fn(&[u8]),
    frames: impl Iterator<Item = &'a [u8]>,
) -> f64 {
    let mut rows = TermRows::default();
    let mut samples = Vec::new();
    for frame in frames {
        feed(frame);
        let start = Instant::now();
        assert_eq!(
            shared.extract(&mut rows, false),
            ned_display::Extracted::Rows,
            "the frame is extracted"
        );
        samples.push(start.elapsed().as_secs_f64() * 1e6);
    }
    percentile(samples, 0.5)
}

#[test]
#[ignore = "bench"]
fn b13_term_source_extract() {
    const FRAMES: usize = 2_000;
    let mut h = Harness::new(HarnessOpts {
        services: ext::services("term"),
        ..HarnessOpts::default()
    })
    .expect("a harness");
    let spec = TermSpec {
        name: Arc::from("extract"),
        kind: TermKind::Command,
        argv: ned_platform::test_tools::posix_argv(&["sleep", "600"]),
        cwd: h.fixture().dir().to_path_buf(),
        env: common::posix_env(),
        placement: Placement::Hidden,
        state: TermState::Char,
        follow: false,
    };
    let b = h.update(|cx| manager::spawn(cx, spec)).expect("a terminal");
    let shared = h
        .update(|cx| manager::terminal(cx.editor(), b))
        .expect("its record");
    // A hidden terminal keeps the size it is given: no window fits it.
    shared
        .with_backend(|vt| vt.resize(TermSize::new(160, 48, 8, 20), &mut Effects::default()))
        .expect("a 160 × 48 grid");
    let feed = |bytes: &[u8]| {
        shared.with_backend(|vt| {
            let mut effects = Effects::default();
            vt.feed(bytes, &mut effects);
        });
    };
    let lines = log_lines(FRAMES + 48);
    let mut lines = lines.split_inclusive(|b| *b == b'\n');
    for line in lines.by_ref().take(48) {
        feed(line);
    }
    let scroll = extraction_median(&*shared, feed, lines.take(FRAMES));
    let redraws = redraw_frames(FRAMES);
    let redraw = extraction_median(&*shared, feed, redraws.iter().map(Vec::as_slice));
    println!("B13 through TermSource::extract: scroll {scroll:.1} us, full styled redraw {redraw:.1} us");
    bench_report("B13", "term_extract", scroll.max(redraw), "us");
}
