// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Wall time lets the PTY threads run. Advancing the editor clock tests for stray detection timers.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the bench waits for real programs, never on the core"
)]

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_agents::hub::{self, AgentSpec};
use ned_agents::session::AgentState;
use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::SessionId;
use ned_base::budget::bench_report;
use ned_term::manager::Placement;

const AGENTS: usize = 3;

const LIMIT: Duration = Duration::from_secs(30);

#[test]
#[ignore = "bench: run by `cargo xtask bench --report B14`"]
fn b14_idle_agent_terminals() {
    let mut h = Harness::new(HarnessOpts {
        services: ext::services("term"),
        ..HarnessOpts::default()
    })
    .expect("a harness");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/agents/claude");
    let ids: Vec<SessionId> = (0..AGENTS)
        .map(|_| {
            let spec = AgentSpec {
                kind: Arc::from("claude"),
                argv: vec![
                    OsString::from("python3"),
                    OsString::from("-I"),
                    fake.clone().into_os_string(),
                ],
                cwd: h.fixture().dir().to_path_buf(),
                project: None,
                placement: Placement::Hidden,
            };
            h.update(|cx| hub::start(cx, spec)).expect("started")
        })
        .collect();
    let started = Instant::now();
    let idle = |h: &mut Harness| {
        h.update(|cx| {
            ids.iter()
                .all(|id| hub::session(cx.editor(), *id).is_some_and(|s| s.state == AgentState::Idle))
        })
    };
    while !idle(&mut h) {
        if started.elapsed() >= LIMIT {
            let states: Vec<String> = h.update(|cx| {
                ids.iter()
                    .map(|id| format!("{:?}", hub::session(cx.editor(), *id).map(|s| s.state)))
                    .collect()
            });
            panic!("the agents never settled: {states:?}");
        }
        h.advance(Duration::from_millis(250));
        std::thread::sleep(Duration::from_millis(20));
    }
    // Let the visible ages reach minute precision before measuring idle detection.
    h.keys("M-x agents.list RET");
    h.advance(Duration::from_secs(60));
    h.settle();
    let (woken, published) = (h.wakeups(), h.publishes());
    std::thread::sleep(Duration::from_secs(2));
    h.advance(Duration::from_secs(10));
    h.settle();
    let wakeups = h.wakeups() - woken;
    let frames = h.publishes() - published;
    bench_report("B14", "idle_wakeups", wakeups as f64, "wakeups");
    bench_report("B14", "idle_frames", frames as f64, "frames");
    for id in ids {
        h.update(|cx| hub::kill(cx, id)).expect("killed");
    }
}
