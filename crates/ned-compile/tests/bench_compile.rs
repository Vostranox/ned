// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Key latency ends at snapshot publication, before GPU presentation.
//! `flood_batch_after_stall` uses the whole run's maximum as an upper bound.
//! Track throughput too, since a slower applier can improve key latency.
//! Fixed workloads keep `perf-ab` instruction counts comparable.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread plays the UI: it blocks on the core's replies and snapshots, never on the core"
)]

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use ned_app::assemble::{self, AssemblyConfig, CoreParts, UiParts};
use ned_app::headless::ext;
use ned_app::headless::fixtures::Fixture;
use ned_app::headless::isolation::Isolation;
use ned_app::headless::keys::{self, Typed};
use ned_app::runtime;
use ned_base::budget::{self, bench_report};
use ned_base::{BufferId, CpuPool, InputSeq, PoolConfig, RealClock};
use ned_compile::buffer::{self, COMPILATION_MODE, OutputSpec};
use ned_compile::request::CompileRequest;
use ned_compile::{run, worker};
use ned_core::cx::Cx;
use ned_core::edit::Origin;
use ned_core::option::OptScope;
use ned_core::runtime::{CoreSender, Stopwatch};
use ned_core::value::Value;
use ned_display::{
    InputEvent, InputOrigin, KeyboardOpts, LifecycleEvent, MetricsTable, QuitSource, Snapshot, TextSource,
    UiMsg, chord_of,
};
use tokio::runtime::Runtime;
use tokio::task::LocalSet;

const COLS: u32 = 120;
const ROWS: u32 = 40;

const WAIT_LIMIT: Duration = Duration::from_secs(60);

const SOURCE: &str = "src/editor.rs";

const LOG: &str = "build.log";

/// Twelve passes over the 8 MiB log give roughly 100 MB of output.
const FLOOD_REPEATS: usize = 12;

struct Live {
    ui: UiParts,
    sender: CoreSender,
    woken: mpsc::Receiver<()>,
    shown: Arc<Snapshot>,
    next_seq: u64,
    core_thread: Option<thread::JoinHandle<()>>,
    services: Runtime,
    fixture: Fixture,
    _isolation: Isolation,
}

