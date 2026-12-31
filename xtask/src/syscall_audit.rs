// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask syscall-audit` (the full shard): no file, network, process, fsync or
//! flock syscall on the core thread after `startup.done`.
//! `window-smoke idle` audits the UI thread from its first frame.
//! Clippy cannot see blocking calls inside dependencies, so `ned-platform::audit` uses seccomp.

use std::process::Command;
use std::time::Duration;

use anyhow::Result;

use crate::args::Args;
use crate::cargo::Build;
use crate::cmd;
use crate::isolated::{self, Isolation};
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::window_smoke;

const UNIT_LIMIT: Duration = Duration::from_secs(300);

const CORE_CHECKS: [(&str, &str); 4] = [
    (
        "the core thread through typing, saving, visiting, undo, Lua commands and the exit",
        "the_core_thread_touches_no_file_network_or_process_after_startup",
    ),
    (
        "the core thread through commands that look for a program",
        "the_core_thread_looks_for_no_program_itself",
    ),
    (
        "the core thread through a file created as root and an interrupted open as root",
        "the_core_thread_leaves_the_files_of_a_root_helper_to_the_pool",
    ),
    (
        "a forbidden syscall on the core thread is caught",
        "a_forbidden_syscall_on_the_core_thread_is_caught_with_its_stack",
    ),
];

pub fn run(repo: &Repo, args: Args) -> Result<Status> {
    args.finish()?;
    let mut failed = Vec::new();
    println!("== syscall-audit: the audit's own tests");
    if !unit_tests(repo)? {
        failed.push("ned-platform audit tests".to_owned());
    }
    let exe = window_smoke::test_executable(repo, "syscall_audit")?;
    // A hook may export GIT_DIR. No fixture may initialize that repository.
    let outside = Isolation::new(repo)?;
    let other = outside.dir().join("other.git");
    for (what, function) in CORE_CHECKS {
        println!("\n== syscall-audit: {what}");
        if !window_smoke::holds_ignored(&exe, function)? {
            println!("syscall-audit: syscall_audit.rs has no ignored test `{function}`");
            failed.push(what.to_owned());
            continue;
        }
        if !window_smoke::run_ignored(repo, &exe, function, &[("GIT_DIR", &other)])? {
            failed.push(what.to_owned());
        }
    }
    if other.exists() {
        failed.push("a fixture wrote to the inherited GIT_DIR".to_owned());
    }
    Ok(report::problems("syscall-audit", &failed))
}

fn unit_tests(repo: &Repo) -> Result<bool> {
    let mut build = Build::new(
        repo,
        [
            "test",
            "-p",
            "ned-platform",
            "--features",
            "test-hooks",
            "--lib",
            "--no-run",
        ],
    )?;
    build.command().arg("--quiet");
    let exe = build
        .executables(true)?
        .into_values()
        .next()
        .ok_or_else(|| anyhow::anyhow!("cargo built ned-platform but reported no test executable"))?;
    let listing = cmd::stdout(Command::new(&exe).args(["audit::", "--list"]))?;
    if window_smoke::listed_tests(&listing).next().is_none() {
        println!("syscall-audit: ned-platform has no `audit::` test");
        return Ok(false);
    }
    let isolation = Isolation::new(repo)?;
    let mut cmd = Command::new(exe);
    cmd.args(["audit::", "--test-threads=1"])
        .current_dir(repo.path("crates/ned-platform"));
    isolation.apply(&mut cmd);
    isolated::check_home(&cmd)?;
    let run = cmd::run_bounded(&mut cmd, UNIT_LIMIT, isolation.dir())?;
    println!("{}", run.log.trim_end());
    Ok(run.status.is_some_and(|s| s.success()))
}
