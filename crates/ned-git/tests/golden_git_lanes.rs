// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ned_base::CancelToken;
use ned_git::cli::{Input, Invocation};
use ned_git::ops::{DiffQuery, LogQuery};
use ned_git::parse::progress::ProgressEvent;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::repo::class::Classes;
use ned_git::{Editor, EditorSession, GitError, NetworkOp, RepoHandle, Scopes, WriteOp};
use ned_platform::test_tools::{GitHook, git_wrapper};
use ned_platform::watch::{Depth, FsBatch, WatchSpec};
use parking_lot::Mutex;
use support::{Engine, engine, fixture, git_ok, open_fixture, scratch, testdata, wait_until};

fn config_add(n: usize) -> WriteOp {
    WriteOp::raw(Invocation::new(
        Classes::CONFIG,
        ["config", "--add", "test.order", &n.to_string()],
    ))
}

#[test]
fn a_linked_worktree_retries_the_shared_config_lock() {
    let engine = engine(|_| {});
    let (_, dir) = open_fixture("changes", "lanes-linked", &engine);
    git_ok(&dir, &["worktree", "add", "-qb", "linked", "../linked"]);
    let repo = engine
        .rt
        .block_on(engine.service.open(&dir.with_file_name("linked")))
        .expect("linked");
    let mut events = repo.subscribe();
    let lock = repo.paths().common_dir.join("config.lock");
    std::fs::File::create_new(&lock).expect("hold shared config");
    let writer = engine.rt.spawn(async move { repo.write(config_add(1)).await });
    let busy = support::wait_for_busy(&engine, &mut events);
    std::fs::remove_file(&lock).expect("release");
    engine
        .rt
        .block_on(writer)
        .expect("joined")
        .expect("retry succeeds");
    assert_eq!(busy, lock);
    assert_eq!(git_ok(&dir, &["config", "test.order"]), "1\n");
}

#[test]
fn moving_a_checkout_stops_a_lock_retry_and_the_next_queued_write() {
    // The runtime stays still between the busy event and resuming the two writes.
    let engine = support::engine_on(support::driven_runtime(), |_| {});
    let (_, dir) = open_fixture("changes", "lanes-move", &engine);
    git_ok(&dir, &["worktree", "add", "-qb", "first", "../linked"]);
    let old = dir.with_file_name("linked");
    let repo = engine.rt.block_on(engine.service.open(&old)).unwrap();
    let lock = repo.paths().git_dir.join("index.lock");
    std::fs::File::create_new(&lock).unwrap();
    let mut events = repo.subscribe();
    let retrying = repo.clone();
    let remove = |path: &str| {
        WriteOp::raw(Invocation::new(
            Classes::INDEX | Classes::WORKTREE,
            ["rm", "--", path],
        ))
    };
    let first = engine
        .rt
        .spawn(async move { retrying.write(remove("a.txt")).await });
    assert_eq!(support::wait_for_busy(&engine, &mut events), lock);
    engine.rt.block_on(async {
        let mut second = std::pin::pin!(repo.write(remove("README.md")));
        assert!(futures_util::poll!(&mut second).is_pending());
        std::fs::remove_file(lock).unwrap();
        git_ok(&dir, &["worktree", "move", "../linked", "../moved"]);
        engine.service.worktree_moved(repo.paths());
        git_ok(&dir, &["worktree", "add", "-qb", "second", "../linked"]);
        assert_eq!(first.await.unwrap(), Err(GitError::Closed));
        assert_eq!(second.await, Err(GitError::Closed));
    });
    assert!(old.join("a.txt").exists() && old.join("README.md").exists());
}

#[test]
fn a_locked_branch_deletion_does_not_retry_against_a_replacement_tip() {
    let bin = scratch("branch-replaced");
    let replace = r#"case " $* " in
  *" branch --delete --force -- topic "*)
    common=$(git rev-parse --path-format=absolute --git-common-dir)
    if test -f "$common/refs/heads/topic.lock"; then
        git "$@" && exit 2
        mv "$common/refs/heads/topic.lock" "$common/refs/heads/topic" || exit 3
        exit 1
    fi ;;
esac"#;
    let engine = engine(|cfg| cfg.git = git_wrapper(&bin.join("git-branch"), GitHook::Before(replace)));
    let (_, dir) = open_fixture("demo", "branch-lock", &engine);
    git_ok(&dir, &["branch", "topic", "HEAD"]);
    git_ok(&dir, &["worktree", "add", "-qb", "linked", "../linked"]);
    let repo = engine
        .rt
        .block_on(engine.service.open(&dir.with_file_name("linked")))
        .unwrap();
    let tip = git_ok(&dir, &["rev-parse", "feature/x"]);
    std::fs::write(repo.paths().common_dir.join("refs/heads/topic.lock"), &tip).unwrap();
    let inv = Invocation::new(
        Classes::REFS | Classes::CONFIG,
        ["branch", "--delete", "--force", "--", "topic"],
    );
    let err = engine
        .rt
        .block_on(repo.write(WriteOp::raw(inv)))
        .expect_err("the first attempt was locked");
    assert!(matches!(err, GitError::Failed { .. }), "{err:?}");
    assert_eq!(git_ok(&dir, &["rev-parse", "topic"]), tip);
}

#[test]
fn a_held_index_lock_is_retried_with_busy_events_and_never_removed() {
    let engine = engine(|config| config.lock_retry = Duration::from_millis(1500));
    let (repo, dir) = open_fixture("changes", "lanes-busy", &engine);
    // Git reports the physical path even if the other writer used a different spelling.
    let lock = dir.join("src/../.git/index.lock");
    let mut events = repo.subscribe();

    std::fs::write(&lock, b"").expect("another process's lock");
    let stage = {
        let repo = repo.clone();
        engine
            .rt
            .spawn(async move { repo.write(WriteOp::stage(&[RepoPath::from("a.txt")])).await })
    };
    let busy = support::wait_for_busy(&engine, &mut events);
    assert!(lock.exists(), "ned never removes a lock");
    std::fs::remove_file(&lock).expect("the other process ends");
    let staged = engine.rt.block_on(stage).expect("joined");
    staged.expect("the write succeeds once the lock is gone");
    assert!(git_ok(&dir, &["diff", "--cached", "--name-only"]).contains("a.txt"));
    assert_eq!(busy, repo.paths().git_dir.join("index.lock"));

    std::fs::write(&lock, b"").expect("a lock held for good");
    let refused = engine
        .rt
        .block_on(repo.write(WriteOp::unstage(&[RepoPath::from("a.txt")], false)));
    assert!(
        matches!(&refused, Err(GitError::Busy { lock: held }) if held.ends_with("index.lock")),
        "{refused:?}"
    );
    assert!(lock.exists(), "the lock is still there after the retries");
    std::fs::remove_file(&lock).expect("cleaned up");
}

#[test]
fn a_write_that_waited_for_the_index_lock_checks_head_again() {
    // After Busy, keep the retry from reading HEAD until update-ref has finished.
    let engine = support::engine_on(support::driven_runtime(), |_| {});
    let (repo, dir) = open_fixture("changes", "lanes-head-moved", &engine);
    git_ok(&dir, &["add", "a.txt"]);
    let oid = |rev: &str| git_ok(&dir, &["rev-parse", rev]).trim().to_owned();
    let (base, staged) = (oid("HEAD:a.txt"), oid(":a.txt"));
    assert_ne!(base, staged);
    let tree = git_ok(&dir, &["write-tree"]);
    let commit = git_ok(&dir, &["commit-tree", "-p", "HEAD", "-m", "staged", tree.trim()]);
    let write = |args: &[&str], head: Option<&str>| {
        let op = WriteOp::raw(Invocation::new(Classes::INDEX, args));
        op.expecting_head(Path::new("a.txt"), head.map(Into::into))
    };
    let old = ["update-index", "--cacheinfo", "100644", &base, "a.txt"];

    let lock = repo.paths().git_dir.join("index.lock");
    let mut events = repo.subscribe();
    std::fs::File::create_new(&lock).expect("hold the index");
    let (waiting, op) = (repo.clone(), write(&old, Some(&base)));
    let unstage = engine.rt.spawn(async move { waiting.write(op).await });
    assert_eq!(support::wait_for_busy(&engine, &mut events), lock);
    git_ok(&dir, &["update-ref", "HEAD", commit.trim()]);
    std::fs::remove_file(&lock).expect("release the index");
    let refused = engine.rt.block_on(unstage).expect("joined");
    assert_eq!(refused.expect_err("HEAD moved"), GitError::HeadMoved);
    assert_eq!(oid(":a.txt"), staged, "the index is as committed");

    // `None` means HEAD must lack the path.
    let remove = ["update-index", "--force-remove", "--", "a.txt"];
    let refused = engine.rt.block_on(repo.write(write(&remove, None)));
    assert_eq!(refused.expect_err("HEAD has the file"), GitError::HeadMoved);
    let written = engine.rt.block_on(repo.write(write(&old, Some(&staged))));
    written.expect("HEAD holds the blob");
    assert_eq!(oid(":a.txt"), base);
}