impl Live {
    fn start(files: &[(&str, String)]) -> Live {
        assemble::init_process();
        let isolation = Isolation::new().expect("private directories");
        let files: Vec<(String, String)> = files
            .iter()
            .map(|(path, contents)| ((*path).to_owned(), contents.clone()))
            .collect();
        let fixture = Fixture::new(isolation.root(), &files).expect("the fixture is written");
        let services = runtime::services_runtime().expect("the services runtime starts");
        let (woke, woken) = mpsc::channel();
        let size_px = (COLS * 8, ROWS * 20);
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
            services: ext::services("compile"),
        };
        let (core_parts, ui) = assemble::parts(config);
        isolation.isolate_children(&core_parts.services.env);
        let sender = core_parts.services.core.clone();
        let core_thread = thread::Builder::new()
            .name("ned-core".to_owned())
            .spawn(move || run_core(core_parts))
            .expect("the core thread starts");
        let mut live = Live {
            ui,
            sender,
            woken,
            shown: Arc::new(Snapshot::default()),
            next_seq: 1,
            core_thread: Some(core_thread),
            services,
            fixture,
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

    fn send(&mut self, typed: Typed) -> InputSeq {
        let seq = InputSeq(self.next_seq);
        self.next_seq += 1;
        let event = match typed {
            Typed::Key(key) => {
                let chord = chord_of(&key, &KeyboardOpts::default()).expect("the key has a chord");
                InputEvent::Key {
                    seq,
                    key,
                    chord,
                    interrupt: None,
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

    fn wait(&mut self, done: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            if self.ui.snapshots.pending() {
                self.shown = self.ui.snapshots.take();
            }
            if done(&self.shown) {
                return Arc::clone(&self.shown);
            }
            self.woken
                .recv_timeout(
                    deadline
                        .checked_duration_since(Instant::now())
                        .expect("snapshot deadline"),
                )
                .expect("the core publishes a snapshot in time");
        }
    }

    fn timed(&mut self, typed: Typed) -> Duration {
        let sent = budget::monotonic_us();
        let seq = self.send(typed);
        let shown = self.wait(|s| s.input_seq >= seq);
        Duration::from_micros(shown.times.published.saturating_sub(sent))
    }

    fn keys(&mut self, spec: &str) {
        for key in keys::presses(spec).expect("a valid key description") {
            self.timed(Typed::Key(key));
        }
    }

    fn visit(&mut self, path: &str) {
        self.keys("C-x C-f");
        for typed in keys::typing(path) {
            self.timed(typed);
        }
        self.keys("RET");
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        self.wait(|s| s.buffers.by_name(&name).is_some_and(|b| !b.text.is_empty()));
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
            let _ = core.join();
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

fn source() -> String {
    (0..2_000).fold(String::new(), |mut s, i| {
        let _ = writeln!(
            s,
            "    let width_{i} = row.width() + {i}; // keep the row {i} in view"
        );
        s
    })
}

fn build_log() -> String {
    let mut log = String::with_capacity(8 << 20);
    let mut i = 0usize;
    while log.len() < 8 << 20 {
        if i % 32 == 31 {
            let _ = writeln!(
                log,
                "src/row_{}.rs:{}:13: warning: unused variable `width_{i}`",
                i % 37,
                10 + i % 900
            );
        } else {
            let _ = writeln!(
                log,
                "   Compiling ned-crate-{i} v0.1.0 (/work/ned/crates/ned-crate-{i})"
            );
        }
        i += 1;
    }
    log
}

fn running(live: &Live, b: BufferId) -> bool {
    running_in(live, b, COMPILATION_MODE)
}

fn running_in(live: &Live, b: BufferId, mode: &str) -> bool {
    let closing = format!("\n{} ", buffer::mode_name(mode));
    live.call(move |cx| {
        let ed = cx.editor();
        let Some(buffer) = ed.buffers.get(b) else {
            return false;
        };
        let text = buffer.text();
        let tail = text.len().saturating_sub(200)..text.len();
        let tail = text.slice(tail).to_string();
        !tail.contains(&closing)
    })
}

fn received(live: &Live, b: BufferId) -> u64 {
    live.call(move |cx| buffer::output_len(cx.editor(), b).unwrap_or(0))
}

fn flood(live: &mut Live, command: String) -> BufferId {
    let dir: PathBuf = live.fixture.dir().to_path_buf();
    // Locating the test shell can run git on Windows. Keep that work off the measured core thread.
    let shell_vars = ned_platform::test_tools::posix_shell_vars();
    let b = live.call(move |cx| {
        for (name, value) in shell_vars {
            cx.services().env.set_user_var(name, Some(value));
        }
        run::start_now(cx, CompileRequest::new(&command, dir, "compile")).expect("a run")
    });
    live.call(|cx| {
        let ed = cx.editor();
        let source = ed
            .views
            .iter()
            .find(|(_, v)| {
                ed.buffers
                    .get(v.buffer)
                    .is_some_and(|b| &**b.name() == "editor.rs")
            })
            .map(|(id, _)| id);
        if let Some(view) = source {
            ned_core::view::ops::select(ed, view).expect("the source window is selectable");
        }
    });
    let started = Instant::now();
    while received(live, b) < 1 << 20 {
        assert!(started.elapsed() < WAIT_LIMIT, "the flood starts");
        thread::yield_now();
    }
    b
}

fn build_flood() -> String {
    format!("for i in $(seq {FLOOD_REPEATS}); do cat {LOG}; done")
}

fn wait_for_end(live: &Live, b: BufferId) {
    let started = Instant::now();
    while running(live, b) {
        assert!(started.elapsed() < WAIT_LIMIT, "the flood ends");
        thread::sleep(Duration::from_millis(100));
    }
}

fn set_cap(live: &Live, bytes: i64) {
    let id = live.call(|cx| {
        cx.editor()
            .reg
            .options
            .id("compile.max_buffer_bytes")
            .expect("the option")
    });
    live.services
        .block_on(live.sender.spawn_call(Origin::User, move |core| {
            Box::pin(async move {
                core.set_option(id, OptScope::Global, Value::Int(bytes))
                    .await
                    .expect("the cap is set");
            })
        }))
        .expect("the core runs");
}

fn percentile(times: &[Duration], pct: usize) -> Duration {
    let mut sorted = times.to_vec();
    sorted.sort_unstable();
    sorted
        .get((sorted.len() * pct / 100).min(sorted.len().saturating_sub(1)))
        .copied()
        .unwrap_or_default()
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Stall in a poll so the stall itself stays out of `flood_batch_after_stall`.
fn stall(live: &Live, d: Duration) {
    live.services
        .block_on(live.sender.spawn_call(Origin::User, move |_| {
            Box::pin(async move {
                let until = Instant::now() + d;
                while Instant::now() < until {
                    std::hint::spin_loop();
                }
            })
        }))
        .expect("the core runs");
}

const FLOOD_KEYS: usize = 100;

#[test]
#[ignore = "a bench: cargo xtask bench --report B18"]
fn b18_typing_in_a_build_flood() {
    let mut live = Live::start(&[(SOURCE, source()), (LOG, build_log())]);
    live.visit(SOURCE);
    let b = flood(&mut live, build_flood());
    let mut times = Vec::new();
    let (from, started) = (received(&live, b), Instant::now());
    for typed in keys::typing("let typed_during_the_flood = 1;")
        .into_iter()
        .cycle()
        .take(120)
    {
        times.push(live.timed(typed));
    }
    let rate = (received(&live, b) - from) as f64 / started.elapsed().as_secs_f64() / 1e6;
    let before_stall = running(&live, b);
    stall(&live, Duration::from_millis(300));
    for typed in keys::typing(" // after the stall").into_iter().cycle().take(60) {
        times.push(live.timed(typed));
    }
    let still = running(&live, b);
    wait_for_end(&live, b);
    let worst = live.call(|cx| cx.core().stalls().worst_apply());
    bench_report(
        "B18",
        "flood_key_to_present_p50",
        ms(percentile(&times, 50)),
        "ms",
    );
    bench_report(
        "B18",
        "flood_key_to_present_p99",
        ms(percentile(&times, 99)),
        "ms",
    );
    bench_report("B18", "flood_batch_after_stall", ms(worst), "ms");
    bench_report("B18", "flood_rate", rate, "MB/s");
    assert!(before_stall && still, "the flood ran through the measurement");
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B29"]
fn b29_typing_in_a_build_flood() {
    let mut live = Live::start(&[(SOURCE, source()), (LOG, build_log())]);
    let b = flood(&mut live, build_flood());
    for _ in 0..FLOOD_KEYS {
        live.timed(Typed::Text(String::from("x")));
    }
    wait_for_end(&live, b);
    let (apply, batch) = live.call(|cx| {
        let core = cx.core();
        (core.stalls().worst_apply(), core.stalls().worst_batch())
    });
    bench_report("B29", "apply_max", ms(apply), "ms");
    bench_report("B29", "core_batch_max", ms(batch), "ms");
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B29"]
fn b29_dense_flood_past_the_cap() {
    let mut live = Live::start(&[]);
    // Every line is a message, so trimming the head also removes an item per line.
    set_cap(&live, 4 << 20);
    let b = flood(
        &mut live,
        "yes 'src/row_1.c:10:13: warning: unused variable [-Wunused]' | head -n 150000".to_owned(),
    );
    let started = Instant::now();
    while running(&live, b) {
        assert!(
            started.elapsed() < WAIT_LIMIT,
            "the dense flood ends without being woken"
        );
        // Polling wakes the core. Give the stream a second to make progress on its own.
        thread::sleep(Duration::from_secs(1));
    }
    let (apply, batch) = live.call(|cx| {
        let core = cx.core();
        (core.stalls().worst_apply(), core.stalls().worst_batch())
    });
    bench_report("B29", "apply_max", ms(apply), "ms");
    bench_report("B29", "core_batch_max", ms(batch), "ms");
}

const B21_BATCHES: usize = 32;

const BATCH_BYTES: usize = 256 * 1024;

fn compiler_output(n: usize) -> String {
    let mut out = String::with_capacity(BATCH_BYTES);
    for i in n.. {
        let line = 10 + i % 900;
        let diagnostic = format!(
            "warning: unused variable: `width_{i}`\n   --> crates/ned-core/src/redisplay/row_{}.rs:{line}:13\n    |\n\
             {line:>3} |         let width_{i} = row.width() + {i};\n    |             ^^^^^^^^ help: if this is \
             intentional, prefix it with an underscore: `_width_{i}`\n    |\n    = note: `#[warn(unused_variables)]` \
             on by default\n\n",
            i % 37
        );
        if out.len() + diagnostic.len() > BATCH_BYTES {
            break;
        }
        out.push_str(&diagnostic);
    }
    out
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B21"]
fn b21_batch_apply_256k() {
    let live = Live::start(&[]);
    let batches: Vec<String> = (0..B21_BATCHES).map(|i| compiler_output(i * 1_000)).collect();
    let total: usize = batches.iter().map(String::len).sum();
    let (b, mut writer) = live.call(|cx| {
        let b = buffer::create(
            cx,
            OutputSpec {
                name: Arc::from("compile"),
                dir: PathBuf::from("/work/ned"),
                mode: Arc::from(COMPILATION_MODE),
                rules: None,
                header: None,
                history: ned_text::HistoryPolicy::None,
            },
        )
        .expect("an output buffer");
        (b, worker::writer(cx, b).expect("a writer"))
    });
    // Core CPU time excludes parsing on the writer thread. Without a thread clock we get wall time.
    let busy = live.call(|_| Stopwatch::start());
    for batch in &batches {
        writer.write_blocking(batch).expect("the stream is open");
    }
    writer.finish_blocking(None).expect("the stream is open");
    let started = Instant::now();
    loop {
        let (len, items) = live.call(move |cx| {
            let ed = cx.editor();
            ed.flush(b);
            ed.buffers
                .get(b)
                .map_or((0, 0), |b| (b.text().len(), b.items.len()))
        });
        if len >= total && items > 0 && live.call(|cx| cx.core().activity().streams_idle) {
            break;
        }
        assert!(started.elapsed() < WAIT_LIMIT, "the batches are applied");
        thread::sleep(Duration::from_millis(2));
    }
    let spent = live.call(move |_| busy.busy());
    let per_batch = spent / u32::try_from(B21_BATCHES).expect("a few batches");
    bench_report("B21", "batch_apply_256k", ms(per_batch), "ms");
}
