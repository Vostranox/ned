// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A local shell plays the shared host.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::cell::Cell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ned_base::CancelToken;
use ned_git::GitError;
use ned_git::cli::Invocation;
use ned_platform::fs::ssh::{Method, Program, Reach, SESSIONS, SshConfig, SshVfs, register_method};
use ned_platform::remote::host::JOB_SESSIONS;
use support::{engine, fixture, scratch, wait_until};

/// The host can finish a command well after ned's ten-second timeout.
const HOST_LIMIT: Duration = Duration::from_secs(60);

fn answer<T>(late: &Cell<usize>, mut ask: impl FnMut() -> Result<T, GitError>) -> T {
    let mut last = None;
    wait_until(HOST_LIMIT, || {
        let slow = |err: &GitError| err.to_string().contains("timed out");
        let slow = last.insert(ask()).as_ref().is_err_and(slow);
        late.update(|n| n + usize::from(slow));
        !slow
    });
    last.expect("asked once").expect("the host's answer")
}

#[test]
fn opening_a_repository_and_running_a_query_preempt_hidden_reads_on_the_same_host() {
    if !ned_platform::test_tools::unix_only("The host runs the job through /bin/sh.") {
        return;
    }
    let dir = scratch("shared-host");
    let script = dir.join("slow-git");
    std::fs::write(
        &script,
        r#"#!/bin/sh
if test -f .git/hold && test "$1" != --version; then
    touch ".git/running-$$"
    while test -f .git/hold; do sleep 0.05; done
fi
exec git "$@"
"#,
    )
    .expect("the host's git");
    ned_platform::test_tools::set_mode(&script, 0o755).expect("executable");
    let metadata = dir.join("git");
    std::fs::write(
        &metadata,
        r#"#!/bin/sh
if test "$1" = branch && test "$2" = --show-current && test -f .git/hold-files; then
    touch .git/reading-head
    while test -f .git/hold-files; do sleep 0.05; done
fi
PATH=${PATH#*:} exec git "$@"
"#,
    )
    .expect("the host's metadata reader");
    ned_platform::test_tools::set_mode(&metadata, 0o755).expect("executable");
    let cp = dir.join("cp");
    std::fs::write(
        &cp,
        r#"#!/bin/sh
if test "$1" = index && test -f hold-copy; then
    echo partial > "$2" || exit 1
    touch copying
    while test -f hold-copy; do sleep 0.05; done
fi
PATH=${PATH#*:} exec cp "$@"
"#,
    )
    .unwrap();
    ned_platform::test_tools::set_mode(&cp, 0o755).unwrap();
    let find = dir.join("find");
    std::fs::write(
        &find,
        r#"#!/bin/sh
if test -f hold-find; then
    touch finding
    while test -f hold-find; do sleep 0.05; done
fi
PATH=${PATH#*:} exec find "$@"
"#,
    )
    .unwrap();
    ned_platform::test_tools::set_mode(&find, 0o755).unwrap();
    let engine = engine(|config| {
        config.git = script.into_os_string();
        config.refresh_cap = SESSIONS;
    });
    register_method(Method {
        name: "githost",
        reach: Reach::Program(&Program {
            argv: |_, line| ["/bin/sh", "-c", line].map(OsString::from).to_vec(),
            env: &[],
            hosts: || Box::pin(std::future::ready(Ok(vec!["box".to_owned()]))),
        }),
        default_user: None,
    });
    let control_dir = scratch("host-sockets");
    let bin = dir.to_path_buf();
    let vfs = SshVfs::new(SshConfig {
        rt: engine.rt.handle().clone(),
        env: Arc::new(move || {
            let mut env = support::base_env();
            for (_, path) in env.iter_mut().filter(|(name, _)| name == "PATH") {
                *path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(path)))
                    .expect("host PATH");
            }
            env
        }),
        control_dir: control_dir.to_path_buf(),
        events: Arc::new(|_| {}),
    });
    ned_platform::remote::provide(Arc::new(vfs));
    let prepare = |name: &str| {
        let root = scratch(name);
        fixture("demo", &root);
        let worktree = root.subdir("demo");
        let path = PathBuf::from(format!("/githost:box:{}", worktree.display()));
        (path, worktree)
    };
    let (user_path, user_tree) = prepare("host-user");
    support::git_ok(&user_tree, &["tag", "deadbeef", "HEAD:b.py"]);
    let mut reads = Vec::new();
    for i in 0..SESSIONS {
        let (path, worktree) = prepare(&format!("host-hidden-{i}"));
        let repo = answer(&Cell::default(), || {
            engine.rt.block_on(engine.service.open(&path))
        });
        std::fs::write(worktree.join(".git/hold-files"), "").expect("hold metadata");
        reads.push((repo, worktree));
    }
    let interests: Vec<_> = reads.iter().map(|(repo, _)| repo.keep_status_current()).collect();
    let busy = wait_until(Duration::from_secs(15), || {
        reads
            .iter()
            .all(|(_, dir)| dir.join(".git/reading-head").exists())
    });
    let opened = engine.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), engine.service.open(&user_path)).await
    });
    drop(interests);
    for (_, dir) in &reads {
        std::fs::remove_file(dir.join(".git/hold-files")).expect("release metadata");
    }
    assert!(busy, "hidden reads held every filesystem session");
    let other = opened
        .expect("open waited for hidden metadata")
        .expect("open user repository");
    let index = user_tree.join(".git/index");
    let original = std::fs::read(&index).unwrap();
    // A timed-out checkpoint can't remove a directory whose name it never received.
    let late = Cell::new(0);
    let cleaned_up = || {
        wait_until(HOST_LIMIT, || {
            let entries = user_tree.join(".git").read_dir().unwrap().flatten();
            let left = entries.filter(|e| e.file_name().to_string_lossy().starts_with("ned-ckpt-index."));
            left.count() <= late.get()
        })
    };
    let hold_copy = user_tree.join(".git/hold-copy");
    let copying = user_tree.join(".git/copying");
    std::fs::write(&hold_copy, "").unwrap();
    let start = || {
        let checkpoints = other.checkpoints();
        engine.rt.spawn(async move {
            checkpoints
                .create("abandoned", "copying", CancelToken::detached())
                .await
        })
    };
    let mut pending = start();
    let copied = wait_until(HOST_LIMIT, || {
        if !copying.exists() && pending.is_finished() {
            late.update(|n| n + 1);
            pending = start();
        }
        copying.exists()
    });
    pending.abort();
    let aborted = engine.rt.block_on(pending);
    std::fs::remove_file(&hold_copy).unwrap();
    assert!(copied && aborted.is_err(), "the caller left during the host copy");
    assert!(cleaned_up(), "the copy owns cleanup");
    // On a slow host the deadline can pass before the copy starts.
    std::fs::remove_file(&copying).unwrap();
    std::fs::write(&hold_copy, "").unwrap();
    let mut timeout = None;
    let copied =
        wait_until(HOST_LIMIT, || {
            timeout = Some(engine.rt.block_on(other.checkpoints().create(
                "timeout",
                "copying",
                CancelToken::detached(),
            )));
            late.update(|n| n + usize::from(!copying.exists()));
            copying.exists()
        });
    std::fs::remove_file(&hold_copy).unwrap();
    let timeout = timeout.unwrap().unwrap_err().to_string();
    assert!(copied && timeout.contains("host check timed out"), "{timeout}");
    assert!(cleaned_up(), "the timed-out copy left its partial index");
    assert_eq!(std::fs::read(&index).unwrap(), original);
    let take = |label| {
        answer(&late, || {
            engine
                .rt
                .block_on(other.checkpoints().create("host", label, CancelToken::detached()))
        })
    };
    let checkpoint = take("before");
    let stored = support::git_ok(&user_tree, &["show", &format!("{}:new.txt", checkpoint.commit)]);
    assert_eq!(
        stored.as_bytes(),
        std::fs::read(user_tree.join("new.txt")).unwrap()
    );
    assert_eq!(std::fs::read(&index).unwrap(), original);
    assert!(cleaned_up());

    let old = std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
    let entry = |name: &str| user_tree.join(format!(".git/ned-ckpt-index.{name}"));
    // A disconnect or crash can leave old copies behind. The prefix alone doesn't identify them.
    for name in ["stale123", "12.1", "fresh123", "mixed123", "backup", "2026.12.24"] {
        std::fs::create_dir(entry(name)).unwrap();
        std::fs::write(entry(name).join("index"), "partial").unwrap();
    }
    std::fs::write(entry("mixed123").join("notes"), "").unwrap();
    std::fs::write(entry("12.0"), "a copy").unwrap();
    // Cleanup uses the directory's mtime, not the copy's.
    ned_platform::test_tools::set_modified(&entry("fresh123").join("index"), old).unwrap();
    for name in ["stale123", "12.1", "mixed123", "backup", "2026.12.24", "12.0"] {
        ned_platform::test_tools::set_modified(&entry(name), old).unwrap();
    }
    // A blocked cleanup must not delay the checkpoint.
    let hold_find = user_tree.join(".git/hold-find");
    std::fs::write(&hold_find, "").unwrap();
    take("again");
    let finding = wait_until(HOST_LIMIT, || user_tree.join(".git/finding").exists());
    std::fs::remove_file(&hold_find).unwrap();
    assert!(finding, "the cleanup started");
    take("again");
    // `find` gets the names in order, so `stale123` goes last.
    assert!(
        wait_until(HOST_LIMIT, || !entry("stale123").exists()),
        "old copies are removed"
    );
    assert!(!entry("12.1").exists());
    assert!(entry("fresh123").join("index").exists(), "a copy in use stays");
    assert!(entry("mixed123").join("notes").exists());
    assert!(entry("backup").join("index").exists() && entry("12.0").exists());
    assert!(entry("2026.12.24").join("index").exists());
    for name in ["fresh123", "mixed123", "backup", "2026.12.24"] {
        std::fs::remove_dir_all(entry(name)).unwrap();
    }
    std::fs::remove_file(entry("12.0")).unwrap();

    let snapshot = engine
        .rt
        .block_on(other.refreshed(ned_git::Scopes::STAGED))
        .unwrap();
    let models = ned_git::diff_model::DiffModels::new(engine.rt.handle().clone());
    let model = models.of_set(
        &user_path,
        snapshot.generation,
        ned_git::diff_model::DiffSource::Staged,
        &snapshot.staged,
    );
    let file = model.file(0).expect("staged b.py");
    let cache = ned_git::blobs::BlobCache::shared(&other);
    let calls = other.stats().git_calls;
    assert_eq!(
        engine
            .rt
            .block_on(cache.stored("deadbeef", CancelToken::detached())),
        Ok(None),
        "a hexadecimal tag can resolve to a blob with an unrelated id"
    );
    for _ in 0..2 {
        for (new, spec) in [(false, "HEAD:b.py"), (true, ":b.py")] {
            let data = engine
                .rt
                .block_on(file.stored_side(&cache, new, CancelToken::detached()))
                .unwrap()
                .unwrap();
            assert_eq!(
                data.as_ref(),
                support::git_ok(&user_tree, &["show", spec]).as_bytes()
            );
            let oid = support::git_ok(&user_tree, &["rev-parse", spec]);
            assert_eq!(
                engine
                    .rt
                    .block_on(cache.stored(oid.trim(), CancelToken::detached()))
                    .unwrap(),
                Some(data)
            );
        }
    }
    assert_eq!(
        other.stats().git_calls - calls,
        1,
        "metadata and contents use the same host job"
    );
    assert_eq!(cache.objects_asked(), 2);
    drop(cache);
    let (hidden, worktree) = &reads[0];
    let git = worktree.join(".git");
    let hold = git.join("hold");
    std::fs::write(&hold, "").expect("hold the hidden refresh");
    let _open = hidden.keep_status_current();
    let full = wait_until(HOST_LIMIT, || {
        git.read_dir()
            .expect("markers")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("running-"))
            .count()
            >= JOB_SESSIONS
    });
    let result = engine.rt.block_on(async {
        let query = Invocation::read(["rev-parse", "--abbrev-ref", "HEAD"]);
        tokio::time::timeout(Duration::from_secs(5), other.run(query, CancelToken::detached())).await
    });
    std::fs::remove_file(hold).expect("release the hidden refresh");
    assert!(full, "the hidden refresh reached the host's limit");
    let out = result
        .expect("the user does not wait for the hidden commands")
        .expect("rev-parse");
    assert_eq!(out.stdout.as_ref(), b"main\n");
    let current = wait_until(HOST_LIMIT, || hidden.snapshot().stale.is_empty());
    let snapshot = hidden.snapshot();
    assert!(
        current && snapshot.error.is_none(),
        "stale {:?}, error {:?}",
        snapshot.stale,
        snapshot.error
    );
}
