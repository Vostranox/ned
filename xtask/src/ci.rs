// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask ci [--full]` runs the local checks used by the `fast` and `full` CI workflows.
//! The Lua backends are mutually exclusive, so `--full` needs an explicit feature matrix.

use std::collections::BTreeSet;
use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Result, bail};

use crate::args::Args;
use crate::cargo::{self, Build, FAST_FEATURES, FAST_PACKAGES};
use crate::isolated::{HomeWatch, Isolation, MarkerWatch, TempWatch};
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::{cmd, deps, icons, keys, license, png, scenarios, skeleton, stubs, syscall_audit, tracked};

type Step = fn(&Repo) -> Result<Status>;

const LUAJIT: &[&str] = &[
    "-p",
    "ned-lua",
    "-p",
    "ned-app",
    "--no-default-features",
    "--features",
    "luajit",
];

const OPTIONAL: &[&str] = &[
    "-p",
    "ned",
    "-p",
    "ned-cli",
    "--features",
    "ned/test-hooks,ned-cli/rmcp",
];

fn steps(full: bool) -> Vec<(&'static str, Step)> {
    let mut steps: Vec<(&'static str, Step)> = vec![
        ("fmt", fmt),
        ("tracked", tracked::check),
        ("skeleton", |r| {
            Ok(report::problems("skeleton", &skeleton::check(r)?))
        }),
        ("deps", |r| Ok(report::problems("deps", &deps::check(r)?))),
        ("keys", |r| keys::run(r, Args::new(vec!["--check".to_owned()]))),
        ("license", |r| {
            let (problems, untracked) = license::check_apart(r)?;
            for files in &untracked {
                println!("license: note (not a failure here; `cargo xtask license` fails on it): {files}");
            }
            Ok(report::problems("license", &problems))
        }),
        ("no-zig", no_zig),
        ("clippy (fast shard)", |r| clippy(r, &fast())),
        ("docs (fast shard)", |r| docs(r, &fast())),
        ("test (fast shard)", |r| test(r, &fast())),
        ("lua scenarios (fast shard)", |r| scenarios::run_lua(r, true)),
        ("icons", |r| icons::run(r, Args::new(vec!["--check".to_owned()]))),
        ("lua stubs", |r| {
            stubs::run(r, Args::new(vec!["--check".to_owned()]))
        }),
    ];
    if full {
        steps.extend([
            (
                "clippy (default features)",
                (|r| clippy(r, &["--workspace"])) as Step,
            ),
            ("clippy (luajit)", |r| clippy(r, LUAJIT)),
            ("clippy (optional features)", |r| clippy(r, OPTIONAL)),
            ("test (default features)", |r| test(r, &["--workspace"])),
            ("test (luajit)", |r| test(r, LUAJIT)),
            ("lua scenarios (default features)", |r| {
                scenarios::run_lua(r, false)
            }),
            ("png goldens", png::compare_all),
            ("syscall audit", |r| syscall_audit::run(r, Args::new(Vec::new()))),
        ]);
    }
    steps
}

fn fast() -> Vec<&'static str> {
    [FAST_PACKAGES, FAST_FEATURES].concat()
}

const BLESS_VARIABLES: &[&str] = &["NED_BLESS"];

pub fn run(repo: &Repo, args: Args) -> Result<Status> {
    run_in(repo, args, |name| env::var_os(name))
}

fn run_in(repo: &Repo, mut args: Args, var: impl Fn(&str) -> Option<OsString>) -> Result<Status> {
    let full = args.flag("full");
    args.finish()?;
    refuse_blessing(var)?;
    let mut summary = Vec::new();
    let mut failed = Vec::new();
    let mut verdict = Status::Pass;
    let watch = HomeWatch::start(repo);
    let temp = TempWatch::start()?;
    let markers = MarkerWatch::start();
    let present = markers.now();
    for (name, step) in steps(full) {
        println!("\n== ci: {name}");
        let started = Instant::now();
        let (result, came) = markers.step(|| step(repo));
        for marker in &came {
            println!(
                "{name}: {} came in the temporary directory during this step (by it, or another program)",
                marker.display()
            );
        }
        let result = match result {
            Ok(Status::Pass | Status::Inconclusive) if !came.is_empty() => Ok(Status::Fail),
            other => other,
        };
        let (outcome, status) = step_outcome(name, result);
        verdict = verdict.and(status);
        if status == Status::Fail {
            failed.push(name.to_owned());
        }
        summary.push((name, outcome.to_owned(), started.elapsed()));
    }
    if let Some(watch) = watch {
        println!("\n== ci: {HOME_STEP}");
        let started = Instant::now();
        let outcome = if untouched(&watch) == Status::Pass {
            "pass"
        } else {
            failed.push(HOME_STEP.to_owned());
            "FAIL"
        };
        summary.push((HOME_STEP, outcome.to_owned(), started.elapsed()));
    }
    println!("\n== ci: {TEMP_STEP}");
    let started = Instant::now();
    let outcome = if temp_untouched(&temp, &present, &markers.now())? == Status::Pass {
        "pass"
    } else {
        failed.push(TEMP_STEP.to_owned());
        "FAIL"
    };
    summary.push((TEMP_STEP, outcome.to_owned(), started.elapsed()));
    println!("\n== ci summary");
    for (name, outcome, took) in &summary {
        println!("{name:<34} {outcome:<34} {:>7.1} s", took.as_secs_f64());
    }
    Ok(report::problems("ci", &failed).and(verdict))
}

