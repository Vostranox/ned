// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use ned_base::CancelToken;
use ned_git::blobs::BlobCache;
use ned_git::cli::Invocation;
use ned_git::diff_model::{DiffModel, DiffModels, DiffSource};
use ned_git::parse::diff;
use ned_git::{RepoHandle, Scopes};
use support::{Engine, Scratch, engine, git_ok, open_fixture, wait_until};

fn demo(name: &str, engine: &Engine) -> (RepoHandle, Scratch) {
    let (repo, dir) = open_fixture("demo", name, engine);
    settle(engine, &repo);
    (repo, dir)
}

/// Let the opening refresh finish so its Git calls stay out of the query count.
fn settle(engine: &Engine, repo: &RepoHandle) {
    assert!(
        wait_until(Duration::from_secs(10), || engine.rt.block_on(repo.is_idle())),
        "the actor goes idle"
    );
}

fn filled(model: &DiffModel) {
    assert!(
        wait_until(Duration::from_secs(10), || model.progress().done),
        "the model is filled"
    );
    assert_eq!(model.error(), None);
}

fn args(list: &[&str]) -> Arc<[OsString]> {
    list.iter().map(OsString::from).collect()
}

#[test]
fn killing_a_diff_blocks_a_refs_refresh_before_the_model_drains() {
    let engine = engine(|_| {});
    let (repo, dir) = demo("model-stop", &engine);
    // Hold the consumer on its own runtime. Each file fills a batch, so
    // the Git producer blocks until the process log offers a stop token.
    let consumer = support::driven_runtime();
    let models = DiffModels::new(consumer.handle().clone());
    let body = "x".repeat(ned_base::BatchLimits::BYTES.max_weight + 1);
    for path in ["README.md", "a.txt", "b.py", "src/lib.rs"] {
        std::fs::write(dir.join(path), &body).expect("a full batch");
    }
    let before = repo.snapshot().refreshed(Scopes::REFS);
    let model = models.query(&repo, before, args(&["diff", "HEAD"]), true);
    let diff_job = || {
        repo.internal_jobs()
            .into_iter()
            .find(|job| job.operation.starts_with("diff"))
    };
    assert!(wait_until(Duration::from_secs(10), || diff_job().is_some()));
    diff_job().expect("the blocked stream").stop.cancel();
    let refs = engine.rt.block_on(repo.refreshed(Scopes::REFS)).expect("refs");
    let after = refs.refreshed(Scopes::REFS);
    assert!(after > before);
    assert!(!model.progress().done);
    assert!(!model.needs_refresh(after, true));
    consumer.block_on(async {
        let mut updates = model.subscribe();
        let progress = tokio::time::timeout(Duration::from_secs(10), updates.wait_for(|p| p.done))
            .await
            .expect("the consumer drains")
            .expect("final progress");
        assert!(progress.cancelled);
    });
    assert!(!model.needs_refresh(after, true));
}

#[test]
fn one_git_process_per_query_however_many_views_ask() {
    let engine = engine(|_| {});
    let (repo, _dir) = demo("model-once", &engine);
    let models = DiffModels::new(engine.rt.handle().clone());
    let before = repo.stats().git_calls;
    let generation = repo.snapshot().generation;
    let first = models.query(&repo, generation, args(&["diff", "HEAD"]), true);
    let second = models.query(&repo, generation, args(&["diff", "HEAD"]), true);
    assert!(Arc::ptr_eq(&first, &second), "both views read the same model");
    filled(&first);
    settle(&engine, &repo);
    assert_eq!(repo.stats().git_calls - before, 1, "one git process");
    let paths: Vec<String> = first.files().iter().map(|f| f.diff().path.to_string()).collect();
    assert_eq!(paths, ["a.txt", "b.py"]);
    let file_a = first.file(0).expect("a.txt");
    let file_b = second.file(0).expect("a.txt");
    let rows = file_a.rows(0).expect("a.txt's first hunk");
    let numbered: Vec<(Option<u32>, Option<u32>)> = rows.rows.iter().map(|r| (r.old, r.new)).collect();
    assert_eq!(numbered[2], (Some(3), None), "line 3 removed");
    assert_eq!(numbered[3], (None, Some(3)), "line 3 added");

    let refined = file_a.refinement(0).expect("a hunk");
    assert!(Arc::ptr_eq(&refined, &file_b.refinement(0).expect("a hunk")));
    assert!(refined.lines[2].is_empty(), "the removed `line 3` lost no word");
    assert_eq!(
        refined.lines[3].to_vec(),
        vec![6..14],
        "` changed` on the added line, after `line 3`"
    );
    let aligned = file_a.alignment(0).expect("a hunk");
    assert!(Arc::ptr_eq(&aligned, &file_b.alignment(0).expect("a hunk")));
    assert_eq!(aligned.rows.len(), 6, "the change pairs its two lines on one row");
    assert!(
        file_b.refinement_if_ready(0).is_some(),
        "the second view finds it ready"
    );
}