#[test]
fn a_quiet_stash_warns_without_replaying_when_cleanup_hits_a_lock() {
    let engine = engine(|config| config.lock_retry = Duration::ZERO);
    let (repo, dir) = open_fixture("changes", "stash-cleanup", &engine);
    // Take the lock only after the new stash has been published.
    support::install_hook(
        &dir,
        "reference-transaction",
        "#!/bin/sh\nif test \"$1\" = committed && grep -q ' refs/stash$'; then : > .git/index.lock; fi\n",
    );
    let push = |name| WriteOp::stash_push(&["-q".into()], Some(&[RepoPath::from(name)]));
    let err = engine
        .rt
        .block_on(repo.write(push("a.txt")))
        .expect_err("cleanup locked");
    let GitError::Failed {
        message,
        stdout,
        stderr,
        ..
    } = err
    else {
        panic!("a saved stash must not be retried as a busy repository: {err}");
    };
    assert!(stdout.is_empty(), "quiet Git did not announce the save");
    assert!(
        message.contains("may have saved a stash") && message.contains("index.lock"),
        "{message}"
    );
    assert!(String::from_utf8_lossy(&stderr).contains("index.lock"));
    let saved = git_ok(&dir, &["rev-parse", "refs/stash"]);
    assert_eq!(
        git_ok(&dir, &["show", "refs/stash:a.txt"]),
        std::fs::read_to_string(dir.join("a.txt")).expect("worktree change")
    );

    // The same lock now blocks the save before Git can publish a stash.
    let err = engine
        .rt
        .block_on(repo.write(push("b.py")))
        .expect_err("index locked");
    assert!(!err.to_string().contains("may have saved a stash"), "{err}");
    assert_eq!(git_ok(&dir, &["rev-parse", "refs/stash"]), saved);
}

#[test]
fn another_worktrees_push_does_not_confirm_our_stash() {
    let bin = scratch("linked-stash-bin");
    // The other worktree publishes between our initial tip read and our failed push.
    let other = r#"case " $* " in
        *" stash push "*)
            echo attempt >> .git/attempts
            git -C ../other stash push -q -m theirs -- a.txt || exit 1
            : > .git/index.lock ;;
    esac"#;
    let engine = engine(|config| config.git = git_wrapper(&bin.join("wrap"), GitHook::Before(other)));
    let (repo, dir) = open_fixture("changes", "linked-stash", &engine);
    git_ok(&dir, &["worktree", "add", "-q", "--detach", "../other"]);
    std::fs::write(dir.join("../other/a.txt"), "theirs\n").unwrap();
    let ours = std::fs::read(dir.join("a.txt")).unwrap();
    let push = WriteOp::stash_push(&["-q".into()], Some(&[RepoPath::from("a.txt")]));
    let err = engine.rt.block_on(repo.write(push)).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("may have saved a stash"), "{message}");
    assert!(
        message.contains("before retrying or discarding changes"),
        "{message}"
    );
    assert!(!message.contains("Stash saved"), "{message}");
    assert_eq!(std::fs::read(dir.join(".git/attempts")).unwrap(), b"attempt\n");
    assert_eq!(git_ok(&dir, &["show", "refs/stash:a.txt"]), "theirs\n");
    assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), ours);
}

#[test]
fn stopping_a_quiet_stash_after_publication_keeps_output_and_lock_advice() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "stop-stash", &engine);
    support::install_hook(
        &dir,
        "reference-transaction",
        r#"#!/bin/sh
if test "$1" = committed && grep -q ' refs/stash$'; then
    : > .git/index.lock
    echo published >&2
    exec sleep 60
fi
"#,
    );
    let push = WriteOp::stash_push(&["-q".into()], Some(&[RepoPath::from("a.txt")]));
    let mut activity = push.invocation().observe();
    let stop = CancelToken::detached();
    let err = engine.rt.block_on(async {
        let mut write = std::pin::pin!(repo.write_cancellable(push, stop.clone()));
        tokio::select! {
            done = &mut write => panic!("the hook did not hold the push: {done:?}"),
            ready = activity.wait_for(|state| String::from_utf8_lossy(&state.tail()).contains("published")) => {
                drop(ready.unwrap());
                stop.cancel();
            }
        }
        write.await.unwrap_err()
    });
    let GitError::Stopped {
        locks: Some(advice),
        stderr,
        ..
    } = err
    else {
        panic!("expected stash recovery advice: {err:?}");
    };
    assert!(String::from_utf8_lossy(&stderr).contains("published"));
    assert!(
        advice.contains("may have saved a stash") && advice.contains("index.lock"),
        "{advice}"
    );
    assert_eq!(git_ok(&dir, &["stash", "list"]).lines().count(), 1);
}

#[test]
fn a_large_git_environment_can_make_a_stash_unsafe_before_publication() {
    let Some(limit) = ned_platform::proc::posix_arg_max() else {
        return;
    };
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "stash-environment", &engine);
    let mut files = vec![RepoPath::from("a.txt")];
    files.extend((0..limit / 512).map(|n| RepoPath::from(format!("path-{n:195}").as_str())));
    let op = WriteOp::stash_push(&[], Some(&files));
    assert!(matches!(op.invocation().stdin(), Input::Bytes(_)));
    // The initial push fits. Its cleanup would add roughly 40% of ARG_MAX.
    for n in 0..32 {
        engine
            .env
            .set_user_var(format!("BUILD_VAR_{n}"), Some("x".repeat(limit / 48).into()));
    }
    let err = engine.rt.block_on(repo.write(op)).unwrap_err();
    assert!(err.to_string().contains("Select fewer files"), "{err}");
    assert_eq!(repo.stats().writes, 0);
    assert!(git_ok(&dir, &["stash", "list"]).is_empty());
}

#[test]
fn an_oversized_stash_selection_never_starts_a_write() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "stash-oversized", &engine);
    let mut files = vec![RepoPath::from("a.txt")];
    let limit = ned_platform::proc::posix_arg_max().unwrap_or(32_767);
    files.extend((0..=limit / 180).map(|n| RepoPath::from(format!("generated/{n:180}.txt").as_str())));
    let index = git_ok(&dir, &["ls-files", "--stage"]);
    let changes = git_ok(&dir, &["diff"]);
    let writes = repo.stats().writes;
    let op = WriteOp::stash_push(&["-u".into()], Some(&files));
    let err = engine.rt.block_on(repo.write(op)).expect_err("too many paths");
    assert!(err.to_string().contains("Select fewer files"), "{err}");
    assert_eq!(repo.stats().writes, writes);
    assert!(git_ok(&dir, &["stash", "list"]).is_empty());
    assert_eq!(git_ok(&dir, &["ls-files", "--stage"]), index);
    assert_eq!(git_ok(&dir, &["diff"]), changes);
    engine
        .rt
        .block_on(repo.write(WriteOp::stash_push(&[], Some(&files[..1]))))
        .expect("smaller selection");
    assert!(git_ok(&dir, &["diff", "--", "a.txt"]).is_empty());
}