/// Some tests rewrite goldens even for `NED_BLESS=0`, invalidating later comparisons.
fn refuse_blessing(var: impl Fn(&str) -> Option<OsString>) -> Result<()> {
    let set: Vec<&str> = BLESS_VARIABLES
        .iter()
        .copied()
        .filter(|name| var(name).is_some())
        .collect();
    if !set.is_empty() {
        bail!(
            "ci compares the goldens and never rewrites them; unset {} first (`cargo xtask bless` rewrites them)",
            set.join(", ")
        );
    }
    Ok(())
}

fn step_outcome(name: &str, result: Result<Status>) -> (&'static str, Status) {
    match result {
        Ok(Status::Pass) => ("pass", Status::Pass),
        Ok(Status::Inconclusive) => ("inconclusive", Status::Inconclusive),
        Ok(Status::Fail) => ("FAIL", Status::Fail),
        Err(err) => {
            println!("{name}: {err:#}");
            ("FAIL", Status::Fail)
        }
    }
}

const HOME_STEP: &str = "home untouched";

fn untouched(watch: &HomeWatch) -> Status {
    let scan = watch.changed();
    for place in &scan.unreadable {
        println!("home: note: not checked, unreadable: {place}");
    }
    let changed: Vec<String> = scan
        .changed
        .iter()
        .map(|path| format!("~/{} changed during the run", path.display()))
        .collect();
    report::problems("home", &changed)
}

const TEMP_STEP: &str = "temp untouched";

/// A project marker in the temp root makes every test directory below it part of that project.
fn temp_untouched(
    watch: &TempWatch,
    before: &BTreeSet<PathBuf>,
    after: &BTreeSet<PathBuf>,
) -> Result<Status> {
    let mut problems: Vec<String> = watch
        .ned_leftovers()?
        .iter()
        .map(|path| {
            format!(
                "{} was left in the temporary directory (by this run, or another one on the machine)",
                path.display()
            )
        })
        .collect();
    for (markers, when) in [(before, "before"), (after, "after")] {
        problems.extend(markers.iter().map(|marker| {
            format!(
                "{} stood in the temporary directory {when} the run: every test directory there is in its project",
                marker.display()
            )
        }));
    }
    Ok(report::problems("temp", &problems))
}

fn fmt(repo: &Repo) -> Result<Status> {
    let mut cmd = cargo::command(repo);
    cmd.args(["fmt", "--all", "--", "--check"]);
    Ok(Status::from_success(cmd::status(&mut cmd)?.success()))
}

/// Cargo can report an absent `ned-vt-sys` as a package lookup error. That counts as a pass.
fn no_zig(repo: &Repo) -> Result<Status> {
    let mut cmd = cargo::command(repo);
    cmd.arg("tree")
        .args(FAST_PACKAGES)
        .args(["-e", "features"])
        .args(FAST_FEATURES)
        .args(["-i", "ned-vt-sys"]);
    let out = cmd::output(&mut cmd)?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let absent = out.status.success() || stderr.contains("did not match any packages");
    if stdout.trim().is_empty() && absent {
        println!("no-zig: ned-vt-sys is not in the fast shard");
        return Ok(Status::Pass);
    }
    println!("no-zig: the fast shard reaches ned-vt-sys:\n{stdout}{stderr}");
    Ok(Status::Fail)
}

fn clippy(repo: &Repo, selection: &[&str]) -> Result<Status> {
    let mut build = Build::new(repo, ["clippy", "--all-targets"])?;
    build.command().args(selection).args(["--", "-D", "warnings"]);
    Ok(Status::from_success(build.succeeds()?))
}

fn docs(repo: &Repo, selection: &[&str]) -> Result<Status> {
    let mut build = Build::new(repo, ["doc", "--no-deps"])?;
    build.command().args(selection).env("RUSTDOCFLAGS", "-D warnings");
    Ok(Status::from_success(build.succeeds()?))
}

/// PNG goldens were blessed on lavapipe. Hardware drivers may round blends differently
/// on more pixels than the comparison allows.
fn test(repo: &Repo, selection: &[&str]) -> Result<Status> {
    let isolation = Isolation::new(repo)?;
    // One failing test binary must not hide failures in the rest.
    let mut build = Build::new(repo, ["test", "--no-fail-fast"])?;
    build.command().args(selection);
    isolation.apply(build.command());
    let adapter = png::Adapter::detect();
    if adapter == png::Adapter::Default {
        println!("ci: {}", adapter.describe());
    }
    adapter.apply(build.command());
    Ok(Status::from_success(build.succeeds()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_refuses_to_run_while_blessing_is_asked_for() {
        let repo = Repo::locate().unwrap();
        for value in ["1", "0", ""] {
            let bless = |name: &str| (name == "NED_BLESS").then(|| OsString::from(value));
            let err = run_in(&repo, Args::new(Vec::new()), bless).unwrap_err();
            assert!(
                format!("{err:#}").contains("unset NED_BLESS"),
                "NED_BLESS={value:?}: {err:#}"
            );
        }
        refuse_blessing(|_| None).unwrap();
    }
}
