// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Run windowed checks in a private headless sway on Linux. On macOS the UI needs
//! the main thread and runs on the user's display.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::args::Args;
use crate::cargo::Build;
use crate::cmd;
use crate::isolated::{self, Isolation};
use crate::repo::Repo;
use crate::report::{self, Status};

const CHECKS: &[&str] = &[
    "slice",
    "idle",
    "driver-fallback",
    "crash-loop",
    "core-failure",
    "ime",
    "clipboard",
    "clipboard-keep",
    "rescue",
    "decorations",
    "blur",
    "quick",
    "opacity",
    "picture",
    "first-font",
    "first-size",
    "frame-font",
    "render-backend",
    "frame-raise",
    "window-pop",
    "term-echo",
    "daily",
    "fonts",
    "server",
    "server-without-display",
    "server-start",
    "server-handoff",
];

pub(crate) const TOOLS: &[(&str, &str, &str)] = &[
    ("sway", "the private headless compositor", "sway"),
    ("swaymsg", "the compositor's IPC (outputs, window kills)", "sway"),
    ("grim", "screenshots", "grim"),
    ("xkbcli", "the virtual keyboard's keymap", "libxkbcommon"),
];

const CHECK_TOOLS: &[(&str, &str, &str)] = &[
    ("clipboard", "wl-copy", "wl-clipboard"),
    ("clipboard", "wl-paste", "wl-clipboard"),
    ("clipboard-keep", "wl-copy", "wl-clipboard"),
    ("clipboard-keep", "wl-paste", "wl-clipboard"),
    ("server", "wl-paste", "wl-clipboard"),
];

const TARGETS: &str = "window_smoke";

const MAIN_THREAD_CHECKS: &[&str] = &["decorations", "render-backend", "blur", "quick"];

const MAIN_THREAD_TARGET: &str = "window_smoke_main";

const CHECK_LIMIT: Duration = Duration::from_secs(180);

pub fn run(repo: &Repo, args: Args) -> Result<Status> {
    let checks = args.positionals()?;
    if checks.is_empty() {
        return Err(report::usage(format!(
            "usage: window-smoke <check…>, checks: {}",
            CHECKS.join(" ")
        )));
    }
    if let Some(check) = checks.iter().find(|check| !CHECKS.contains(&check.as_str())) {
        return Err(report::usage(format!("window-smoke: no check `{check}`")));
    }
    if cfg!(target_os = "macos") {
        if let Some(check) = checks.iter().find(|c| !MAIN_THREAD_CHECKS.contains(&c.as_str())) {
            println!(
                "window-smoke: inconclusive: `{check}` needs a private sway (Linux); on macOS: {}",
                MAIN_THREAD_CHECKS.join(", ")
            );
            return Ok(Status::Inconclusive);
        }
    } else if let Some((tool, _, package)) = needs_display(&checks).then(missing_tool).flatten() {
        let names: Vec<&str> = TOOLS.iter().map(|(name, ..)| *name).collect();
        println!(
            "window-smoke: inconclusive: `{tool}` is not installed (package {package}; needed: {})",
            names.join(", ")
        );
        return Ok(Status::Inconclusive);
    }
    let needed = CHECK_TOOLS
        .iter()
        .filter(|(check, ..)| checks.iter().any(|c| c == check));
    for (check, tool, package) in needed {
        if !runs(tool) {
            println!(
                "window-smoke: inconclusive: `{tool}` is not installed (package {package}; needed by `{check}`)"
            );
            return Ok(Status::Inconclusive);
        }
    }
    let targets = smoke_executables(repo)?;
    let mut failed = Vec::new();
    for check in &checks {
        let function = format!("smoke_{}", check.replace('-', "_"));
        let exe = holder(&targets, &function)?;
        if !run_check(repo, &exe, check, &function)? {
            failed.push(check.clone());
        }
    }
    Ok(report::problems("window-smoke", &failed))
}