#[test]
fn reads_never_create_index_lock() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("demo", "lanes-reads", &engine);
    // Unchanged contents, with mtimes outside the index's own second.
    for file in ["README.md", "src/lib.rs", "b.py"] {
        support::aged(&dir.join(file), support::CHANGED);
    }
    let changes: Arc<Mutex<Vec<FsBatch>>> = Arc::default();
    let sink = Arc::clone(&changes);
    let git_dir = &repo.paths().git_dir;
    let _watch = engine.watch.subscribe(
        WatchSpec {
            root: git_dir.clone(),
            depth: Depth::Dir,
            filter: None,
            debounce: Duration::from_millis(20),
            max_latency: Duration::from_millis(100),
        },
        Arc::new(move |batch| sink.lock().push(batch)),
    );
    assert!(
        wait_until(Duration::from_secs(5), || !changes.lock().is_empty()),
        "the watch is in place"
    );
    changes.lock().clear();
    let index = git_dir.join("index");
    let before = std::fs::metadata(&index).expect("the index");
    let _shown = repo.interest(Scopes::STATUS_BUFFER);
    for _ in 0..3 {
        let snapshot = engine
            .rt
            .block_on(repo.refreshed(Scopes::all()))
            .expect("a refresh");
        assert_eq!(snapshot.error, None);
        let c = CancelToken::detached();
        let (diff, log, status) = engine.rt.block_on(async {
            tokio::join!(
                repo.read(DiffQuery::new(["diff"]), c.clone()),
                repo.read(LogQuery::new(["-n5"]), c.clone()),
                repo.run(
                    Invocation::new(Classes::READ_INDEX, ["status", "--porcelain=v2"]),
                    c.clone()
                ),
            )
        });
        diff.expect("a diff");
        assert_eq!(log.expect("a log").len(), 3, "the demo has three commits");
        assert!(status.expect("a status").success());
    }
    // Wait for the same watch to report a change made after every read.
    let marker = git_dir.join("reads-finished");
    std::fs::write(&marker, "").expect("mark the last read");
    engine.watch.flush();
    assert!(
        wait_until(Duration::from_secs(5), || changes.lock().iter().any(|batch| {
            batch.changes.iter().any(|change| change.path == marker)
        })),
        "the watch reported the marker after the reads"
    );
    let after = std::fs::metadata(&index).expect("the index");
    let lock = git_dir.join("index.lock");
    let touched: Vec<PathBuf> = changes
        .lock()
        .iter()
        .flat_map(|b| b.changes.iter().map(|c| c.path.clone()))
        .filter(|p| *p == lock || *p == index)
        .collect();
    assert!(touched.is_empty(), "reads touched {touched:?}");
    assert_eq!(
        after.modified().ok(),
        before.modified().ok(),
        "the index was not rewritten"
    );
    assert_eq!(after.len(), before.len());
    let refused = engine
        .rt
        .block_on(repo.run(config_add(0).invocation().clone(), CancelToken::detached()));
    assert!(refused.is_err(), "run takes reads only");
}

/// Git's own diagnostics can quote the editor command containing the protocol marker.
fn protocol_in(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr)
        .lines()
        .any(|line| line.starts_with("NED-EDITOR: "))
}

type EditedWrite = (
    tokio::task::JoinHandle<Result<ned_git::WriteOutcome, GitError>>,
    EditorSession,
);

fn start_commit(engine: &Engine, repo: &RepoHandle, args: &[&str]) -> EditedWrite {
    let (op, editor) = WriteOp::commit(args, Editor::Sleeping);
    let task = {
        let repo = repo.clone();
        engine.rt.spawn(async move { repo.write(op).await })
    };
    let session = engine
        .rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(10), editor.opened()).await })
        .expect("the editor opens in time")
        .expect("the editor opens");
    (task, session)
}

#[test]
fn a_commit_leaves_the_write_lane_while_its_message_is_edited() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "lanes-editor", &engine);
    assert_eq!(git_ok(&dir, &["diff", "--cached", "--name-only"]), "b.py\n");
    let (commit, session) = start_commit(&engine, &repo, &[]);
    assert!(
        session.file().ends_with("COMMIT_EDITMSG"),
        "{}",
        session.file().display()
    );
    assert!(
        !dir.join(".git/index.lock").exists(),
        "plain commit releases the index"
    );
    let staged = engine.rt.block_on(async {
        let stage = repo.write(WriteOp::stage(&[RepoPath::from("a.txt")]));
        tokio::time::timeout(Duration::from_secs(10), stage).await
    });
    staged
        .unwrap_or_else(|_| {
            panic!(
                "staging while editing timed out, live jobs: {:?}",
                engine.jobs.list()
            )
        })
        .expect("staged");
    assert!(
        repo.internal_jobs().iter().any(|job| {
            let state = job.activity.borrow();
            job.name.starts_with("commit") && state.editing && state.released_lane
        }),
        "opening the process list while editing still shows the commit"
    );
    assert!(!commit.is_finished(), "the commit still waits for its message");
    let preview = session
        .index_tree
        .clone()
        .expect("Git supplied the prepared index");
    assert_eq!(git_ok(&dir, &["diff", "--name-only", "HEAD", &preview]), "b.py\n");
    std::fs::write(session.file(), "Edited message\n").expect("the message");
    session.finish(true).expect("finished");
    let committed = engine.rt.block_on(commit).expect("joined").expect("committed");
    assert!(committed.output.success());
    assert!(
        !protocol_in(&committed.output.stderr),
        "the editor's line is left out"
    );
    assert_eq!(git_ok(&dir, &["log", "-1", "--format=%s"]), "Edited message\n");
    assert_eq!(git_ok(&dir, &["rev-parse", "HEAD^{tree}"]).trim(), preview);
    assert_eq!(git_ok(&dir, &["diff", "--name-only", "HEAD^", "HEAD"]), "b.py\n");
    assert_eq!(
        git_ok(&dir, &["diff", "--cached", "--name-only"]),
        "a.txt\n",
        "a.txt stayed staged"
    );

    let (cancelled, session) = start_commit(&engine, &repo, &["--amend"]);
    session.finish(false).expect("cancelled");
    let refused = engine.rt.block_on(cancelled).expect("joined");
    let Err(GitError::EditCancelled { status, stderr, .. }) = &refused else {
        panic!("the user cancelled: {refused:?}");
    };
    assert_eq!(*status, ned_proc::ExitStatus::Code(1));
    assert!(!protocol_in(stderr), "the editor's lines are left out");
    let stderr = String::from_utf8_lossy(stderr);
    assert!(
        stderr.contains("problem with the editor"),
        "git's own words stay: {stderr}"
    );
    assert_eq!(git_ok(&dir, &["log", "-1", "--format=%s"]), "Edited message\n");
}

#[test]
fn a_commit_whose_session_nobody_takes_aborts_and_frees_the_lane() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "lanes-editor-dropped", &engine);
    let head = git_ok(&dir, &["rev-parse", "HEAD"]);
    let (op, editor) = WriteOp::commit(&["--all"], Editor::Sleeping);
    drop(editor);
    let committed = engine
        .rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(10), repo.write(op)).await })
        .expect("the commit ends instead of waiting for an editor nobody sees");
    let Err(GitError::Failed { stderr, .. }) = &committed else {
        panic!("an editor nobody sees fails, the user cancelled nothing: {committed:?}");
    };
    assert!(!protocol_in(stderr));
    assert!(!dir.join(".git/index.lock").exists(), "git let go of index.lock");
    assert_eq!(
        git_ok(&dir, &["rev-parse", "HEAD"]),
        head,
        "nothing was committed"
    );
    let staged = engine.rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(10),
            repo.write(WriteOp::stage(&[RepoPath::from("a.txt")])),
        )
        .await
    });
    staged.expect("the Write lane is free").expect("staged");
}

fn assert_queued_behind_commit(repo: &RepoHandle, command: &str) {
    assert!(
        wait_until(Duration::from_secs(10), || {
            let jobs = repo.internal_jobs();
            jobs.iter().any(|job| job.queued && job.name.starts_with(command))
                && jobs.iter().any(|job| {
                    let state = job.activity.borrow();
                    job.name.starts_with("commit") && state.editing && !state.released_lane
                })
        }),
        "{command} must queue while the commit message is open: {:?}",
        repo.internal_jobs()
    );
}

