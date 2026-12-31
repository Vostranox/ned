// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! B8-core times GUI assembly through the first snapshot with a frame, excluding
//! process creation and UI startup.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ned_app::assemble::{self, AssemblyConfig, ServiceOverrides};
use ned_app::runtime::{self, CoreHooks, CoreInit, StartupPlan};
use ned_base::budget::bench_report;
use ned_base::{CpuPool, PoolConfig, RealClock};
use ned_display::{LifecycleEvent, MetricsTable, QuitSource, UiMsg};
use ned_platform::dirs::Dirs;
use ned_platform::ipc::instance;

/// The first start warms the Lua VM and incurs page faults.
const STARTS: usize = 11;

fn first_snapshot(root: &std::path::Path, n: usize) -> Duration {
    let services = runtime::services_runtime().expect("the services runtime starts");
    let started = Instant::now();
    let dirs = Dirs::under(root, &format!("ned-test-b8-{}-{n}", std::process::id())).expect("private dirs");
    // Long paths under this root can move the sockets to the system's temporary directory.
    let _sockets = RemovedAtEnd(instance::temp_dir_of(dirs.app()));
    let (woke, woken) = mpsc::channel();
    let (core_parts, ui) = assemble::parts(AssemblyConfig {
        clock: Arc::new(RealClock),
        services_rt: services.handle().clone(),
        cpu: CpuPool::new(PoolConfig::for_machine()),
        dirs,
        cwd: root.to_path_buf(),
        size_px: (960, 800),
        scale: 1.0,
        metrics: MetricsTable::default(),
        wake_ui: Arc::new(move || {
            let _ = woke.send(());
        }),
        services: ServiceOverrides::default(),
    });
    let (exited_tx, exited) = mpsc::channel();
    let core = runtime::spawn_core(CoreInit {
        parts: core_parts,
        startup: StartupPlan::default(),
        hooks: CoreHooks {
            early: Box::new(|_| {}),
            started: Box::new(|_| {}),
            exited: Box::new(move |ended| {
                let _ = exited_tx.send(ended.is_ok());
            }),
        },
    })
    .expect("the core thread starts");
    let took = loop {
        woken
            .recv_timeout(Duration::from_secs(30))
            .expect("the core publishes");
        if !ui.snapshots.take().frames.is_empty() {
            break started.elapsed();
        }
    };
    ui.input.send(UiMsg::Lifecycle(LifecycleEvent::QuitRequested {
        source: QuitSource::Ended,
    }));
    let clean = exited
        .recv_timeout(Duration::from_secs(30))
        .expect("the exit sequence ends");
    core.join().expect("the core thread ends");
    assert!(clean, "the core thread ends cleanly");
    took
}

struct RemovedAtEnd(std::path::PathBuf);

impl Drop for RemovedAtEnd {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "bench: run by `cargo xtask bench --report B8`"]
fn b8_first_snapshot() {
    assemble::init_process();
    let root =
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("b8-core-{}", std::process::id()));
    let mut samples: Vec<f64> = (0..STARTS)
        .map(|n| first_snapshot(&root, n).as_secs_f64() * 1e3)
        .skip(1)
        .collect();
    let _ = std::fs::remove_dir_all(&root);
    samples.sort_by(f64::total_cmp);
    let median = samples[samples.len() / 2];
    bench_report("B8", "first_snapshot", (median * 1e3).round() / 1e3, "ms");
}