const DISPLAY_FREE_CHECKS: &[&str] = &["server-without-display"];

fn needs_display(checks: &[String]) -> bool {
    checks
        .iter()
        .any(|check| !DISPLAY_FREE_CHECKS.contains(&check.as_str()))
}

fn missing_tool() -> Option<&'static (&'static str, &'static str, &'static str)> {
    TOOLS.iter().find(|(tool, ..)| !runs(tool))
}

fn runs(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

fn smoke_executables(repo: &Repo) -> Result<Vec<PathBuf>> {
    let pattern = format!("{TARGETS}*");
    let built = Build::new(
        repo,
        [
            "test",
            "-p",
            "ned",
            "--features",
            "test-hooks",
            "--test",
            &pattern,
            "--no-run",
        ],
    )?
    .executables(true)?;
    let executables: Vec<PathBuf> = built
        .into_iter()
        .filter(|(name, _)| name.starts_with(TARGETS))
        .map(|(_, exe)| exe)
        .collect();
    if executables.is_empty() {
        bail!("cargo built ned but reported no `{TARGETS}*` executable");
    }
    Ok(executables)
}

/// Prefer `window_smoke_main` on macOS because its host owns the main thread.
fn holder(targets: &[PathBuf], function: &str) -> Result<PathBuf> {
    let mut targets: Vec<&PathBuf> = targets.iter().collect();
    if cfg!(target_os = "macos") {
        targets.sort_by_key(|exe| {
            !exe.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(MAIN_THREAD_TARGET))
        });
    }
    for exe in targets {
        if holds_ignored(exe, function)? {
            return Ok(exe.clone());
        }
    }
    bail!("no `{TARGETS}*` test target of ned holds `{function}`")
}

/// Running a missing test by name would pass with zero tests.
pub fn holds_ignored(exe: &Path, function: &str) -> Result<bool> {
    let tests = cmd::stdout(Command::new(exe).args(["--list", "--ignored"]))?;
    Ok(listed_tests(&tests).any(|test| test == function))
}

pub fn listed_tests(listing: &str) -> impl Iterator<Item = &str> {
    listing.lines().filter_map(|line| line.strip_suffix(": test"))
}

pub fn test_executable(repo: &Repo, target: &str) -> Result<PathBuf> {
    Build::new(
        repo,
        [
            "test",
            "-p",
            "ned",
            "--features",
            "test-hooks",
            "--test",
            target,
            "--no-run",
        ],
    )?
    .executables(true)?
    .remove(target)
    .with_context(|| format!("cargo built ned but reported no `{target}` executable"))
}

pub fn run_ignored(repo: &Repo, exe: &Path, function: &str, env: &[(&str, &Path)]) -> Result<bool> {
    let isolation = Isolation::new(repo)?;
    let mut cmd = Command::new(exe);
    cmd.args([
        function,
        "--exact",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ])
    .current_dir(repo.path("crates/ned"));
    isolation.apply(&mut cmd);
    for (name, value) in env {
        cmd.env(name, value);
    }
    isolated::check_home(&cmd)?;
    let run = cmd::run_bounded(&mut cmd, CHECK_LIMIT, isolation.dir())?;
    println!("{}", run.log.trim_end());
    Ok(match run.status {
        Some(status) => status.success(),
        None => {
            println!("{function}: killed after {} s", CHECK_LIMIT.as_secs());
            false
        }
    })
}

fn run_check(repo: &Repo, exe: &Path, check: &str, function: &str) -> Result<bool> {
    let shots = repo.target_dir().join("window-smoke").join(check);
    std::fs::create_dir_all(&shots).with_context(|| format!("cannot create {}", shots.display()))?;
    println!("\n== window-smoke {check}");
    let passed = run_ignored(repo, exe, function, &[("NED_SMOKE_OUT", &shots)])?;
    println!(
        "window-smoke {check}: {} (screenshots in {})",
        if passed { "ok" } else { "FAIL" },
        shots.display()
    );
    Ok(passed)
}