#[test]
fn a_commit_holding_index_lock_keeps_the_write_lane_until_it_ends() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "lanes-editor-keeps", &engine);
    // `-av` is `--all --verbose`: git holds index.lock while the message is edited.
    let (committed, session) = start_commit(&engine, &repo, &["-av"]);
    assert!(
        dir.join(".git/index.lock").exists(),
        "git holds the lock meanwhile"
    );
    let queued = {
        let repo = repo.clone();
        engine.rt.spawn(async move { repo.write(config_add(1)).await })
    };
    assert_queued_behind_commit(&repo, "config");
    std::fs::write(dir.join("b.py"), "saved after opening\n").expect("another edit");
    let preview = session
        .index_tree
        .clone()
        .expect("Git supplied its private index");
    assert!(git_ok(&dir, &["show", &format!("{preview}:b.py")]).contains("return 20"));
    std::fs::write(session.file(), "Everything\n").expect("the message");
    session.finish(true).expect("finished");
    let outcome = engine.rt.block_on(committed).expect("joined").expect("committed");
    let after = engine.rt.block_on(queued).expect("joined").expect("written");
    assert!(after.write > outcome.write, "in order");
    assert_eq!(git_ok(&dir, &["log", "-1", "--format=%s"]), "Everything\n");
    assert_eq!(git_ok(&dir, &["rev-parse", "HEAD^{tree}"]).trim(), preview);
}

fn hold_fetch(bin: &Path) -> OsString {
    git_wrapper(
        &bin.join("hang-git"),
        GitHook::Before(include_str!("../../../tests/data/git/bin/hang-git")),
    )
}

#[test]
fn network_commands_stop_when_cancelled_and_pull_waits_on_the_write_lane() {
    let bin = scratch("lanes-network-cancel-bin");
    let engine = engine(|config| config.git = hold_fetch(&bin));
    let (repo, dir) = open_fixture("demo", "lanes-network-cancel", &engine);
    std::fs::write(dir.join(".git/hold-fetch"), "").expect("hold fetch until cancelled");
    let cancel = CancelToken::detached();
    let op = NetworkOp::fetch(Some("origin"), &[]);
    let mut activity = op.invocation().observe();
    let fetch = {
        let (repo, cancel) = (repo.clone(), cancel.clone());
        engine
            .rt
            .spawn(async move { repo.network(op, Arc::new(|_| {}), cancel).await })
    };
    let job = engine.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            let job = activity
                .wait_for(|state| state.probe.is_none() && state.job.is_some())
                .await
                .expect("fetch was submitted")
                .job
                .clone()
                .expect("fetch job");
            job.started().await.expect("fetch started");
            job
        })
        .await
        .expect("fetch starts in time")
    });
    assert!(wait_until(Duration::from_secs(10), || dir
        .join(".git/fetch-started")
        .exists()));
    assert!(!job.is_done(), "fetch is still waiting for the remote");
    cancel.cancel();
    let fetched = engine
        .rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(4), fetch).await })
        .expect("git stops at the interrupt")
        .expect("joined");
    assert!(matches!(fetched, Err(GitError::Stopped { .. })), "{fetched:?}");
    assert!(job.is_done() && job.was_stopped(), "the fetch process stopped");

    let (committed, session) = start_commit(&engine, &repo, &["--all"]);
    let pull = {
        let repo = repo.clone();
        engine.rt.spawn(async move {
            repo.network(
                // Exercise the lock check without merging the fixture's divergent branches.
                NetworkOp::pull(Some("origin"), None, &["--ff-only", "--dry-run"]),
                Arc::new(|_: &ProgressEvent| {}),
                CancelToken::detached(),
            )
            .await
        })
    };
    assert_queued_behind_commit(&repo, "pull");
    session.finish(false).expect("cancelled");
    assert!(engine.rt.block_on(committed).expect("joined").is_err());
    engine
        .rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(10), pull).await })
        .expect("pull runs once the lane is free")
        .expect("joined")
        .expect("the wrapper saw the lock released");
    assert!(dir.join(".git/pull-started").exists());
}

/// The `(pid, sid, arguments)` lines the session-recording git wrote.
fn sessions(log: &Path) -> Vec<(String, String, String)> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, ' ');
            Some((
                parts.next()?.to_owned(),
                parts.next()?.to_owned(),
                parts.next()?.to_owned(),
            ))
        })
        .collect()
}

#[test]
fn network_commands_run_in_a_session_of_their_own_with_progress() {
    if !ned_platform::test_tools::unix_only(
        "sessions and their ids (`setsid`, `ps -o sid`): Windows has none; the Job Object stands for them",
    ) {
        return;
    }
    let wrapper = testdata().join("bin/session-git");
    let engine = engine(|config| config.git = OsString::from(wrapper));
    let logs = scratch("lanes-network-log");
    let log = logs.join("sessions.log");
    engine
        .env
        .set_user_var("NED_TEST_SESSION_LOG", Some(log.clone().into_os_string()));
    let (repo, dir) = open_fixture("demo", "lanes-network", &engine);
    let other = dir.parent().expect("the fixture root").join("other");
    std::fs::write(other.join("more.txt"), "more\n").expect("a new file");
    git_ok(&other, &["add", "more.txt"]);
    git_ok(&other, &["commit", "-q", "-m", "More upstream"]);
    git_ok(&other, &["push", "-q"]);
    let progress: Arc<Mutex<Vec<ProgressEvent>>> = Arc::default();
    let sink = Arc::clone(&progress);
    let fetched = engine.rt.block_on(repo.network(
        NetworkOp::fetch(Some("origin"), &[]),
        Arc::new(move |event: &ProgressEvent| sink.lock().push(event.clone())),
        CancelToken::detached(),
    ));
    fetched.expect("fetched");
    assert!(
        progress
            .lock()
            .iter()
            .any(|e| matches!(e, ProgressEvent::Url(url) if url.contains("origin"))),
        "{:?}",
        progress.lock()
    );
    engine
        .rt
        .block_on(repo.run(Invocation::read(["rev-parse", "HEAD"]), CancelToken::detached()))
        .expect("a read");
    let calls = sessions(&log);
    let fetch = calls
        .iter()
        .find(|(_, _, args)| args.contains("fetch"))
        .expect("the fetch ran");
    assert_eq!(
        fetch.0, fetch.1,
        "the fetch leads a session of its own: {fetch:?}"
    );
    let read = calls
        .iter()
        .find(|(_, _, args)| args.contains("rev-parse"))
        .expect("the read ran");
    assert_ne!(read.0, read.1, "a read stays in ned's session: {read:?}");
    let upstream = git_ok(&dir, &["log", "-1", "--format=%s", "origin/main"]);
    assert_eq!(upstream, "More upstream\n");
}

#[test]
fn a_slow_writer_releases_readers_and_a_cancelled_queue_entry_immediately() {
    use ned_git::parse::sequencer::SequenceKind;
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "lanes-slow-writer", &engine);
    let (commit, session) = start_commit(&engine, &repo, &["--all"]);
    let cancel = CancelToken::detached();
    let queued = {
        let (repo, cancel) = (repo.clone(), cancel.clone());
        engine
            .rt
            .spawn(async move { repo.write_cancellable(config_add(37), cancel).await })
    };
    assert!(wait_until(Duration::from_secs(3), || {
        let writes = repo.internal_jobs();
        writes.iter().any(|w| w.queued && w.name.starts_with("config"))
            && writes.iter().any(|w| !w.queued && w.name.starts_with("commit"))
    }));
    cancel.cancel();
    engine.rt.block_on(async {
        let stopped = tokio::time::timeout(Duration::from_secs(1), queued)
            .await
            .expect("not blocked by commit")
            .expect("joined");
        assert!(matches!(stopped, Err(GitError::Cancelled)));
        tokio::time::timeout(Duration::from_secs(2), repo.refreshed(Scopes::STATUS))
            .await
            .expect("reader released")
            .expect("snapshot");
        let log = dir.join(".git/BISECT_LOG");
        std::fs::write(&log, "").expect("bisect marker");
        assert_eq!(
            repo.sequence_kind().await.expect("menu state"),
            Some(SequenceKind::Bisect)
        );
        std::fs::remove_file(log).expect("bisect ended");
        assert_eq!(repo.sequence_kind().await.expect("menu state"), None);
    });
    assert!(!commit.is_finished());
    session.finish(false).expect("cancel edit");
    assert!(engine.rt.block_on(commit).expect("joined").is_err());
    engine.rt.block_on(repo.write(config_add(1))).expect("next write");
    assert_eq!(git_ok(&dir, &["config", "--get-all", "test.order"]), "1\n");
}

