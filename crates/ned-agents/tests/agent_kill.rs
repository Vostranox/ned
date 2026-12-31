// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs, never on the core"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_agents::hub::{self, AgentSpec};
use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::{BufferId, SessionId};
use ned_core::buffer::kind;
use ned_display::TermState;
use ned_platform::proc::Group;
use ned_term::manager::{self, Placement, TermInput, TermKind, TermSpec};

const LIMIT: Duration = Duration::from_secs(20);

fn group_alive(leader: u32) -> bool {
    Group::led_by(leader).is_ok_and(|group| group.exists())
}

fn harness() -> Harness {
    Harness::new(HarnessOpts {
        services: ext::services("term"),
        ..HarnessOpts::default()
    })
    .expect("a harness")
}

fn start(h: &mut Harness, argv: &[&str]) -> (SessionId, BufferId) {
    let spec = AgentSpec {
        kind: Arc::from("claude"),
        argv: ned_platform::test_tools::posix_argv(argv),
        cwd: h.fixture().dir().to_path_buf(),
        project: None,
        placement: Placement::Window,
    };
    let id = h.update(|cx| hub::start(cx, spec)).expect("started");
    let b = h
        .update(|cx| hub::session(cx.editor(), id))
        .and_then(|s| s.surface.buffer())
        .expect("its terminal");
    (id, b)
}

fn selected(h: &mut Harness) -> BufferId {
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed.focused_view(ed.focused_frame()?)?;
        ed.views.get(view).map(|v| v.buffer)
    })
    .expect("a selected window")
}

fn wait_gone(h: &mut Harness, b: BufferId) -> bool {
    let deadline = Instant::now() + LIMIT;
    loop {
        h.settle();
        if h.update(|cx| cx.editor().buffers.get(b).is_none()) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Counts buffers of the kinds `terminal.switch` offers, including the quake terminal and agents.
fn switchable(h: &mut Harness) -> usize {
    h.update(|cx| {
        cx.editor()
            .buffers
            .iter()
            .filter(|(_, b)| matches!(&*b.props.kind, kind::TERMINAL | kind::QUAKE | kind::AGENT))
            .count()
    })
}

fn pid(h: &mut Harness, b: BufferId) -> u32 {
    let job = h
        .update(|cx| manager::terminal(cx.editor(), b))
        .and_then(|t| t.job_handle().cloned())
        .expect("a job");
    h.services_runtime()
        .block_on(async { tokio::time::timeout(LIMIT, job.started()).await })
        .expect("in time")
        .expect("started")
}

#[test]
fn an_agent_that_ignores_hup_and_term_goes_with_the_final_sigkill() {
    let mut h = harness();
    let (id, b) = start(
        &mut h,
        &[
            "/bin/sh",
            "-c",
            "trap '' HUP TERM; touch traps-set; sleep 1000 & wait",
        ],
    );
    let leader = pid(&mut h, b);
    let set = h.fixture().dir().join("traps-set");
    let deadline = Instant::now() + LIMIT;
    while !set.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(set.exists(), "the program set its traps");
    h.update(|cx| hub::kill(cx, id)).expect("killed");
    assert!(wait_gone(&mut h, b), "its terminal went after the SIGKILL");
    assert!(!group_alive(leader), "and so did its process group");
    assert_eq!(switchable(&mut h), 0);
}

fn fake() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/agents/claude")
}

#[test]
#[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
fn an_agent_found_in_a_shell_ends_and_the_shell_stays() {
    let mut h = harness();
    let spec = TermSpec {
        name: Arc::from("sh"),
        kind: TermKind::Shell,
        argv: ned_platform::test_tools::posix_argv(&["/bin/sh"]),
        cwd: h.fixture().dir().to_path_buf(),
        env: Vec::new(),
        placement: Placement::Window,
        state: TermState::Char,
        follow: false,
    };
    let b = h.update(|cx| manager::spawn(cx, spec)).expect("a shell");
    let line = format!(
        "python3 -I {}\r",
        ned_core::shell::ShellKind::Posix.quote(&ned_platform::path::shown(&fake()))
    );
    h.update(|cx| manager::send(cx, b, TermInput::Text(Arc::from(line.as_str()))))
        .expect("typed");
    // Wait for argv detection to identify the agent. The terminal's own process is the shell.
    let started = Instant::now();
    let id = loop {
        if let Some(id) = h.update(|cx| hub::session_in(cx.editor(), b)) {
            break id;
        }
        assert!(started.elapsed() < LIMIT, "never identified:\n{}", h.screen());
        h.advance(Duration::from_millis(250));
        std::thread::sleep(Duration::from_millis(20));
    };
    h.update(|cx| hub::kill(cx, id))
        .expect("kill the identified process");
    let started = Instant::now();
    while h.update(|cx| hub::session(cx.editor(), id)).is_some() {
        assert!(
            started.elapsed() < LIMIT,
            "the agent never ended:\n{}",
            h.screen()
        );
        h.advance(Duration::from_millis(250));
        std::thread::sleep(Duration::from_millis(20));
    }
    h.settle();
    assert_eq!(
        h.update(|cx| manager::state(cx.editor(), b)),
        Some(TermState::Char),
        "the shell's terminal stays, its shell running"
    );
    assert_eq!(selected(&mut h), b);
}
