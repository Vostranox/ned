// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Run Lua scenarios and `ned-app` integration tests. `--fast` skips Lua suites marked `.slow`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};
use ned_platform::RUNNING_ON_WINDOWS;
use ned_platform::test_tools::Scratch;

use crate::args::Args;
use crate::cargo::{Build, FAST_APP_FEATURES};
use crate::cmd;
use crate::isolated::{self, Isolation, MarkerWatch, TempWatch};
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::tree;

const SCENARIO_LIMIT: Duration = Duration::from_secs(120);

/// The caller's temp, plus Unix `/tmp` for programs that hard-code it despite `TMPDIR`.
fn shared_temp_roots() -> Result<Vec<PathBuf>> {
    let tmp = env::temp_dir();
    let mut roots = vec![tmp.clone()];
    if !RUNNING_ON_WINDOWS {
        let system = Path::new("/tmp");
        if fs::canonicalize(system)? != fs::canonicalize(&tmp)? {
            roots.push(system.to_owned());
        }
    }
    Ok(roots)
}

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let fast = args.flag("fast");
    let areas = args.positionals()?;
    run_areas(repo, &areas, fast)
}

pub fn run_areas(repo: &Repo, areas: &[String], fast: bool) -> Result<Status> {
    let lua = lua_scenarios(&repo.path(SCENARIOS), areas, fast)?;
    let rust = rust_scenarios(repo, areas)?;
    if lua.is_empty() && rust.is_empty() {
        if areas.is_empty() {
            println!("scenarios: none yet (tests/scenarios/ and crates/ned-app/tests/ are empty)");
            return Ok(Status::Pass);
        }
        println!("scenarios: no scenario in {}", areas.join(", "));
        return Ok(Status::Fail);
    }
    let mut status = Status::Pass;
    if !rust.is_empty() {
        status = status.and(run_rust(repo, &rust, fast)?);
    }
    if !lua.is_empty() {
        status = status.and(run_lua_files(repo, &lua, fast)?);
    }
    Ok(status)
}

/// CI already runs the Rust scenarios with the workspace tests.
pub fn run_lua(repo: &Repo, fast: bool) -> Result<Status> {
    let lua = lua_scenarios(&repo.path(SCENARIOS), &[], fast)?;
    if lua.is_empty() {
        println!("scenarios: no Lua scenario yet (tests/scenarios/ is empty)");
        return Ok(Status::Pass);
    }
    run_lua_files(repo, &lua, fast)
}

const SCENARIOS: &str = "tests/scenarios";

fn lua_scenarios(root: &Path, areas: &[String], fast: bool) -> Result<Vec<PathBuf>> {
    let mut dirs: Vec<PathBuf> = if areas.is_empty() {
        let mut dirs = Vec::new();
        for path in tree::dir_entries(root)? {
            if tree::is_dir(&path)? {
                dirs.push(path);
            }
        }
        dirs
    } else {
        areas
            .iter()
            .map(|area| check_area(area).map(|()| root.join(area)))
            .collect::<Result<_>>()?
    };
    dirs.sort();
    let mut files = Vec::new();
    for dir in dirs {
        if fast && tree::is_file(&dir.join(".slow"))? {
            continue;
        }
        files.extend(
            tree::dir_entries(&dir)?
                .into_iter()
                .filter(|p| p.extension().is_some_and(|x| x == "lua")),
        );
    }
    Ok(files)
}

/// An absolute path or `..` could select Lua files outside the scenario tree.
fn check_area(area: &str) -> Result<()> {
    let mut parts = Path::new(area).components();
    match (parts.next(), parts.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(()),
        _ => Err(report::usage(format!(
            "scenarios: `{area}` is not an area (a directory name under tests/scenarios)"
        ))),
    }
}

fn rust_scenarios(repo: &Repo, areas: &[String]) -> Result<Vec<String>> {
    let dir = repo.path("crates/ned-app/tests");
    let mut targets: Vec<String> = tree::dir_entries(&dir)?
        .into_iter()
        .filter(|p| p.extension().is_some_and(|x| x == "rs"))
        .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .filter(|stem| !stem.starts_with("golden_") && !stem.starts_with("bench_"))
        .filter(|stem| areas.is_empty() || areas.contains(stem))
        .collect();
    targets.sort();
    Ok(targets)
}