#[test]
fn a_recursive_update_can_wait_for_ssh_without_holding_the_superproject() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "lanes-module-ssh", &engine);
    let oid = git_ok(&dir, &["rev-parse", "HEAD"]);
    git_ok(
        &dir,
        &["config", "-f", ".gitmodules", "submodule.lib.path", "lib"],
    );
    git_ok(
        &dir,
        &["config", "-f", ".gitmodules", "submodule.lib.url", "fake:repo"],
    );
    git_ok(&dir, &["add", ".gitmodules"]);
    git_ok(
        &dir,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000",
            oid.trim(),
            "lib",
        ],
    );
    let entered = ned_platform::path::into_shown(dir.join(".git/ssh-entered"));
    engine
        .env
        .set_user_var("NED_TEST_SSH_ENTERED", Some(entered.clone().into_os_string()));
    engine.env.set_user_var("GIT_SSH_VARIANT", Some("simple".into()));
    engine.env.set_user_var(
        "GIT_SSH_COMMAND",
        Some(r#"sh -c 'echo waiting-for-ssh >&2; : > "$NED_TEST_SSH_ENTERED" && exec sleep 60'"#.into()),
    );
    let op = NetworkOp::raw(
        "",
        Classes::SUBMODULES | Classes::INDEX | Classes::WORKTREE | Classes::CONFIG,
        ["submodule", "update", "--init", "--recursive", "--progress"]
            .map(OsString::from)
            .into(),
    );
    let activity = op.invocation().observe();
    let cancel = CancelToken::detached();
    let task = {
        let (repo, cancel) = (repo.clone(), cancel.clone());
        engine
            .rt
            .spawn(async move { repo.network(op, Arc::new(|_| {}), cancel).await })
    };
    let waiting = wait_until(Duration::from_secs(12), || entered.exists());
    let wrote = engine
        .rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), repo.write(config_add(2))).await });
    // Git for Windows can hold a nested clone's stderr until it exits.
    let streamed = ned_platform::RUNNING_ON_WINDOWS
        || wait_until(Duration::from_secs(3), || {
            String::from_utf8_lossy(&activity.borrow().tail()).contains("waiting-for-ssh")
        });
    let still_running = !task.is_finished();
    // A refusal comes from an SSH descendant, after the invocation released the input gate.
    let job = activity.borrow().job.clone().expect("running git");
    let leader = engine.rt.block_on(job.started()).expect("pid");
    let group = ned_platform::proc::Group::led_by(leader).expect("git group");
    let child = group
        .members()
        .into_iter()
        .find(|pid| *pid != leader)
        .expect("a helper");
    let owner = engine
        .rt
        .block_on(engine.jobs.asking_git(child))
        .expect("owner of the asker");
    owner.cancel();
    assert!(cancel.is_cancelled(), "refusal reached the invocation");
    let stopped = engine
        .rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(10), task).await })
        .expect("command stops")
        .expect("joined");
    assert!(waiting && still_running, "ssh had to wait: {stopped:?}");
    assert!(
        streamed,
        "ssh's stderr did not reach the live activity tail: {stopped:?}"
    );
    wrote
        .expect("write runs alongside the update")
        .expect("write succeeded");
    assert!(matches!(stopped, Err(GitError::Stopped { .. })), "{stopped:?}");
    engine.rt.block_on(repo.write(config_add(3))).expect("next write");
}

#[test]
fn a_nested_lock_is_reported_once_without_replaying_the_parent() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "lanes-module-lock", &engine);
    let sub = dir.join(".git/modules/lib");
    git_ok(&dir, &["init", "--bare", "-q", ".git/modules/lib"]);
    std::fs::write(sub.join("index.lock"), "").expect("held module lock");
    git_ok(
        &dir,
        &[
            "config",
            "alias.nested",
            "!echo attempt >> .git/attempts; git --git-dir=.git/modules/lib read-tree --empty",
        ],
    );
    let op = WriteOp::raw(Invocation::new(Classes::INDEX, ["nested"]));
    let err = engine.rt.block_on(repo.write(op)).expect_err("held lock");
    assert_eq!(
        std::fs::read_to_string(dir.join(".git/attempts"))
            .expect("attempts")
            .lines()
            .count(),
        1
    );
    assert!(
        err.to_string()
            .replace('\\', "/")
            .contains("modules/lib/index.lock"),
        "{err}"
    );
}

#[test]
fn stopping_a_job_names_only_new_locks_and_preserves_them() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "lanes-killed-lock", &engine);
    git_ok(
        &dir,
        &[
            "config",
            "alias.keep-locks",
            "!mkdir -p .git/modules/sub/modules/inner; touch .git/index.lock .git/config.lock .git/modules/sub/modules/inner/index.lock; echo ready >&2; sleep 60",
        ],
    );
    let git_dir = &repo.paths().git_dir;
    let reused = git_dir.join("config.lock");
    std::fs::write(&reused, "").expect("existing lock");
    // Even on a coarse filesystem, touch must change the timestamp of the reused lock.
    support::aged(&reused, support::COMMITTED);
    let old = git_dir.join("HEAD.lock");
    std::fs::write(&old, "").expect("preexisting lock");
    let op = WriteOp::raw(Invocation::new(Classes::INDEX, ["keep-locks"]));
    let writer = {
        let repo = repo.clone();
        engine.rt.spawn(async move { repo.write(op).await })
    };
    let mut nested = git_dir.clone();
    nested.extend(["modules", "sub", "modules", "inner", "index.lock"]);
    assert!(wait_until(Duration::from_secs(8), || nested.exists()));
    let internal = repo
        .internal_jobs()
        .into_iter()
        .find(|w| w.name.as_ref() == "keep-locks")
        .expect("visible internal job");
    internal.stop.cancel();
    let result = engine.rt.block_on(writer).expect("joined");
    let Err(GitError::Stopped {
        locks: Some(advice), ..
    }) = result
    else {
        panic!("{result:?}")
    };
    for lock in [&reused, &nested, &git_dir.join("index.lock")] {
        assert!(advice.contains(&lock.display().to_string()), "{advice}");
        assert!(lock.exists(), "missing lock {}", lock.display());
    }
    assert!(advice.contains("delete"), "{advice}");
    assert!(!advice.contains("HEAD.lock"));
    assert_eq!(repo.take_lock_warning().as_deref(), Some(&*advice));
    assert!(repo.take_lock_warning().is_none());
    assert!(old.exists());
}

#[test]
fn large_selections_round_trip_literal_paths_through_git() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "lanes-many-paths", &engine);
    let paths: Vec<_> = (0..500)
        .map(|i| {
            let name = format!("file [{i}] with spaces {}.txt", "z".repeat(60));
            std::fs::write(dir.join(&name), "untracked").expect("file");
            RepoPath::from(name.as_str())
        })
        .collect();
    let stage = WriteOp::stage_untracked(&paths, false);
    assert!(matches!(stage.invocation().stdin(), Input::Bytes(_)));
    engine.rt.block_on(repo.write(stage)).expect("staged");
    assert_eq!(
        git_ok(&dir, &["ls-files", "--", "file*"]).lines().count(),
        paths.len()
    );
    engine
        .rt
        .block_on(repo.write(WriteOp::unstage(&paths, false)))
        .expect("unstaged");
    assert!(git_ok(&dir, &["ls-files", "--", "file*"]).is_empty());
}

#[test]
fn a_large_file_filter_still_limits_a_single_revision_walk() {
    let engine = engine(|_| {});
    let (repo, _dir) = open_fixture("demo", "lanes-many-filters", &engine);
    for command in ["log", "show", "diff"] {
        let mut args = vec![
            command.to_owned(),
            "--name-only".to_owned(),
            "HEAD~2".to_owned(),
            "--".to_owned(),
        ];
        args.extend((0..2000).map(|n| format!("not present {n}")));
        args.push("a.txt".to_owned());
        let inv = Invocation::read(args);
        assert!(matches!(inv.stdin(), Input::Bytes(_)));
        let output = engine
            .rt
            .block_on(repo.run(inv, CancelToken::detached()))
            .expect("read")
            .checked(command)
            .expect("limited by path");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains("a.txt") && !text.contains("b.py"),
            "{command}: {text}"
        );
    }
}

