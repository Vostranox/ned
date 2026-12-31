// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Check built-in queries against pinned language grammars.
//! The hosted full workflow runs this check separately from `ci` because it needs the network.

use std::process::Command;
use std::time::Duration;

use anyhow::Result;

use crate::args::Args;
use crate::cargo::Build;
use crate::cmd;
use crate::isolated::Isolation;
use crate::repo::Repo;
use crate::report::Status;

const PROBE: &str = "https://github.com/tree-sitter-grammars/tree-sitter-query";

const PROBE_LIMIT: Duration = Duration::from_secs(30);

pub fn run(repo: &Repo, args: Args) -> Result<Status> {
    let required = network_required(args)?;
    if !online(repo)? {
        return Ok(offline(required));
    }
    let dir = repo.target_dir().join("packs");
    let isolation = Isolation::new(repo)?;
    let mut build = Build::new(repo, ["test", "-p", "ned-lang", "--test", "pack_queries"])?;
    isolation.apply(build.command());
    build
        .command()
        .args(["--", "--ignored", "--nocapture", "--test-threads=1"])
        .env("NED_PACKS_DIR", &dir)
        // Ask glibc to catch scanner heap corruption during the offending pack's check.
        .env("MALLOC_CHECK_", "3")
        .env("MALLOC_PERTURB_", "165");
    let passed = build.succeeds()?;
    println!(
        "packs: {} (grammars in {})",
        if passed { "ok" } else { "FAIL" },
        dir.display()
    );
    Ok(Status::from_success(passed))
}

fn network_required(mut args: Args) -> Result<bool> {
    let required = args.flag("require-network");
    args.finish()?;
    Ok(required)
}

/// Hosted CI must fail offline or it could pass without validating any pack.
fn offline(required: bool) -> Status {
    if required {
        println!("packs: FAIL (the network is required: {PROBE} is not reachable, or git is missing)");
        Status::Fail
    } else {
        println!("packs: skipped (offline: {PROBE} is not reachable)");
        Status::Pass
    }
}

fn online(repo: &Repo) -> Result<bool> {
    if cmd::which("git").is_none() {
        return Ok(false);
    }
    let log = repo.target_dir().join("packs-probe");
    std::fs::create_dir_all(&log)?;
    let mut probe = Command::new("git");
    probe
        .args(["ls-remote", "--exit-code", PROBE, "HEAD"])
        .env("GIT_TERMINAL_PROMPT", "0");
    let run = cmd::run_bounded(&mut probe, PROBE_LIMIT, &log)?;
    Ok(run.status.is_some_and(|s| s.success()))
}
