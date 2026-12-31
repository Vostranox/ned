// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only checkpoint creation counts toward B23. The diff timing includes another snapshot.
#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod support;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ned_base::CancelToken;
use ned_base::budget::bench_report;
use support::{COMMITTED, Engine, Scratch, aged, engine, git_ok, median, no_auto_maintenance, scratch};

const FILES: usize = 3037;

const PER_DIR: usize = 100;

const RUNS: usize = 9;

const WARM_UPS: usize = 2;

fn file(root: &Path, n: usize) -> PathBuf {
    root.join(format!("dir{:02}/file{n:04}.rs", n / PER_DIR))
}

fn worktree(name: &str) -> Scratch {
    let root = scratch(name).subdir("tree");
    for n in 0..FILES {
        let path = file(&root, n);
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("a directory");
        let mut text = String::new();
        for line in 0..40 {
            let _ = writeln!(text, "fn item_{n}_{line}() -> u32 {{ {line} }}");
        }
        std::fs::write(&path, text).expect("a file");
        aged(&path, COMMITTED);
    }
    git_ok(&root, &["init", "-q", "-b", "main"]);
    no_auto_maintenance(&root);
    git_ok(&root, &["add", "-A"]);
    git_ok(&root, &["commit", "-q", "-m", "Three thousand files"]);
    root
}

fn touch(root: &Path, n: usize, run: usize) {
    let path = file(root, n);
    let mut text = std::fs::read_to_string(&path).expect("a file");
    let _ = writeln!(text, "// turn {run}");
    std::fs::write(path, text).expect("changed");
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

#[test]
#[ignore = "bench: cargo xtask bench --report B23"]
fn b23_checkpoint() {
    let root = worktree("bench-checkpoint");
    let engine: Engine = engine(|_| {});
    let repo = engine
        .rt
        .block_on(engine.service.open(&root))
        .expect("the repository opens");
    let checkpoints = repo.checkpoints();
    let mut samples = Vec::new();
    let mut diffs = Vec::new();
    for run in 0..WARM_UPS + RUNS {
        touch(&root, (run * 337) % FILES, run);
        let began = Instant::now();
        let taken = engine
            .rt
            .block_on(checkpoints.create("bench", &format!("turn {run}"), CancelToken::detached()))
            .expect("a checkpoint");
        let took = began.elapsed();
        touch(&root, (run * 337 + 1) % FILES, run);
        let began = Instant::now();
        let diff = engine
            .rt
            .block_on(checkpoints.diff_since(&taken.at, CancelToken::detached()))
            .expect("the diff");
        assert_eq!(diff.files.len(), 1);
        if run >= WARM_UPS {
            samples.push(ms(took));
            diffs.push(ms(began.elapsed()));
        }
    }
    println!("checkpoint of {FILES} files: {samples:.2?} ms; snapshot + diff since: {diffs:.2?} ms");
    bench_report("B23", "checkpoint", median(samples), "ms");
}