#[test]
fn a_git_wrapper_can_stage_and_diff_paths_that_grow_when_quoted() {
    let bin = scratch("quoted-paths-bin");
    let engine = engine(|config| config.git = git_wrapper(&bin.join("git-hook"), GitHook::Before(":")));
    let (repo, dir) = open_fixture("demo", "quoted-paths", &engine);
    // Under 6 KiB as plain paths, over cmd's line limit when it quotes the percent signs.
    let names: Vec<_> = (0..100).map(|i| format!("file {i:03} %%%%%%%%%%.txt")).collect();
    let paths: Vec<_> = names
        .iter()
        .map(|name| {
            std::fs::write(dir.join(name), "new").expect("file");
            RepoPath::from(name.as_str())
        })
        .collect();
    let batches = ned_git::ops::path_batches(&names).count();
    assert_eq!(batches, if ned_platform::RUNNING_ON_WINDOWS { 2 } else { 1 });
    let stage = WriteOp::stage_untracked(&paths, false);
    assert_eq!(matches!(stage.invocation().stdin(), Input::Bytes(_)), batches > 1);
    engine.rt.block_on(repo.write(stage)).expect("staged");

    let args = ["diff", "--cached", "--name-only", "--"];
    let diff = Invocation::read(args.into_iter().chain(names.iter().map(String::as_str)));
    assert_eq!(matches!(diff.stdin(), Input::Bytes(_)), batches > 1);
    let output = engine
        .rt
        .block_on(repo.run(diff, CancelToken::detached()))
        .expect("read")
        .checked("diff")
        .expect("only the selected files");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .collect::<Vec<_>>(),
        names
    );
}

#[test]
fn sparse_checkout_uses_one_stdin_for_a_large_selection() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "sparse-selection", &engine);
    let dirs: Vec<_> = (0..500).map(|n| format!("{n:080}")).collect();
    for (action, selection) in [("set", &dirs[..]), ("add", &dirs[1..])] {
        let op = WriteOp::sparse_checkout(
            Classes::WORKTREE | Classes::INDEX | Classes::CONFIG,
            vec!["sparse-checkout".into(), action.into()],
            selection,
        );
        assert_eq!(op.invocation().args().len(), 3);
        engine.rt.block_on(repo.write(op)).expect("sparse checkout");
        assert_eq!(
            git_ok(&dir, &["sparse-checkout", "list"])
                .lines()
                .collect::<Vec<_>>(),
            dirs
        );
    }
}

#[test]
fn a_repository_in_the_launch_environment_does_not_redirect_git() {
    let mut base = support::base_env();
    let outside = scratch("lanes-launch-env");
    for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR"] {
        base.push((key.into(), outside.join(key).into_os_string()));
    }
    let engine = support::engine_with_env(base, |_| {});
    let (repo, dir) = open_fixture("changes", "lanes-env", &engine);
    engine
        .rt
        .block_on(repo.write(WriteOp::stage_untracked(&[RepoPath::from("new.txt")], false)))
        .expect("the write targeted this worktree");
    assert_eq!(git_ok(&dir, &["ls-files", "--", "new.txt"]), "new.txt\n");
    assert!(!outside.join("GIT_INDEX_FILE").exists());
}

#[test]
fn ssh_batch_mode_respects_explicit_commands_and_neds_askpass() {
    let engine = engine(|_| {});
    engine.trust_repositories();
    let (repo, dir) = open_fixture("changes", "lanes-ssh-mode", &engine);
    git_ok(
        &dir,
        &[
            "config",
            "alias.report-ssh",
            "!echo \"${GIT_SSH_COMMAND:-$GIT_SSH}\"",
        ],
    );
    let ssh = || {
        let op = NetworkOp::raw("", Classes::NETWORK, vec!["report-ssh".into()]);
        let output = engine
            .rt
            .block_on(repo.network(op, Arc::new(|_| {}), CancelToken::detached()))
            .expect("alias")
            .output;
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    assert!(
        std::fs::read_to_string(ssh())
            .expect("SSH fallback")
            .contains("BatchMode=yes")
    );
    git_ok(&dir, &["config", "core.sshCommand", "custom-ssh"]);
    assert_eq!(ssh(), "");
    git_ok(&dir, &["config", "--unset", "core.sshCommand"]);
    engine.env.set_user_var("GIT_SSH", Some("custom".into()));
    assert_eq!(ssh(), "custom");
    engine
        .env
        .set_user_var("GIT_SSH_COMMAND", Some("explicit".into()));
    assert_eq!(ssh(), "explicit");
    engine.env.set_user_var("GIT_SSH", None);
    engine.env.set_user_var("GIT_SSH_COMMAND", None);
    engine
        .env
        .export("SSH_ASKPASS", Some("helper".into()), ned_proc::env::Reach::ALL);
    assert_eq!(ssh(), "");
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("write helper");
    ned_platform::test_tools::set_mode(path, 0o755).expect("executable helper");
}

/// Git can find ssh through sh. Verify the fixture wins that lookup before using a remote name.
/// Setting `GIT_SSH` or `GIT_SSH_COMMAND` here would bypass the lookup under test.
fn install_ssh(engine: &Engine, dir: &Path, body: &str) {
    let bin = dir.join(".git/bin");
    std::fs::create_dir_all(&bin).expect("bin");
    script(
        &bin.join("ssh"),
        &format!("if test \"$*\" = -V; then echo fixture-ssh; exit 0; fi\n{body}"),
    );
    // Git puts its exec path ahead of PATH, including the tools bundled with Git
    // for Windows. Keep the real helpers (request-pull, submodule) just behind ours.
    let helpers = git_ok(dir, &["--exec-path"]);
    let helpers = Path::new(helpers.trim_end());
    // Git's shell commands source these libraries relative to `git --exec-path`.
    for library in ["git-sh-setup", "git-sh-i18n"] {
        let source = helpers.join(library);
        if source.is_file() {
            std::fs::copy(source, bin.join(library)).expect("Git's shell library");
        }
    }
    let mut path = vec![bin.as_os_str().to_owned()];
    path.extend(ned_platform::test_tools::git_tool_dirs());
    path.push(helpers.as_os_str().to_owned());
    engine.env.set_exec_path(path, Vec::new());
    engine.env.set_user_var(
        "GIT_EXEC_PATH",
        Some(ned_platform::path::into_shown(bin).into_os_string()),
    );
    engine.env.set_user_var("GIT_SSH_VARIANT", Some("ssh".into()));
    let probe = Invocation::read(["-c", "alias.probe-ssh=!exec ssh -V", "probe-ssh"]);
    let out = engine
        .rt
        .block_on(engine.service.runner(dir).run(&probe, CancelToken::detached()))
        .expect("Git looks up ssh");
    assert_eq!(out.code(), Some(0), "{out:?}");
    assert_eq!(
        &out.stdout[..],
        b"fixture-ssh\n",
        "Git missed the fake ssh: {out:?}"
    );
}

#[test]
fn cancelling_each_startup_probe_releases_the_next_command() {
    for (step, pattern) in [("--version", "*--version*"), ("config", "*core.sshCommand*")] {
        let root = scratch(&format!("probe-{step}"));
        fixture("demo", &root);
        let dir = root.join("demo");
        let hold = format!(
            r#"case "$*" in
    {pattern}) if test ! -e entered; then touch entered; sleep 60; exit 1; fi;;
esac"#
        );
        let program = git_wrapper(&root.join("probe-git"), GitHook::Before(&hold));
        let engine = engine(|config| config.git = program);
        let cancel = CancelToken::detached();
        let inv = Invocation::new(Classes::NETWORK, ["ls-remote", "."]);
        let activity = inv.observe();
        let runner = engine.service.runner(&dir);
        let task = {
            let cancel = cancel.clone();
            engine.rt.spawn(async move { runner.run(&inv, cancel).await })
        };
        assert!(wait_until(Duration::from_secs(10), || dir
            .join("entered")
            .exists()));
        let visible = activity.borrow().job.is_some()
            && String::from_utf8_lossy(&activity.borrow().tail()).contains(step);
        cancel.cancel();
        let result = engine
            .rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(4), task).await })
            .expect("stopped")
            .expect("joined");
        assert_eq!(result, Err(GitError::Cancelled));
        let repo = engine.rt.block_on(engine.service.open(&dir)).expect("next open");
        engine
            .rt
            .block_on(repo.network(
                NetworkOp::ls_remote("."),
                Arc::new(|_| {}),
                CancelToken::detached(),
            ))
            .expect("next listing");
        assert!(visible, "the process log must name the {step} probe");
    }
}

