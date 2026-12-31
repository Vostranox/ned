// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::sync::Arc;
use std::time::Duration;

use ned_base::{BatchLimits, BatchSource, CancelToken, batch_channel};
use ned_git::cli::Invocation;
use ned_git::ops::{DiffQuery, LogQuery};
use ned_git::parse::diff::DiffSet;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::{GitError, Scopes};
use support::{engine, open_fixture};

#[test]
fn a_diff_and_log_treat_brackets_in_a_file_name_literally() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("branches", "literal-paths", &engine);
    let file = "src/[id].tsx";
    let other = "src/i.tsx";
    std::fs::write(dir.join(file), "one\n").expect("the selected file");
    support::git_ok(&dir, &["add", "src"]);
    support::git_ok(&dir, &["commit", "-qm", "Add page"]);
    std::fs::write(dir.join(other), "two\n").expect("the other file");
    support::git_ok(&dir, &["add", other]);
    support::git_ok(&dir, &["commit", "-qm", "Add other page"]);
    for path in [file, other] {
        std::fs::write(dir.join(path), "changed\n").expect("edit both files");
    }
    let diff = engine
        .rt
        .block_on(repo.read(
            DiffQuery::new(["diff", "HEAD", "--", file]),
            CancelToken::detached(),
        ))
        .expect("the diff");
    assert_eq!(diff.files.len(), 1);
    assert_eq!(diff.files[0].path, RepoPath::from(file));
    let log = engine
        .rt
        .block_on(repo.read(LogQuery::new(["--follow", "--", file]), CancelToken::detached()))
        .expect("the file log");
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].subject, "Add page");
}

#[test]
fn held_back_streams_end_when_cancelled_and_never_starve_reads_or_refreshes() {
    let engine = engine(|config| config.read_cap = 1);
    let (repo, _dir) = open_fixture("demo", "stream-held", &engine);
    // Exceed two batches and the pipe buffer so the consumer blocks the producer.
    let body = "a long line of text\n".repeat(20_000);
    for path in ["README.md", "a.txt", "b.py", "src/lib.rs"] {
        std::fs::write(repo.paths().worktree.join(path), &body).unwrap();
    }
    let tight = BatchLimits {
        in_flight: 1,
        max_weight: 1,
    };
    let shared = CancelToken::detached();
    let mut sources = Vec::new();
    let mut streams = Vec::new();
    for _ in 0..2 {
        let (sink, source) = batch_channel::<DiffSet>(tight, Arc::new(|| {}));
        sources.push(source);
        streams.push(repo.stream(DiffQuery::new(["diff"]), sink, shared.clone()));
    }
    assert!(
        support::wait_until(Duration::from_secs(10), || sources
            .iter()
            .all(BatchSource::has_pending)),
        "both producers reached the consumer"
    );
    assert_eq!(engine.jobs.list().len(), 2, "both producers are still running");
    let refreshed = engine.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), repo.refreshed(Scopes::STATUS)).await
    });
    let snapshot = refreshed
        .expect("a refresh does not wait for held-back streams")
        .expect("status");
    assert_eq!(snapshot.error, None);
    let read = engine.rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            repo.run(Invocation::read(["rev-parse", "HEAD"]), CancelToken::detached()),
        )
        .await
    });
    assert!(
        read.is_ok_and(|out| out.is_ok_and(|out| out.success())),
        "nor does a read"
    );
    let first = streams.remove(0);
    first.cancel();
    let ended = engine
        .rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), first.finished()).await });
    assert_eq!(
        ended.expect("a cancelled stream ends though its consumer holds it back"),
        Err(GitError::Cancelled)
    );
    assert!(
        !shared.is_cancelled(),
        "the handle stops its own stream only, not the caller's token"
    );
    drop(sources);
    for stream in streams {
        let ended = engine
            .rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), stream.finished()).await });
        assert_eq!(
            ended.expect("the other streams end once their consumers leave"),
            Err(GitError::Cancelled)
        );
    }
}
