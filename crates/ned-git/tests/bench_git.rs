// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod support;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ned_base::budget::bench_report;
use ned_git::{ApplyArgs, PatchBuilder, RepoHandle, Scopes, WriteOp};
use support::{
    CHANGED, COMMITTED, Engine, Scratch, aged, engine, git_ok, median, no_auto_maintenance, scratch,
};

const FILES: usize = 6000;

const PER_DIR: usize = 100;

const MODIFIED: usize = 401;

const RUNS: usize = 9;

fn file(root: &Path, n: usize) -> PathBuf {
    root.join(format!("dir{:02}/file{n:04}.txt", n / PER_DIR))
}

fn big_repository(name: &str) -> Scratch {
    let root = scratch(name).subdir("big");
    std::fs::create_dir_all(&root).expect("the repository");
    git_ok(&root, &["init", "-q", "-b", "main"]);
    no_auto_maintenance(&root);
    for n in 0..FILES {
        let path = file(&root, n);
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("a directory");
        let mut text = String::new();
        for line in 0..12 {
            let _ = writeln!(text, "file {n} line {line}");
        }
        std::fs::write(&path, text).expect("a file");
        aged(&path, COMMITTED);
    }
    git_ok(&root, &["add", "-A"]);
    git_ok(&root, &["commit", "-q", "-m", "Six thousand files"]);
    for n in (0..FILES).step_by(FILES / MODIFIED).take(MODIFIED) {
        let path = file(&root, n);
        let mut text = std::fs::read_to_string(&path).expect("a file");
        text = text.replacen("line 5", "line 5 changed", 1);
        std::fs::write(&path, text).expect("changed");
        aged(&path, CHANGED);
    }
    root
}

fn open(engine: &Engine, root: &Path) -> RepoHandle {
    let repo = engine
        .rt
        .block_on(engine.service.open(root))
        .expect("the repository opens");
    for _ in 0..2 {
        let snapshot = engine
            .rt
            .block_on(repo.refreshed(Scopes::all()))
            .expect("a warm-up refresh");
        assert_eq!(snapshot.error, None);
        assert_eq!(snapshot.unstaged.files.len(), MODIFIED);
    }
    repo
}

#[test]
#[ignore = "bench: cargo xtask bench --report B20"]
fn b20_git_status() {
    let root = big_repository("bench-status");
    let engine = engine(|_| {});
    let repo = open(&engine, &root);
    let shown = repo.interest(Scopes::STATUS_BUFFER);
    let mut samples = Vec::new();
    for _ in 0..RUNS {
        let began = Instant::now();
        let snapshot = engine
            .rt
            .block_on(repo.refreshed(Scopes::all()))
            .expect("a refresh");
        samples.push(began.elapsed().as_secs_f64() * 1e3);
        assert_eq!(snapshot.error, None);
        assert_eq!(snapshot.status.entries.len(), MODIFIED);
    }
    println!("full refresh of {FILES} files, {MODIFIED} modified: {samples:.2?} ms");
    bench_report("B20", "git_status", median(samples), "ms");
    drop((shown, repo, engine));
    remove(&root);
}

/// Time through snapshot publication because the write can finish before the view updates.
fn reconciled(engine: &Engine, repo: &RepoHandle, op: WriteOp) -> Duration {
    let began = Instant::now();
    let outcome = engine.rt.block_on(repo.write(op)).expect("applied");
    engine
        .rt
        .block_on(wait_for_write(repo, outcome.write, Duration::from_secs(30)));
    began.elapsed()
}

async fn wait_for_write(repo: &RepoHandle, write: u64, limit: Duration) {
    let mut events = repo.subscribe();
    tokio::time::timeout(limit, async {
        loop {
            let snapshot = repo.snapshot();
            assert_eq!(snapshot.error, None);
            if snapshot.writes >= write {
                break;
            }
            if let Err(tokio::sync::broadcast::error::RecvError::Closed) = events.recv().await {
                panic!("repository closed before reconciling write {write}");
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for the snapshot to reflect write {write}"));
}

#[test]
#[ignore = "bench: cargo xtask bench --report B20"]
fn b20_stage_reconciled() {
    let root = big_repository("bench-stage");
    let engine = engine(|_| {});
    let repo = open(&engine, &root);
    let shown = repo.interest(Scopes::STATUS_BUFFER);
    let mut samples = Vec::new();
    for run in 0..RUNS {
        let snapshot = repo.snapshot();
        let index = run % snapshot.unstaged.files.len();
        let path = snapshot.unstaged.files[index].path.clone();
        let patch = PatchBuilder::new(&snapshot.unstaged)
            .hunk(index, 0, false)
            .expect("a hunk");
        let op = WriteOp::apply(patch, ApplyArgs::stage()).expect("a stage");
        samples.push(reconciled(&engine, &repo, op).as_secs_f64() * 1e3);
        let snapshot = repo.snapshot();
        let staged = snapshot.staged.file(&path).expect("the hunk is staged").0;
        let patch = PatchBuilder::new(&snapshot.staged)
            .hunk(staged, 0, true)
            .expect("the staged hunk");
        let back = WriteOp::apply(patch, ApplyArgs::unstage()).expect("an unstage");
        reconciled(&engine, &repo, back);
    }
    println!("stage one hunk until reconciled: {samples:.2?} ms");
    bench_report("B20", "stage_reconciled", median(samples), "ms");
    drop((shown, repo, engine));
    remove(&root);
}

/// Drop the actor and watches first. A Git process still shutting down can briefly recreate files.
fn remove(root: &Path) {
    let Some(dir) = root.parent() else {
        return;
    };
    for _ in 0..40 {
        if std::fs::remove_dir_all(dir).is_ok() || !dir.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