#[test]
fn shutdown_warns_once_on_reopening_an_interrupted_write() {
    let cache = scratch("shutdown-cache");
    let first = engine(|config| config.cache_dir = Some(cache.to_path_buf()));
    let (repo, dir) = open_fixture("changes", "shutdown-lock", &first);
    git_ok(
        &dir,
        &["config", "alias.locked", "!touch .git/index.lock; exec sleep 60"],
    );
    let task = first.rt.spawn(async move {
        repo.write(WriteOp::raw(Invocation::new(Classes::INDEX, ["locked"])))
            .await
    });
    assert!(wait_until(Duration::from_secs(8), || dir
        .join(".git/index.lock")
        .exists()));
    first.rt.block_on(first.service.prepare_shutdown());
    first.jobs.kill_all();
    let stopped = first.rt.block_on(task).expect("joined");
    assert!(
        matches!(stopped, Err(GitError::Stopped { locks: Some(_), .. })),
        "{stopped:?}"
    );
    drop(first);
    // A readable marker must still warn when the cache is read-only.
    if !ned_platform::RUNNING_ON_WINDOWS {
        ned_platform::test_tools::set_mode(&cache, 0o555).expect("read-only directory");
        let cannot_write = std::fs::write(cache.join("probe"), "").is_err();
        let warning = cannot_write.then(|| {
            let locked = engine(|config| config.cache_dir = Some(cache.to_path_buf()));
            let repo = locked
                .rt
                .block_on(locked.service.open(&dir))
                .expect("read-only cache");
            repo.take_lock_warning()
        });
        ned_platform::test_tools::set_mode(&cache, 0o755).expect("restore cache");
        if let Some(warning) = warning {
            assert!(warning.is_some_and(|s| s.contains("index.lock")));
        }
    }
    let next = engine(|config| config.cache_dir = Some(cache.to_path_buf()));
    // A project picker may be the first and only owner before a Git view opens.
    drop(next.rt.block_on(next.service.open(&dir)).expect("picker"));
    let repo = next.rt.block_on(next.service.open(&dir)).expect("reopen");
    assert!(repo.take_lock_warning().is_some_and(|s| s.contains("index.lock")));
    assert!(repo.take_lock_warning().is_none());
    assert!(dir.join(".git/index.lock").exists());
    drop(repo);
    let repo = next.rt.block_on(next.service.open(&dir)).expect("again");
    assert!(repo.take_lock_warning().is_none(), "already shown");
}

#[test]
fn a_submodule_fetch_uses_its_own_ssh_configuration_or_the_batch_fallback() {
    let engine = engine(|_| {});
    engine.trust_repositories();
    let (repo, dir) = open_fixture("changes", "lanes-module-siblings", &engine);
    let remote = dir.parent().expect("root").join("source");
    git_ok(&dir, &["clone", "-q", ".", remote.to_str().expect("path")]);
    for name in ["custom", "default"] {
        git_ok(
            &dir,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                remote.to_str().expect("path"),
                name,
            ],
        );
        git_ok(&dir.join(name), &["remote", "set-url", "origin", "fake:repo"]);
    }
    let serve = r#"echo "$(basename "$0") $*" > ../.git/"$(basename "$PWD")".log
git upload-pack ../../source"#;
    install_ssh(&engine, &dir, serve);
    script(&dir.join(".git/bin/custom-ssh"), serve);
    git_ok(
        &dir.join("custom"),
        &["config", "core.sshCommand", "custom-ssh -i key"],
    );
    let op = NetworkOp::raw(
        "",
        Classes::SUBMODULES,
        ["submodule", "update", "--remote"].map(OsString::from).into(),
    );
    engine
        .rt
        .block_on(repo.network(op, Arc::new(|_| {}), CancelToken::detached()))
        .expect("update both modules");
    let log = |name| std::fs::read_to_string(dir.join(format!(".git/{name}.log"))).expect("SSH call");
    assert!(
        log("custom").starts_with("custom-ssh -i key "),
        "{}",
        log("custom")
    );
    assert!(
        log("default").starts_with("ssh -o BatchMode=yes "),
        "{}",
        log("default")
    );
}

#[test]
fn windows_git_interrupt_cleans_up_the_commit_lock() {
    ned_platform::test_tools::supervisor_test("windows_git_interrupt_cleans_up_the_commit_lock", || {
        let engine = engine(|_| {});
        let (repo, dir) = open_fixture("changes", "windows-commit-lock", &engine);
        script(
            &dir.join(".git/hooks/commit-msg"),
            "touch .git/hook-ready; exec sleep 60",
        );
        let op = WriteOp::raw(Invocation::new(
            Classes::INDEX | Classes::REFS,
            ["commit", "--all", "-m", "held"],
        ));
        let stop = CancelToken::detached();
        let task = {
            let stop = stop.clone();
            engine
                .rt
                .spawn(async move { repo.write_cancellable(op, stop).await })
        };
        let lock = dir.join(".git/index.lock");
        assert!(wait_until(Duration::from_secs(15), || dir
            .join(".git/hook-ready")
            .exists()));
        assert!(lock.exists(), "git commit --all owns the lock during its hook");
        let head = git_ok(&dir, &["rev-parse", "HEAD"]);
        stop.cancel();
        let stopped = engine
            .rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(12), task).await })
            .expect("stop before the hook can finish")
            .expect("joined");
        assert_eq!(git_ok(&dir, &["rev-parse", "HEAD"]), head);
        assert!(
            matches!(stopped, Err(GitError::Stopped { locks: None, .. })),
            "{stopped:?}"
        );
        assert!(!lock.exists(), "Git's own interrupt handler removed the lock");
    });
}

#[test]
fn windows_git_stop_kills_the_ignoring_helper_tree() {
    ned_platform::test_tools::supervisor_test("windows_git_stop_kills_the_ignoring_helper_tree", || {
        let engine = engine(|_| {});
        let (repo, dir) = open_fixture("changes", "windows-stop-tree", &engine);
        git_ok(
            &dir,
            &[
                "config",
                "alias.hold",
                "!trap '' INT; sleep 60 & touch .git/ready; wait",
            ],
        );
        let op = WriteOp::raw(Invocation::new(Classes::INDEX, ["hold"]));
        let activity = op.invocation().observe();
        let stop = CancelToken::detached();
        let task = {
            let stop = stop.clone();
            engine
                .rt
                .spawn(async move { repo.write_cancellable(op, stop).await })
        };
        assert!(wait_until(Duration::from_secs(15), || dir
            .join(".git/ready")
            .exists()));
        let handle = activity.borrow().job.clone().expect("Git job");
        let pid = engine.rt.block_on(handle.started()).expect("started");
        let group = ned_platform::proc::Group::led_by(pid).expect("job object");
        assert!(group.members().len() >= 3);
        stop.cancel();
        assert!(
            !wait_until(Duration::from_secs(1), || !group.exists()),
            "the helper ignored Ctrl-C"
        );
        assert!(
            !task.is_finished(),
            "the lane is still occupied during the grace period"
        );
        let result = engine
            .rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(11), task).await })
            .expect("bounded stop")
            .expect("joined");
        assert!(matches!(result, Err(GitError::Stopped { .. })));
        // A Unix group can outlive every process in it until their exit statuses are reaped.
        let members = group.members();
        let zombies = ned_platform::proc::zombie_children();
        assert!(
            !group.exists() || (!members.is_empty() && members.iter().all(|pid| zombies.contains(pid))),
            "the lane returned with a live helper in {members:?}"
        );
    });
}