#[test]
fn a_gitlink_does_not_open_a_commit_as_file_contents() {
    let engine = engine(|_| {});
    let (repo, dir) = demo("model-gitlink", &engine);
    let commit = git_ok(&dir, &["rev-parse", "HEAD"]);
    git_ok(
        &dir,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000",
            commit.trim(),
            "sub",
        ],
    );
    let models = DiffModels::new(engine.rt.handle().clone());
    let query = args(&["diff", "--cached", "--", "sub"]);
    let model = models.query(&repo, repo.snapshot().generation, query, false);
    filled(&model);
    let file = model.file(0).expect("gitlink");
    let blobs = BlobCache::shared(&repo);
    let text = engine
        .rt
        .block_on(file.stored_side(&blobs, true, CancelToken::detached()))
        .expect("lookup");
    assert!(text.is_none(), "a commit is not a blob");
    assert_eq!(blobs.objects_asked(), 0);
}

#[test]
fn a_cut_diff_lists_both_files_and_reads_the_second_only_when_opened() {
    let engine = engine(|_| {});
    let (repo, _dir) = demo("model-limited", &engine);
    let snapshot = engine
        .rt
        .block_on(repo.refreshed(Scopes::STATUS | Scopes::UNSTAGED | Scopes::STAGED))
        .expect("status");
    let models = DiffModels::new(engine.rt.handle().clone());
    let inv = Invocation::read(["diff", "--no-prefix"]).limit(48);
    let out = engine
        .rt
        .block_on(repo.run(inv, CancelToken::detached()))
        .expect("diff");
    assert!(out.truncated);
    let mut set = diff::captured(&out.stdout, out.truncated);
    set.add_status(&snapshot.status, false);
    assert_eq!(set.files.len(), 2);
    assert!(set.files.iter().all(diff::FileDiff::is_deferred));
    let model = models.of_set(
        &repo.paths().worktree,
        snapshot.generation,
        DiffSource::Unstaged,
        &set,
    );
    let second = model.file(1).expect("second file");
    assert_eq!(second.diff().path.to_string(), "b.py");
    engine
        .rt
        .block_on(model.load_file(&repo, 1, CancelToken::detached()))
        .expect("open");
    assert!(model.file(0).expect("first file").diff().is_deferred());
    assert_eq!(
        model.file(1).expect("loaded file").diff(),
        &snapshot.unstaged.files[1]
    );
    let inv = Invocation::read(["diff", "--cached", "--no-prefix"]).limit(48);
    let out = engine
        .rt
        .block_on(repo.run(inv, CancelToken::detached()))
        .expect("staged diff");
    assert!(out.truncated);
    let mut set = diff::captured(&out.stdout, out.truncated);
    set.add_status(&snapshot.status, true);
    assert_eq!(set.files.len(), 1);
    assert_eq!(set.files[0].path.to_string(), "b.py");
    assert!(set.files[0].is_deferred());
    let staged = models.of_set(
        &repo.paths().worktree,
        snapshot.generation,
        DiffSource::Staged,
        &set,
    );
    engine
        .rt
        .block_on(staged.load_file(&repo, 0, CancelToken::detached()))
        .expect("open staged");
    assert_eq!(
        staged.file(0).expect("loaded file").diff(),
        &snapshot.staged.files[0]
    );
}
