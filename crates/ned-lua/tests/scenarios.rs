// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Run the same scenarios on LuaJIT that `ned-editor --test` runs on Lua 5.4.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test process lists the scenario files and waits for them; it is not the core thread"
)]

#[path = "../directory.rs"]
mod directory;

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use ned_app::headless::lua::run_file;

/// A missed interrupt can leave Lua spinning forever, so a separate thread enforces this limit.
const SCENARIO_LIMIT: Duration = Duration::from_secs(120);

fn scenarios(area: &str) -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/scenarios")
        .join(area);
    let mut files: Vec<PathBuf> = directory::paths(&dir)
        .filter(|path| path.extension().is_some_and(|x| x == "lua"))
        .collect();
    files.sort();
    files
}

/// Only a `-- requires: lua54` directive in the opening comments skips a scenario on LuaJIT.
fn needs_lua54(source: &str) -> bool {
    source
        .lines()
        .map(str::trim)
        .take_while(|line| line.is_empty() || line.starts_with("--"))
        .any(|line| {
            line.strip_prefix("--")
                .and_then(|s| s.trim_start().strip_prefix("requires:"))
                .and_then(|s| s.split_whitespace().next())
                == Some("lua54")
        })
}

fn guarded(file: &Path) -> Result<(), String> {
    let (done, finished) = mpsc::channel::<()>();
    let name = file.display().to_string();
    let guard = std::thread::spawn(move || {
        if finished.recv_timeout(SCENARIO_LIMIT) == Err(mpsc::RecvTimeoutError::Timeout) {
            eprintln!("scenario {name} is stuck after {SCENARIO_LIMIT:?}; stopping");
            std::process::abort();
        }
    });
    let outcome = run_file(file);
    drop(done);
    guard.join().expect("the guard thread ends");
    outcome.map_err(|err| err.to_string())
}

fn run_area(area: &str) {
    let files = scenarios(area);
    assert!(!files.is_empty(), "no scenario in tests/scenarios/{area}");
    let mut failures = Vec::new();
    let mut skipped = 0;
    for file in &files {
        let source =
            std::fs::read_to_string(file).unwrap_or_else(|e| panic!("cannot read {}: {e}", file.display()));
        if needs_lua54(&source) {
            skipped += 1;
            eprintln!("skipping {}: it needs Lua 5.4", file.display());
            continue;
        }
        if let Err(err) = guarded(file) {
            failures.push(format!("{}: {err}", file.display()));
        }
    }
    check_results(area, files.len(), skipped, &failures);
}

fn check_results(area: &str, total: usize, skipped: usize, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} of {} scenarios in {area} failed ({skipped} skipped):\n\n{}",
        failures.len(),
        total - skipped,
        failures.join("\n\n")
    );
}

#[test]
fn runtime() {
    run_area("runtime");
}

#[test]
fn lua() {
    run_area("lua");
}

#[test]
fn cg() {
    run_area("cg");
}

#[test]
fn keys_guide_examples() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/scenarios");
    for file in [
        "examples/keys.lua",
        "examples/modal.lua",
        "examples/modes.lua",
        "examples/moving.lua",
        "examples/my_scheme.lua",
        "examples/personal_keys.lua",
        "examples/quick_keys.lua",
    ] {
        guarded(&root.join(file)).unwrap_or_else(|err| panic!("{file}: {err}"));
    }
}
