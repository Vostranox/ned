// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "a test stops at its first broken expectation and resolves the fixture's path"
)]

#[path = "support/repo.rs"]
mod repo;

use std::path::PathBuf;
use std::time::Duration;

use ned_app::headless::ext::git::fixture_step;
use ned_app::headless::{Harness, HarnessOpts, ext};
use repo::{fixture, status_of, wait};

fn harness() -> Harness {
    Harness::new(HarnessOpts {
        services: ext::services("git"),
        ..HarnessOpts::default()
    })
    .expect("a harness")
}

fn repository(h: &mut Harness) -> PathBuf {
    let dir = fixture(h, "demo");
    fixture_step(h, &dir, &["stash", "-u"]).expect("a clean worktree");
    for i in 1..=8 {
        let message = format!("C{i}");
        fixture_step(h, &dir, &["commit", "-q", "--allow-empty", "-m", &message]).expect("a commit");
    }
    status_of(h, &dir);
    dir
}

#[test]
fn bisect_steps_refresh_the_status_even_when_the_output_cannot_be_saved() {
    let mut h = harness();
    let dir = repository(&mut h);
    fixture_step(&h, &dir, &["bisect", "start", "HEAD", "HEAD~8"]).expect("the bisect starts");
    std::fs::create_dir(dir.join(".git/BISECT_CMD_OUTPUT")).expect("block the output file");
    h.keys("g");
    wait(&mut h);
    h.keys("M-x").type_text("git.bisect_good").keys("RET");
    h.wait_for(
        |h| h.buffer("Messages").contains("Cannot keep the bisect output"),
        Duration::from_secs(20),
    )
    .expect("the command reports the save failure");
    wait(&mut h);
    let status = h.buffer("demo");
    assert!(status.contains("Bisect Log (2)"), "{status}");
    assert!(status.contains("git bisect good"), "{status}");
    assert!(!status.contains("no saved bisect output"), "{status}");
    let output = status
        .lines()
        .find(|line| line.starts_with("Bisecting:"))
        .expect("the step's output")
        .to_owned();
    // A step from the shell tells us when the menu has reread the bisect log.
    fixture_step(&h, &dir, &["bisect", "good"]).expect("a step from a shell");
    h.keys("B");
    h.wait_for(|h| h.screen().contains("Reset"), Duration::from_secs(20))
        .expect("the bisect menu opens");
    h.keys("C-g");
    h.wait_for(
        |h| h.buffer("demo").contains("Bisect Log (3)"),
        Duration::from_secs(20),
    )
    .expect("the menu's read");
    let status = h.buffer("demo");
    assert!(status.contains(&output), "the unsaved output stays: {status}");
    assert!(!status.contains("no saved bisect output"), "{status}");

    h.keys("M-x").type_text("git.bisect_run").keys("RET");
    h.wait_for(
        |h| h.screen().contains("Bisect shell command"),
        Duration::from_secs(20),
    )
    .expect("the script prompt");
    h.type_text("exit 0").keys("RET");
    h.wait_for(
        |h| {
            h.buffer("Messages")
                .matches("Cannot keep the bisect output")
                .count()
                == 2
        },
        Duration::from_secs(20),
    )
    .expect("the script reports the save failure too");
    wait(&mut h);
    let status = h.buffer("demo");
    assert!(
        status.contains("first bad commit") || status.contains("first 'bad' commit"),
        "{status}"
    );
}