fn run_rust(repo: &Repo, targets: &[String], fast: bool) -> Result<Status> {
    let isolation = Isolation::new(repo)?;
    let mut build = Build::new(repo, ["test", "-p", "ned-app"])?;
    for target in targets {
        build.command().args(["--test", target]);
    }
    if fast {
        build.command().args(FAST_APP_FEATURES);
    }
    isolation.apply(build.command());
    Ok(Status::from_success(build.succeeds()?))
}

/// The API server can link `ned-edit` and `ned-askpass` to `ned` beside `ned-editor`.
const SCENARIO_BUILD: &[&str] = &[
    "build",
    "--features",
    "ned/test-hooks",
    "-p",
    "ned",
    "-p",
    "ned-lsp",
    "-p",
    "ned-ext",
    "-p",
    "ned-acp",
    "--bin",
    "ned-editor",
    "--bin",
    "ned-test-lsp",
    "--bin",
    "ned-ext-hello",
    "--bin",
    "ned-test-acp",
    "--bin",
    "ned",
];

fn run_lua_files(repo: &Repo, files: &[PathBuf], fast: bool) -> Result<Status> {
    let mut build = Build::new(repo, SCENARIO_BUILD)?;
    if fast {
        build.command().args(FAST_APP_FEATURES);
    }
    let gui = build
        .executables(false)?
        .remove("ned-editor")
        .context("the build produced no ned-editor binary")?;
    let limit = env::var("NED_SCENARIO_TIMEOUT")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(SCENARIO_LIMIT, Duration::from_secs);
    let mut failed = Vec::new();
    // Each scenario works in its own copy, so serial runs can share the demo history.
    let fixtures = Isolation::new(repo)?;
    // One short scratch root outside the checkout keeps fallback Unix socket paths short.
    let scratch = Scratch::new("lua")?;
    isolated::restrict(&scratch)?;
    let roots = shared_temp_roots()?;
    let markers = MarkerWatch::start_in(roots.clone());
    for (index, file) in files.iter().enumerate() {
        let shown = repo.display_path(file).to_string();
        let isolation = Isolation::new(repo)?;
        let mut cmd = Command::new(&gui);
        cmd.arg("--test").arg(file).current_dir(&repo.root);
        cmd.env("NED_TEST_GIT_DEMO", fixtures.dir().join("demo"));
        isolation.apply(&mut cmd);
        let tmp = std::path::absolute(scratch.join(index.to_string()))?;
        fs::create_dir(&tmp).with_context(|| format!("cannot create {}", tmp.display()))?;
        for var in ["TMPDIR", "TMP", "TEMP"] {
            cmd.env(var, tmp.as_path());
        }
        isolated::check_home(&cmd)?;
        let temp = TempWatch::start_in(&roots)?;
        let (run, markers_seen) = markers.step(|| cmd::run_bounded(&mut cmd, limit, isolation.dir()));
        let run = run.with_context(|| format!("scenario {shown}"))?;
        let (ours, others): (Vec<_>, Vec<_>) = temp
            .new_entries()?
            .into_iter()
            .filter(|p| !markers_seen.contains(p))
            .partition(|p| isolated::ned_leftover(p));
        let mut problems: Vec<_> = ours
            .iter()
            .chain(&markers_seen)
            .map(|p| format!("{} appeared in shared temp during this scenario", p.display()))
            .collect();
        for path in isolated::temp_markers(&tmp) {
            problems.push(format!(
                "project marker at the scenario's temp root: {}",
                path.display()
            ));
        }
        if let Err(err) = fs::remove_dir_all(&tmp) {
            problems.push(format!("cannot remove {}: {err}", tmp.display()));
        }
        match run.status {
            None => problems.push(format!("timed out after {} s", limit.as_secs())),
            Some(status) if !status.success() => problems.push(status.to_string()),
            _ => {}
        }
        if problems.is_empty() {
            println!("scenario {shown}: ok ({:.1} s)", run.elapsed.as_secs_f64());
        } else {
            println!(
                "scenario {shown}: FAIL ({})\n{}",
                problems.join("\n  "),
                run.log.trim_end()
            );
            failed.push(shown);
        }
        for path in others {
            println!(
                "  note: {} appeared in shared temp during it (this scenario's, or another program's)",
                path.display()
            );
        }
    }
    println!(
        "scenarios: {} passed, {} failed",
        files.len() - failed.len(),
        failed.len()
    );
    Ok(report::problems("scenarios", &failed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_area_is_one_directory_name() {
        check_area("buffers").unwrap();
        for bad in ["/etc", "..", "../x", "a/b", ""] {
            assert!(check_area(bad).is_err(), "{bad}");
        }
    }
}
