// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Watch timings include generating and writing the file and waiting for debounce.
//! Core timings count only CPU time on the core thread.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the bench writes the files the core reads, outside the core"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use ned_base::budget::bench_report;
use ned_base::{BufferId, CancelToken, Clock, CpuPool, InterruptState, ManualClock, PoolConfig, RealClock};
use ned_core::AsyncCx;
use ned_core::editor::Editor;
use ned_core::files::sync::{Checked, check};
use ned_core::files::visit;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::runtime::{ServiceLane, Services, UiWaker, service_lane};
use ned_display::{ClipboardClient, MetricsTable, RouteEpoch, Snapshot, publish_channel};
use ned_platform::fs::LocalVfs;
use ned_platform::proc::NullInspector;
use ned_platform::watch::WatchHub;
use ned_proc::{EnvPolicy, Jobs};
use ned_store::StoreService;
use tokio::runtime::Runtime;
use tokio::task::LocalSet;

const RUNS: usize = 11;

struct Bench {
    core: AsyncCx,
    rt: Runtime,
    local: LocalSet,
    _lane: ServiceLane,
    dir: PathBuf,
}

impl Bench {
    fn new(name: &str, clock: Arc<dyn Clock>, watch: impl FnOnce(Arc<dyn Clock>) -> WatchHub) -> Bench {
        let dir =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("bench-files-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let (core_tx, lane) = service_lane();
        let (publisher, _subscriber) = publish_channel(Snapshot::default(), Arc::new(|| {}), Arc::new(|| {}));
        let cpu = CpuPool::new(PoolConfig {
            cpu_permits: 2,
            io_workers: 2,
        });
        let route = RouteEpoch::new();
        let services = Services {
            clock: Arc::clone(&clock),
            interrupt: Arc::new(InterruptState::default()),
            core: core_tx,
            ui: UiWaker::none(),
            rt: rt.handle().clone(),
            cpu: cpu.clone(),
            jobs: Jobs::null(),
            env: Arc::new(EnvPolicy::from_process()),
            store: StoreService::in_memory(),
            vfs: Arc::new(LocalVfs::new(cpu)),
            watch: watch(clock),
            inspector: Arc::new(NullInspector),
            clipboard: ClipboardClient::in_memory(),
            fonts: std::sync::Arc::new(ned_core::runtime::NoFonts),
            publisher,
            metrics: Arc::new(ArcSwap::from_pointee(MetricsTable::fixed(8, 20, 15))),
            route: route.clone(),
        };
        let mut editor = Editor::new(route);
        let unit = editor.units.open("ned-core");
        ned_core::install(&mut Registrar::new(&mut editor, unit, OwnerClass::Base))
            .expect("the core registers");
        editor.start(dir.clone(), (640, 480), 1.0);
        Bench {
            core: AsyncCx::new(editor, services),
            rt,
            local: LocalSet::new(),
            _lane: lane,
            dir,
        }
    }

    /// Allow the initial checks to finish before timing reloads.
    fn visit(&self, path: &Path) -> BufferId {
        let view = self
            .core
            .read(|r| {
                let ed = r.editor();
                ed.focused_frame().and_then(|f| ed.focused_view(f))
            })
            .expect("free")
            .expect("a window");
        let b = self
            .local
            .block_on(
                &self.rt,
                visit::find(&self.core, view, path, &CancelToken::detached()),
            )
            .expect("visited");
        self.local.block_on(&self.rt, async {
            tokio::time::sleep(Duration::from_millis(300)).await
        });
        b
    }

    fn version(&self, b: BufferId) -> u64 {
        self.core
            .read(|r| r.editor().buffers.get(b).map(|b| b.version().0))
            .expect("free")
            .expect("the buffer")
    }
}

fn distinct(size: usize, k: usize, run: usize) -> String {
    let line = |i: usize| format!("    total += values[{i:07}] * weights[{i:07}];\n");
    let len = line(0).len();
    let n = size / len;
    let mut text = String::with_capacity(n * len);
    for i in 0..n {
        text.push_str(&line(i));
    }
    let step = (n / k.max(1)).max(1);
    for i in 0..k.min(n) {
        let at = i * step * len + 4;
        text.replace_range(at..at + 10, &format!("/* {:04} */", run % 10_000));
    }
    text
}

/// Repeating only 64 distinct lines leaves histogram diff with no unique matches.
fn log(size: usize, changes: &[f64], run: usize) -> String {
    let line = |v: u64| format!("    status = check(record, {v:03});\n");
    let len = line(0).len();
    let n = size / len;
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut text = String::with_capacity(n * len);
    for _ in 0..n {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        text.push_str(&line((seed >> 33) % 64));
    }
    for &at in changes {
        let at = (at * n as f64) as usize * len + 4;
        text.replace_range(at..at + 10, &format!("/* {:04} */", run % 10_000));
    }
    text
}

fn text(size: usize, changed: usize, run: usize) -> String {
    let line = "    for (int i = 0; i < count; i++) { total += values[i] * weights[i]; }\n";
    let mut text = line.repeat(size / line.len());
    let at = changed % 100 * line.len();
    text.replace_range(at..at + 10, &format!("/* {run:04} */"));
    text
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn median(mut runs: Vec<Duration>) -> Duration {
    runs.sort();
    runs[runs.len() / 2]
}

#[test]
#[ignore = "bench: cargo xtask bench --report B24"]
fn b24_reload_1mb() {
    reload_through_the_hub("reload_1mb", |run| text(1 << 20, run * 7, run));
}

/// With no unique shared lines, the bounded diff replaces the entire stretch between changes.
#[test]
#[ignore = "bench: cargo xtask bench --report B24"]
fn b24_reload_1mb_log() {
    reload_through_the_hub("reload_1mb_log", |run| log(1 << 20, &[0.1, 0.9], run));
}

#[test]
#[ignore = "bench: cargo xtask bench --report B24"]
fn b24_reload_1mb_1000_lines() {
    reload_through_the_hub("reload_1mb_1000_lines", |run| distinct(1 << 20, 1000, run));
}

fn reload_through_the_hub(limit: &str, content: impl Fn(usize) -> String) {
    let bench = Bench::new(limit, Arc::new(RealClock), |clock| {
        WatchHub::start(clock).expect("the watch hub starts")
    });
    let path = bench.dir.join("one-mb.c");
    std::fs::write(&path, content(0)).expect("the file");
    let b = bench.visit(&path);
    let runs: Vec<Duration> = (1..=RUNS)
        .map(|run| {
            let before = bench.version(b);
            let start = Instant::now();
            std::fs::write(&path, content(run)).expect("the change");
            bench.local.block_on(&bench.rt, async {
                while bench.version(b) == before {
                    assert!(start.elapsed() < Duration::from_secs(10), "no reload");
                    tokio::time::sleep(Duration::from_micros(500)).await;
                }
            });
            let took = start.elapsed();
            bench.local.block_on(&bench.rt, async {
                tokio::time::sleep(Duration::from_millis(100)).await
            });
            took
        })
        .collect();
    bench_report("B24", limit, ms(median(runs)), "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B24"]
fn b24_reload_core_50mb() {
    let size = 50 << 20;
    reload_core("reload_core_50mb", |run| text(size, run * 7, run));
}

#[test]
#[ignore = "bench: cargo xtask bench --report B24"]
fn b24_reload_core_1000_hunks() {
    let size = 50 << 20;
    reload_core("reload_core_1000_hunks", |run| distinct(size, 1000, run));
}

fn reload_core(limit: &str, content: impl Fn(usize) -> String) {
    let bench = Bench::new(limit, Arc::new(ManualClock::new()), |_| WatchHub::inert());
    let path = bench.dir.join("fifty-mb.c");
    std::fs::write(&path, content(0)).expect("the file");
    let b = bench.visit(&path);
    let runs: Vec<Duration> = (1..=RUNS)
        .map(|run| {
            std::fs::write(&path, content(run)).expect("the change");
            let before = ned_platform::thread_cpu_time().expect("thread CPU time");
            let checked = bench
                .local
                .block_on(&bench.rt, check(&bench.core, b))
                .expect("checked");
            let took = ned_platform::thread_cpu_time().expect("thread CPU time") - before;
            assert_eq!(checked, Checked::Reloaded);
            took
        })
        .collect();
    bench_report("B24", limit, ms(median(runs)), "ms");
}
