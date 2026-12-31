// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "a bench stops at its first broken expectation; this thread builds the repositories and waits for git as a user would, never on the core"
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ned_app::headless::{ClockMode, Harness, HarnessOpts, ext};
use ned_base::budget::bench_report;
use ned_base::{BufferId, Version};
use ned_core::value::Value;
use ned_git::{GitService, RepoHandle};
use ned_git_ui::diff_buffer::{self, DiffSpec, Query};
use ned_git_ui::sections;
use ned_git_ui::side_by_side::SIDE_BY_SIDE_MODE;

const RUNS: usize = 9;

const LIMIT: Duration = Duration::from_secs(120);

fn harness() -> Harness {
    Harness::new(HarnessOpts {
        clock: ClockMode::Real,
        services: ext::services("git"),
        ..HarnessOpts::default()
    })
    .expect("a harness")
}

fn median(mut values: Vec<Duration>) -> f64 {
    values.sort();
    values[values.len() / 2].as_secs_f64() * 1e3
}

fn git(h: &mut Harness, dir: &Path, args: &[&str]) {
    let mut call = vec![Value::from(dir.to_string_lossy().as_ref())];
    call.extend(args.iter().map(|a| Value::from(*a)));
    let out = ext::git::call(h, "git", call).expect("git runs");
    let Value::Map(map) = out else {
        panic!("a result table");
    };
    assert_eq!(map.get("code"), Some(&Value::Int(0)), "git {args:?}: {map:?}");
}

fn changed_repository(h: &mut Harness) -> PathBuf {
    let root = h.fixture().dir().join("b31-sbs");
    std::fs::create_dir_all(&root).expect("a scratch directory");
    let root = ned_platform::path::canonical(&root).expect("canonical");
    git(h, &root, &["init", "-q", "-b", "main"]);
    // Detached Git maintenance would skew the instruction count.
    git(h, &root, &["config", "maintenance.auto", "false"]);
    git(h, &root, &["config", "gc.auto", "0"]);
    let file = |n: usize, changed: bool| {
        let mut text = String::new();
        for line in 0..1000 {
            let tag = if changed && line % 10 == 5 { " changed" } else { "" };
            let _ = writeln!(text, "file {n} line {line}{tag}");
        }
        text
    };
    for n in 0..100 {
        let path = root.join(format!("file{n:03}.txt"));
        std::fs::write(&path, file(n, false)).expect("a file");
        aged(&path, COMMITTED);
    }
    git(h, &root, &["add", "-A"]);
    git(h, &root, &["commit", "-q", "-m", "Files"]);
    for n in 0..100 {
        std::fs::write(root.join(format!("file{n:03}.txt")), file(n, true)).expect("changed");
    }
    root
}

const COMMITTED: u64 = 1_600_000_000;

/// With `GIT_OPTIONAL_LOCKS=0`, Git keeps rehashing files whose mtime matches the index.
#[allow(
    clippy::disallowed_types,
    reason = "the fixture is built on the test's thread, never on the core"
)]
fn aged(path: &Path, secs: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("a file")
        .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs))
        .expect("an mtime");
}

fn actor(h: &mut Harness, root: &Path) -> RepoHandle {
    ext::git::call(h, "open", vec![Value::from(root.to_string_lossy().as_ref())]).expect("it opens");
    let service = h
        .core()
        .read(|r| r.editor().ext.get::<GitService>().cloned())
        .expect("free")
        .expect("the editor's git service");
    service
        .repos()
        .into_iter()
        .find(|r| r.paths().worktree == root)
        .expect("the actor")
}

fn version(h: &Harness, b: BufferId) -> Version {
    h.core()
        .read(|r| r.editor().buffers.get(b).expect("the buffer").version())
        .expect("free")
}

fn settled(h: &Harness) -> bool {
    h.core().read(|r| sections::settled(r.editor())).unwrap_or(false)
}

fn side_by_side(h: &Harness, b: BufferId) -> bool {
    h.core()
        .read(|r| {
            let ed = r.editor();
            ned_core::mode::named(ed, SIDE_BY_SIDE_MODE)
                .is_some_and(|m| ned_core::mode::activate::active_minors(ed, b).contains(&m))
        })
        .expect("free")
}

/// Count CPU time in core batches and task polls, excluding waits between them.
fn busy(h: &mut Harness) -> Duration {
    h.update(|cx| cx.core().stalls().busy())
}

/// Worst core batch or task poll since reset, in milliseconds.
fn worst_core(h: &mut Harness) -> f64 {
    let (batch, poll) = h.update(|cx| {
        let core = cx.core();
        let oracle = core.stalls();
        (oracle.worst_batch(), oracle.worst_poll())
    });
    batch.max(poll).as_secs_f64() * 1e3
}

fn open_diff(h: &mut Harness, root: &Path) -> BufferId {
    let repo = actor(h, root);
    let query = Query::new(
        &["diff", "HEAD", "--"],
        "Changes from HEAD to working tree",
        true,
        ("HEAD", "{worktree}"),
    );
    let b = h
        .update(|cx| diff_buffer::open_diff(cx, &repo, DiffSpec::Query(query)))
        .expect("the diff opens");
    h.wait_for(|h| shows_diff(h, b, "file099.txt"), LIMIT)
        .expect("the diff shows");
    b
}

fn shows_diff(h: &Harness, b: BufferId, expected: &str) -> bool {
    settled(h)
        && h.core()
            .read(|r| {
                let text = r.editor().buffers.get(b).expect("the buffer").text();
                let text = text.slice(0..text.len()).to_cow();
                text.contains("100 files changed") && text.contains(expected)
            })
            .expect("free")
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_side_by_side_refresh() {
    let mut h = harness();
    let root = changed_repository(&mut h);
    let b = open_diff(&mut h, &root);
    let before = version(&h, b);
    h.keys("|");
    h.wait_for(|h| version(h, b) != before && settled(h), LIMIT)
        .expect("the buffer renders");
    assert!(side_by_side(&h, b), "| shows the diff side by side");
    h.update(|cx| cx.core().stalls().reset_worst());
    let mut times = Vec::new();
    for round in 0..RUNS {
        let path = root.join("file050.txt");
        let content = std::fs::read_to_string(&path).expect("a file");
        let (_, rest) = content.split_once('\n').expect("a first line");
        let edit = format!("file 50 line 0 round {round}");
        std::fs::write(&path, format!("{edit}\n{rest}")).expect("changed");
        let before = version(&h, b);
        let start = busy(&mut h);
        h.keys("g");
        h.wait_for(|h| version(h, b) != before && shows_diff(h, b, &edit), LIMIT)
            .expect("the refresh shows this round's edit");
        times.push(busy(&mut h) - start);
    }
    assert!(side_by_side(&h, b), "the refreshes keep the sides");
    bench_report("B31", "refresh", worst_core(&mut h), "ms");
    println!(
        "side-by-side refresh, the core's whole work: {:.2} ms (median of {RUNS})",
        median(times)
    );
}