#[test]
fn windows_git_background_helper_survives_the_supervisor() {
    ned_platform::test_tools::supervisor_test(
        "windows_git_background_helper_survives_the_supervisor",
        || {
            let engine = engine(|_| {});
            let (repo, dir) = open_fixture("changes", "windows-helper", &engine);
            git_ok(
                &dir,
                &[
                    "config",
                    "alias.background",
                    r#"!f() {
        (for i in $(seq 1 300); do
            if test -f .git/release; then touch .git/survived; exit 0; fi
            sleep 0.1
        done) </dev/null >/dev/null 2>&1 &
    }; f"#,
                ],
            );
            engine
                .rt
                .block_on(repo.write(WriteOp::raw(Invocation::new(Classes::INDEX, ["background"]))))
                .expect("Git exits");
            drop(engine);
            std::fs::write(dir.join(".git/release"), "").expect("release helper");
            assert!(wait_until(Duration::from_secs(10), || dir
                .join(".git/survived")
                .exists()));
        },
    );
}

#[test]
fn a_stopped_write_waits_for_a_child_that_ignores_the_interrupt() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "lanes-child-lock", &engine);
    git_ok(
        &dir,
        &[
            "config",
            "alias.stubborn",
            "!(trap '' INT; touch .git/ready; sleep 0.5; touch .git/index.lock; exec sleep 60) </dev/null >/dev/null 2>&1 & wait",
        ],
    );
    let stop = CancelToken::detached();
    let task = {
        let stop = stop.clone();
        engine.rt.spawn(async move {
            repo.write_cancellable(WriteOp::raw(Invocation::new(Classes::INDEX, ["stubborn"])), stop)
                .await
        })
    };
    assert!(wait_until(Duration::from_secs(8), || dir
        .join(".git/ready")
        .exists()));
    stop.cancel();
    let result = engine
        .rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(12), task).await })
        .expect("bounded stop")
        .expect("joined");
    assert!(
        matches!(result, Err(GitError::Stopped { locks: Some(_), .. })),
        "{result:?}"
    );
}

#[test]
fn stuck_status_helpers_release_refresh_tickets_and_the_shared_cap() {
    let clock = Arc::new(ned_base::ManualClock::new());
    let silence = Duration::from_secs(5);
    let engine = support::engine_with_clock(support::base_env(), clock.clone(), |config| {
        assert_eq!(config.read_silence, Duration::from_secs(60));
        config.read_silence = silence;
    });
    engine.trust_repositories();
    let mut repos = Vec::new();
    for n in 0..3 {
        let (repo, dir) = open_fixture("changes", &format!("stuck-{n}"), &engine);
        script(&dir.join(".git/monitor"), "touch .git/reading; exec sleep 90");
        git_ok(&dir, &["config", "core.fsmonitor", ".git/monitor"]);
        repos.push((repo, dir));
    }
    let (other, _dir) = open_fixture("changes", "not-stuck", &engine);
    let mut reads = Vec::new();
    for (repo, _) in &repos {
        let read = repo.clone();
        reads.push(
            engine
                .rt
                .spawn(async move { read.refreshed(Scopes::STATUS).await }),
        );
    }
    assert!(
        wait_until(Duration::from_secs(10), || {
            clock.advance(Duration::from_millis(50));
            repos.iter().all(|(_, dir)| dir.join(".git/reading").exists())
        }),
        "all monitors entered"
    );
    assert_eq!(engine.service.refresh_load().running, 3);
    let fourth = engine
        .rt
        .spawn(async move { other.refreshed(Scopes::STATUS).await });
    clock.advance(Duration::from_secs(1));
    assert!(
        wait_until(Duration::from_secs(2), || repos.iter().all(|(r, _)| {
            r.internal_jobs()
                .iter()
                .any(|item| !item.queued && item.name.starts_with("status"))
        })),
        "each status can be stopped from the process buffer"
    );
    repos[0].0.internal_jobs()[0].stop.cancel();
    // Settling a scenario advances editor timers while real processes are still running.
    clock.advance(Duration::from_secs(65));
    assert!(
        wait_until(Duration::from_secs(4), || {
            clock.advance(Duration::from_millis(50));
            fourth.is_finished() && reads[0].is_finished()
        }),
        "manual stop released a permit (load {:?})",
        engine.service.refresh_load()
    );
    assert!(engine.rt.block_on(fourth).unwrap().unwrap().error.is_none());
    assert_eq!(
        engine.service.refresh_load().running,
        2,
        "only the stopped read ended"
    );
    assert!(wait_until(silence + Duration::from_secs(4), || reads
        .iter()
        .all(|r| r.is_finished())));
    for (i, read) in reads.into_iter().enumerate() {
        let snapshot = engine.rt.block_on(read).unwrap().unwrap();
        let error = snapshot.error.as_ref().expect("a failed status read");
        if i == 0 {
            assert_eq!(*error, GitError::Cancelled);
        } else {
            assert!(
                error
                    .to_string()
                    .contains("timed out after 5 seconds without output"),
                "{error}"
            );
        }
    }
    assert_eq!(engine.service.refresh_load().running, 0);
    for (repo, dir) in repos {
        git_ok(&dir, &["config", "--unset", "core.fsmonitor"]);
        let snap = engine
            .rt
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), repo.refreshed(Scopes::STATUS)).await
            })
            .expect("ticket released")
            .expect("retry");
        assert!(snap.error.is_none(), "{:?}", snap.error);
    }
}

#[test]
fn windows_git_transfers_have_no_console_to_prompt_on() {
    ned_platform::test_tools::supervisor_test("windows_git_transfers_have_no_console_to_prompt_on", || {
        let engine = engine(|_| {});
        let (repo, dir) = open_fixture("changes", "git-no-console", &engine);
        engine.env.set_user_var("GIT_SSH_VARIANT", Some("simple".into()));
        engine.env.set_user_var(
            "GIT_SSH_COMMAND",
            Some("sh -c 'touch .git/ssh; exec sleep 60'".into()),
        );
        let op = NetworkOp::ls_remote("fake:repo");
        let activity = op.invocation().observe();
        let stop = CancelToken::detached();
        let task = {
            let stop = stop.clone();
            engine
                .rt
                .spawn(async move { repo.network(op, Arc::new(|_| {}), stop).await })
        };
        assert!(wait_until(Duration::from_secs(10), || dir
            .join(".git/ssh")
            .exists()));
        let handle = activity.borrow().job.clone().expect("running");
        let leader = engine.rt.block_on(handle.started()).expect("started");
        let detached = ned_platform::test_tools::without_console(leader);
        stop.cancel();
        assert!(matches!(
            engine.rt.block_on(task).expect("joined"),
            Err(GitError::Stopped { .. })
        ));
        assert!(detached, "a transfer must not have a readable console");
    });
}

#[test]
fn request_pull_uses_ssh_fallback_and_keeps_an_unpublished_tip() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("demo", "lanes-request-pull", &engine);
    install_ssh(
        &engine,
        &dir,
        r#"echo "$*" > .git/ssh-args
if test -f .git/stall; then touch .git/entered; exec sleep 60; fi
exit 1"#,
    );
    let request = || NetworkOp::request_pull("origin", "HEAD~", "fake:repo", "HEAD");
    let op = request();
    assert_eq!(op.invocation().session(), ned_proc::Session::New);
    assert!(op.invocation().classes().contains(Classes::NETWORK));
    let activity = op.invocation().observe();
    let stop = CancelToken::detached();
    std::fs::write(dir.join(".git/stall"), "").expect("stall");
    let task = {
        let repo = repo.clone();
        let stop = stop.clone();
        engine
            .rt
            .spawn(async move { repo.network(op, Arc::new(|_| {}), stop).await })
    };
    assert!(wait_until(Duration::from_secs(10), || dir
        .join(".git/entered")
        .exists()));
    assert!(activity.borrow().job.is_some());
    assert!(
        std::fs::read_to_string(dir.join(".git/ssh-args"))
            .unwrap()
            .contains("-o BatchMode=yes")
    );
    stop.cancel();
    let result = engine
        .rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(12), task).await })
        .expect("bounded stop")
        .expect("joined");
    assert!(matches!(result, Err(GitError::Stopped { .. })), "{result:?}");
    std::fs::remove_file(dir.join(".git/stall")).expect("release");
    let out = engine
        .rt
        .block_on(repo.network(request(), Arc::new(|_| {}), CancelToken::detached()))
        .expect("the warning is usable")
        .output;
    assert_eq!(out.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("are available in the Git repository"));
    assert!(!out.stderr.is_empty());
}
