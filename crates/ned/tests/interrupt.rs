// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep this test in its own binary. On Windows it joins the interrupted console,
//! so a concurrent `ned-editor` could inherit that console and receive the interrupt.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ned_platform::test_tools::{
    ended_by_interrupt, interrupt_group, joined_its_terminal, own_interrupt_group,
};
use support::{Private, gui};

/// A Windows console does not wait for a directly launched GUI program.
#[test]
fn an_interrupt_from_its_terminal_ends_a_running_scenario() {
    let private = Private::new("interrupt").expect("a private directory");
    let area = private.root().join("tests/scenarios/cli");
    fs::create_dir_all(&area).expect("the scenario directory");
    let endless = area.join("endless.lua");
    let running = private.root().join("running");
    fs::write(
        &endless,
        format!(
            "local f = assert(io.open([==[{}]==], \"w\"))\nf:close()\nlocal n = 0\nwhile true do n = n + 1 end\n",
            running.display()
        ),
    )
    .expect("a scenario");
    let scenario = endless.to_str().expect("a UTF-8 path");
    if !ned_platform::RUNNING_ON_WINDOWS {
        interrupted(&private, &gui(), scenario, &running);
    }
    interrupted(&private, &support::cli(), scenario, &running);
}

/// Wait for `running` so the interrupt cannot end the client before hand-off or scenario startup.
fn interrupted(private: &Private, program: &Path, scenario: &str, running: &Path) {
    let _ = fs::remove_file(running);
    let mut cmd = Command::new(program);
    private.isolate(&mut cmd);
    cmd.args(["--test", scenario])
        .current_dir(private.project())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    own_interrupt_group(&mut cmd);
    let mut child = Reaped(cmd.spawn().expect("the scenario starts"));
    let deadline = Instant::now() + Duration::from_secs(60);
    // On Windows the interrupt must wait for `ned-editor` to join the client's console.
    while !joined_its_terminal(child.0.id()) || !running.exists() {
        if Instant::now() > deadline || child.0.try_wait().expect("its status").is_some() {
            panic!("{} never ran the scenario in its terminal", program.display());
        }
        thread::sleep(Duration::from_millis(100));
    }
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("its status") {
            break status;
        }
        if Instant::now() > deadline {
            panic!(
                "{} --test went on after a minute of interrupts",
                program.display()
            );
        }
        if let Err(err) = interrupt_group(child.0.id())
            && child.0.try_wait().expect("its status").is_none()
        {
            panic!("cannot interrupt {}: {err}", program.display());
        }
        thread::sleep(Duration::from_millis(250));
    };
    assert!(
        ended_by_interrupt(status),
        "{} ended of the interrupt: {status}",
        program.display()
    );
}

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}
