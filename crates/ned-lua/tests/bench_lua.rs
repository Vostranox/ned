// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The interrupt benchmark's instruction count in `perf-ab` depends on how long the core spins before
//! each interrupt.
//! `cg_ci` ends when the editor is idle. Measuring visible latency needs a window and GPU.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the bench thread and its C-g thread are not the core thread; they wait for each other"
)]

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::InterruptState;
use ned_base::budget::{bench_report, monotonic_us};
use ned_core::value::ScriptError;
use ned_lua::{UnitOptions, Vm, unit};

const CALLS: u32 = 1_000_000;
const ROUNDS: usize = 7;
const BUSY: Duration = Duration::from_millis(10);
const DETECTIONS: usize = 20;
const END_TO_END: usize = 10;

fn harness() -> Harness {
    Harness::new(HarnessOpts::default()).expect("the harness starts")
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

#[test]
#[ignore = "bench: cargo xtask bench --report B39"]
fn b39_guard_entry() {
    let h = harness();
    let core = h.core().clone();
    let vm = Vm::of(&core).expect("the editor has a VM");
    let empty: mlua::Function = vm.lua().load("return function() end").eval().expect("a function");
    let per_call = |guarded: bool| {
        let started = Instant::now();
        for _ in 0..CALLS {
            let guard = guarded.then(|| vm.enter(&core));
            empty.call::<()>(()).expect("the empty function runs");
            drop(guard);
        }
        started.elapsed().as_secs_f64() * 1e9 / f64::from(CALLS)
    };
    per_call(true);
    let mut overheads = Vec::new();
    let mut plain_calls = Vec::new();
    for _ in 0..ROUNDS {
        let plain = per_call(false);
        let guarded = per_call(true);
        plain_calls.push(plain);
        overheads.push(guarded - plain);
    }
    let overhead = median(overheads);
    println!(
        "an empty Lua call: {:.1} ns plain, {overhead:.1} ns more guarded",
        median(plain_calls)
    );
    bench_report("B39", "guard_entry", overhead.max(0.0), "ns");
}

fn c_g_when_busy(interrupt: Arc<InterruptState>) -> thread::JoinHandle<u64> {
    thread::spawn(move || {
        let stop = Instant::now() + Duration::from_secs(10);
        while Instant::now() < stop {
            if interrupt.busy_for().is_some_and(|b| b >= BUSY) {
                let at = monotonic_us();
                if interrupt.on_quit_key().is_some() {
                    return at;
                }
            }
            thread::sleep(Duration::from_micros(50));
        }
        panic!("quit could not interrupt a busy core");
    })
}

#[test]
#[ignore = "bench: cargo xtask bench --report B7"]
fn b7_c_g() {
    let mut h = harness();
    let core = h.core().clone();
    let vm = Vm::of(&core).expect("the editor has a VM");
    let interrupt = Arc::clone(&core.services().interrupt);

    let mut detections = Vec::new();
    for _ in 0..DETECTIONS {
        let c_g = c_g_when_busy(Arc::clone(&interrupt));
        let spun = vm.eval(&core, "spin", "local x = 0 while true do x = x + 1 end");
        assert_eq!(spun, Err(ScriptError::Interrupted("C-g".into())));
        let fired = c_g.join().expect("the C-g thread ends");
        let stopped = vm.interrupted_at_us().expect("the interrupt was spent");
        detections.push(stopped.saturating_sub(fired) as f64 / 1e3);
    }
    let detect = median(detections);

    let config = r#"
        ned.command.define("bench.spin", {
          doc = "Spin forever.",
          run = function() local x = 0 while true do x = x + 1 end end,
        })
        ned.keymap.set("global", "<f5>", "bench.spin")
    "#;
    let report = unit::run_source(&core, "bench.lua", config.as_bytes(), &UnitOptions::startup());
    assert!(report.ok(), "{:?}", report.lines());
    let mut worst = 0.0_f64;
    for _ in 0..END_TO_END {
        let c_g = c_g_when_busy(Arc::clone(&interrupt));
        h.keys("<f5>");
        let quiet = monotonic_us();
        let fired = c_g.join().expect("the C-g thread ends");
        assert_eq!(h.echo().as_deref(), Some("Cancelled"));
        worst = worst.max(quiet.saturating_sub(fired) as f64 / 1e3);
    }
    println!("C-g: detected after {detect:.3} ms (median), the editor quiet after {worst:.2} ms (worst)");
    bench_report("B7", "cg_detect", detect, "ms");
    bench_report("B7", "cg_ci", worst, "ms");
}
