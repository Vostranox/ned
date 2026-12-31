// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{CancelToken, Clock, ManualClock};
use ned_git::cli::Invocation;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::repo::class::Classes;
use ned_git::{Editor, GitError, Interest, RepoEvent, RepoHandle, Scopes, WriteOp};
use ned_platform::test_tools::{GitHook, git_wrapper};
use ned_platform::watch::POLL_INTERVAL;
use parking_lot::Mutex;
use support::{Engine, Scratch, driven_runtime, engine, fixture, git_ok, scratch, wait_until};

fn demo(name: &str, engine: &Engine) -> (RepoHandle, Scratch) {
    support::open_fixture("demo", name, engine)
}

#[test]
fn a_write_completing_after_an_idle_reply_invalidates_it() {
    let engine = support::engine_on(driven_runtime(), |_| {});
    let (repo, _dir) = demo("idle-reply", &engine);
    let mut idle = std::pin::pin!(repo.is_idle());
    engine.rt.block_on(async {
        assert!(repo.is_idle().await);
        assert!(futures_util::poll!(&mut idle).is_pending());
        repo.ordered_snapshot().await.unwrap();
        repo.write(WriteOp::stage(&[RepoPath::from("a.txt")]))
            .await
            .unwrap();
    });
    // Once the lane is free again, only the write number can invalidate the earlier reply.
    settle(&engine, &repo);
    assert!(!engine.rt.block_on(idle), "the earlier reply missed the write");
}

#[test]
fn a_write_sees_what_the_one_queued_before_it_changed_and_can_still_refuse() {
    let engine = engine(|_| {});
    let (repo, dir) = demo("write-only-if", &engine);
    let was = git_ok(&dir, &["rev-parse", "main"]);
    support::install_hook(&dir, "post-commit", "#!/bin/sh\nsleep 0.3\n");
    let commit = WriteOp::raw(Invocation::new(
        Classes::INDEX | Classes::REFS,
        ["commit", "-q", "--allow-empty", "-m", "Queued first"],
    ));
    let reset = |expected: &str| {
        let (repo, expected) = (repo.clone(), expected.to_owned());
        let classes = Classes::INDEX | Classes::WORKTREE | Classes::REFS;
        WriteOp::raw(Invocation::new(classes, ["reset", "-q", "--hard", "main~1"])).only_if(move || {
            let (repo, expected) = (repo.clone(), expected.clone());
            Box::pin(async move {
                let now = Invocation::read(["rev-parse", "main"]);
                let now = repo.run(now, CancelToken::detached()).await?;
                if now.stdout.trim_ascii() == expected.as_bytes() {
                    Ok(())
                } else {
                    Err(GitError::Changed("main moved".into()))
                }
            })
        })
    };
    let (committed, refused) = engine
        .rt
        .block_on(async { futures_util::join!(repo.write(commit), repo.write(reset(was.trim()))) });
    committed.expect("the commit");
    assert_eq!(refused.unwrap_err(), GitError::Changed("main moved".into()));
    let now = git_ok(&dir, &["rev-parse", "main"]);
    assert_eq!(git_ok(&dir, &["rev-parse", "main~1"]), was, "git did not reset");
    engine
        .rt
        .block_on(repo.write(reset(now.trim())))
        .expect("nothing changed since");
    assert_eq!(git_ok(&dir, &["rev-parse", "main"]), was);
}

#[test]
fn queued_stash_drop_cannot_delete_an_intervening_push() {
    let engine = engine(|_| {});
    let (repo, dir) = demo("stash-push", &engine);
    let _shown = repo.interest(Scopes::STATUS_BUFFER);
    let shown = engine.rt.block_on(repo.refreshed(Scopes::STASHES)).expect("list");
    let selected = &shown.stashes[0];
    let queued = WriteOp::drop_stash(selected);
    std::fs::write(dir.join("b.py"), "another client\n").expect("worktree");
    git_ok(&dir, &["stash", "push", "-m", "concurrent", "--", "b.py"]);
    let pushed = git_ok(&dir, &["rev-parse", "refs/stash"]);
    assert_ne!(pushed.trim(), selected.oid);
    let result = engine.rt.block_on(repo.write(queued));
    assert_eq!(git_ok(&dir, &["rev-parse", "refs/stash"]), pushed);
    assert!(result.is_err(), "unsafe drop refused");
    assert_eq!(git_ok(&dir, &["rev-parse", "stash@{1}"]).trim(), selected.oid);
}

#[test]
fn last_stash_drop_checks_the_log_even_when_the_tip_returns() {
    let bin = scratch("stash-restored-bin");
    let script = r#"case " $* " in
        *" update-ref "*)
            original=$(git rev-parse refs/stash) &&
            git stash push -q -m intervening -- b.py &&
            git stash store -m "On main: WIP stash" "$original" || exit 1 ;;
    esac"#;
    let engine = engine(|cfg| cfg.git = git_wrapper(&bin.join("wrap"), GitHook::Before(script)));
    let (repo, dir) = demo("stash-restored", &engine);
    let shown = engine.rt.block_on(repo.refreshed(Scopes::STASHES)).expect("list");
    let last = &shown.stashes[0];
    let error = engine
        .rt
        .block_on(repo.write(WriteOp::drop_stash(last)))
        .expect_err("the stash stack grew before Git locked it");
    assert!(error.to_string().contains("stash list changed"), "{error}");
    assert_eq!(git_ok(&dir, &["rev-parse", "refs/stash"]).trim(), last.oid);
    assert_eq!(
        git_ok(&dir, &["stash", "list", "--format=%gs"]),
        "On main: WIP stash\nOn main: intervening\nOn main: WIP stash\n"
    );
}

#[test]
fn the_last_stash_drop_respects_reference_hooks() {
    let engine = engine(|_| {});
    let (repo, dir) = demo("stash-rejected", &engine);
    git_ok(&dir, &["config", "core.hooksPath", ".git/hooks"]);
    let shown = engine.rt.block_on(repo.refreshed(Scopes::STASHES)).expect("list");
    let last = &shown.stashes[0];
    support::install_hook(
        &dir,
        "reference-transaction",
        "#!/bin/sh\nif test \"$1\" = prepared; then echo refused >&2; exit 1; fi\n",
    );
    let error = engine
        .rt
        .block_on(repo.write(WriteOp::drop_stash(last)))
        .expect_err("hook");
    assert!(
        matches!(error, GitError::Failed { ref stderr, .. } if String::from_utf8_lossy(stderr).contains("refused")),
        "{error}"
    );
    assert_eq!(git_ok(&dir, &["rev-parse", "refs/stash"]).trim(), last.oid);
}

#[test]
fn packed_stash_drops_keep_the_guard_and_other_refs() {
    let engine = engine(|_| {});
    let (repo, dir) = demo("stash-packed", &engine);
    let first = git_ok(&dir, &["rev-parse", "refs/stash"]);
    git_ok(&dir, &["stash", "push", "-m", "second"]);
    let second = git_ok(&dir, &["rev-parse", "refs/stash"]);
    git_ok(&dir, &["pack-refs", "--all"]);
    let common = &repo.paths().common_dir;
    assert!(!common.join("refs/stash").exists());
    let packed = common.join("packed-refs");
    let before = std::fs::read_to_string(&packed).expect("packed refs");
    let shown = engine.rt.block_on(repo.refreshed(Scopes::STASHES)).expect("list");
    let drop = |at: &str, oid: &str| {
        let mut entry = shown
            .stashes
            .iter()
            .find(|s| s.oid == oid.trim())
            .expect("listed")
            .clone();
        entry.selector = at.to_owned();
        engine.rt.block_on(repo.write(WriteOp::drop_stash(&entry)))
    };
    let lock = common.join("packed-refs.lock");
    std::fs::File::create_new(&lock).expect("another packer");
    drop("stash@{1}", &first).expect_err("packed refs are locked");
    std::fs::remove_file(lock).expect("release");
    drop("stash@{0}", &first).expect_err("the selected position changed");
    let mismatched = before.replace(second.trim(), first.trim());
    std::fs::write(&packed, &mismatched).expect("simulate a stale reflog");
    drop("stash@{1}", &first).expect_err("the tip no longer matches the log");
    assert_eq!(std::fs::read_to_string(&packed).expect("unchanged"), mismatched);
    std::fs::write(&packed, &before).expect("restore tip");
    drop("stash@{1}", &first).expect("drop below the packed tip");
    assert!(!common.join("refs/stash").exists());
    assert_eq!(git_ok(&dir, &["stash", "list", "--format=%H"]), second);
    drop("stash@{0}", &second).expect("drop the last packed entry");
    assert!(
        !support::git(&dir, &["rev-parse", "--verify", "refs/stash"])
            .status
            .success()
    );
    assert!(!common.join("logs/refs/stash").exists());
    assert_eq!(
        std::fs::read_to_string(packed).expect("other packed refs"),
        before.replace(&format!("{} refs/stash\n", second.trim()), "")
    );
}

#[test]
fn queued_stash_drop_respects_the_git_lock_and_updates_the_tip() {
    let engine = engine(|_| {});
    let (repo, dir) = demo("stash-locked", &engine);
    let prior = git_ok(&dir, &["rev-parse", "refs/stash"]);
    std::fs::write(dir.join("b.py"), "new work\n").expect("worktree");
    git_ok(&dir, &["stash", "push", "-m", "top", "--", "b.py"]);
    let tip = git_ok(&dir, &["rev-parse", "refs/stash"]);
    let shown = engine.rt.block_on(repo.refreshed(Scopes::STASHES)).expect("list");
    let drop_tip = || {
        engine
            .rt
            .block_on(repo.write(WriteOp::drop_stash(&shown.stashes[0])))
    };
    let lock = repo.paths().common_dir.join("refs/stash.lock");
    std::fs::File::create_new(&lock).expect("another writer");
    let error = drop_tip().expect_err("another writer owns the lock");
    assert!(error.to_string().contains("Stash kept"), "{error}");
    assert_eq!(git_ok(&dir, &["rev-parse", "refs/stash"]), tip);
    std::fs::remove_file(&lock).expect("release");
    drop_tip().expect("drop the top entry");
    assert_eq!(git_ok(&dir, &["rev-parse", "refs/stash"]), prior);
    assert_eq!(git_ok(&dir, &["rev-parse", "stash@{0}"]), prior);
    let shown = engine
        .rt
        .block_on(repo.refreshed(Scopes::STASHES))
        .expect("last entry");
    engine
        .rt
        .block_on(repo.write(WriteOp::drop_stash(&shown.stashes[0])))
        .expect("last stash");
    assert!(git_ok(&dir, &["stash", "list"]).is_empty());
}

#[test]
fn live_rows_follow_even_a_refresh_the_actor_has_not_seen_yet() {
    let engine = support::engine_on(driven_runtime(), |_| {});
    let (repo, dir) = demo("queued-refresh", &engine);
    engine.rt.block_on(async {
        let scopes = Scopes::STAGED | Scopes::STATUS;
        let _shown = repo.interest(scopes);
        repo.refreshed(scopes).await.expect("first read");
        let cancel = ned_base::CancelToken::detached();
        let readme = RepoPath::from("README.md");
        for scope in [Scopes::STAGED, Scopes::STATUS] {
            let before = repo.snapshot();
            assert!(before.rows_ready(scope));
            if scope == Scopes::STATUS {
                assert!(!before.status.entries.iter().any(|e| e.path == readme));
                std::fs::write(readme.under(&dir), "edited\n").expect("edit a tracked file");
            }
            // The single-threaded actor cannot publish pending until this task yields.
            let mut refresh = std::pin::pin!(repo.refreshed(scope));
            assert!(futures_util::poll!(&mut refresh).is_pending());
            let mut rows = std::pin::pin!(repo.live_rows(scope, &cancel));
            assert!(futures_util::poll!(&mut rows).is_pending(), "{scope:?}");
            let live = rows.await.expect("the requested rows");
            assert!(live.rows_ready(scope));
            // Porcelain can deliver the edited file before the upstream count completes STATUS.
            if scope == Scopes::STATUS {
                assert!(live.status.entries.iter().any(|e| e.path == readme));
            } else {
                assert!(live.refreshed(scope) > before.refreshed(scope));
            }
            let after = refresh.await.expect("the complete refresh");
            assert!(after.refreshed(scope) > before.refreshed(scope));
        }
    });
}

#[test]
fn a_worktree_in_a_moved_ones_place_gets_its_own_actor() {
    let engine = engine(|_| {});
    let (_, dir) = demo("worktree-moved", &engine);
    let open = |name: &str| {
        engine
            .rt
            .block_on(engine.service.open(&dir.with_file_name(name)))
            .expect("the worktree opens")
    };
    git_ok(&dir, &["worktree", "add", "-qb", "first", "../linked"]);
    let first = open("linked");
    assert!(open("linked").same(&first), "one actor per worktree");
    git_ok(&dir, &["worktree", "move", "../linked", "../moved"]);
    git_ok(&dir, &["worktree", "add", "-qb", "second", "../linked"]);
    let second = open("linked");
    assert_eq!(second.paths().worktree, first.paths().worktree);
    assert_ne!(second.paths().git_dir, first.paths().git_dir);
    assert_eq!(second.branch().as_deref(), Some("second"));
    assert!(
        open("linked").same(&second),
        "the new actor is the worktree's now"
    );
    let listed = engine.service.repos();
    let at_linked: Vec<_> = listed
        .iter()
        .filter(|r| r.paths().worktree == first.paths().worktree)
        .collect();
    assert!(matches!(at_linked[..], [r] if r.same(&second)));
    assert_eq!(open("moved").paths().git_dir, first.paths().git_dir);
}

/// Waits for work already queued. A future watch debounce does not count as work here.
fn settle(engine: &Engine, repo: &RepoHandle) {
    engine.watch.flush();
    assert!(
        wait_until(Duration::from_secs(10), || {
            engine.watch.is_idle() && engine.rt.block_on(repo.is_idle())
        }),
        "the repository settles"
    );
}

/// The hub must arm its debounce timers before the clock advances.
fn deliver(engine: &Engine, repo: &RepoHandle, clock: &ManualClock) {
    // The first reply also guarantees that the actor subscribed all its watches.
    engine.rt.block_on(repo.is_idle());
    engine.watch.flush();
    let hub_idle = || engine.watch.is_idle();
    assert!(wait_until(Duration::from_secs(10), hub_idle), "watch flush");
    clock.advance(Duration::from_millis(500));
    assert!(wait_until(Duration::from_secs(10), hub_idle), "watch delivery");
    // Process the batches before advancing past the hidden status quiet period.
    engine.rt.block_on(repo.is_idle());
    clock.advance(Duration::from_secs(2));
    settle(engine, repo);
}

/// A poll can discover an edit only after an advance and arm a fresh debounce.
fn deliver_until(engine: &Engine, repo: &RepoHandle, clock: &ManualClock, mut seen: impl FnMut() -> bool) {
    engine.watch.flush();
    assert!(
        wait_until(Duration::from_secs(10), || {
            if !engine.watch.is_idle() {
                return false;
            }
            engine.rt.block_on(repo.is_idle());
            if seen() {
                return true;
            }
            clock.advance(Duration::from_millis(500));
            false
        }),
        "the watch change reached the actor"
    );
    settle(engine, repo);
}

/// Flushing would poll immediately and bypass the recurring poll.
fn deliver_by_polling(
    engine: &Engine,
    repo: &RepoHandle,
    clock: &ManualClock,
    mut seen: impl FnMut() -> bool,
) {
    let hub_idle = || engine.watch.is_idle();
    assert!(wait_until(Duration::from_secs(10), hub_idle), "the hub rests");
    clock.advance(POLL_INTERVAL);
    let mut debounces = 0;
    assert!(
        wait_until(Duration::from_secs(10), || {
            if !engine.watch.is_idle() {
                return false;
            }
            engine.rt.block_on(repo.is_idle());
            if seen() {
                return true;
            }
            // Stop before the next poll so only the first one can find the edit.
            if debounces < 3 {
                debounces += 1;
                clock.advance(Duration::from_millis(500));
            }
            false
        }),
        "the poll found the change"
    );
    settle(engine, repo);
}

#[test]
fn a_hidden_status_never_schedules_an_index_write() {
    let engine = engine(|config| config.index_quiet = Some(Duration::ZERO));
    let (repo, dir) = demo("hidden-status-upkeep", &engine);
    support::aged(&dir.join("README.md"), support::CHANGED);
    let dirty = || git_ok(&dir, &["diff-files", "--name-only"]).contains("README.md");
    assert!(dirty(), "unchanged file with stale index metadata");
    let _open = repo.keep_status_current();
    settle(&engine, &repo);
    assert!(repo.snapshot().stale.is_empty());
    assert_eq!(repo.stats().index_refreshes, 0);
    assert!(dirty());
    engine
        .rt
        .block_on(repo.write(WriteOp::stage(&[RepoPath::from("a.txt")])))
        .expect("stage");
    assert_eq!(repo.stats().writes, 1, "only the user's write");
}

#[test]
fn a_shown_status_can_preempt_another_that_starts_or_becomes_hidden() {
    let hold_status = r#"case " $* " in
  *" status "*) if test -f .git/hold-status; then
    touch .git/status-started
    while test -f .git/hold-status; do sleep 0.05; done
  fi ;;
esac"#;
    for (name, start_hidden) in [("started-hidden", true), ("started-shown", false)] {
        let bin = scratch(&format!("{name}-bin"));
        let engine = engine(|config| {
            config.git = git_wrapper(&bin.join("slow-status"), GitHook::Before(hold_status));
            config.refresh_cap = 1;
        });
        let (hidden, dir) = demo(name, &engine);
        let (other, _other_dir) = demo(&format!("{name}-other"), &engine);
        let _open = hidden.keep_status_current();
        let mut shown = Some(hidden.interest(Scopes::STATUS_BUFFER));
        settle(&engine, &hidden);
        if start_hidden {
            shown.take();
        }
        let hold = dir.join(".git/hold-status");
        std::fs::write(&hold, "").expect("hold the hidden status");
        std::fs::write(dir.join("later.txt"), "new").expect("a worktree change");
        assert!(wait_until(Duration::from_secs(10), || dir
            .join(".git/status-started")
            .exists()));
        drop(shown);
        let _other_shown = other.interest(Scopes::STATUS_BUFFER);
        let preempted = wait_until(Duration::from_secs(10), || {
            other.snapshot().status.untracked().count() == 2
                && !hidden.snapshot().pending.contains(Scopes::HEAD)
        });
        std::fs::remove_file(hold).expect("release the hidden status");
        assert!(
            preempted,
            "the shown repository refreshes while the hidden status is blocked"
        );
        settle(&engine, &hidden);
        assert!(
            hidden
                .snapshot()
                .status
                .untracked()
                .any(|p| p.as_bytes() == b"later.txt")
        );
    }
}

#[test]
fn cancelled_hidden_reads_leave_io_free_and_stop_before_the_next_file() {
    if !ned_platform::test_tools::unix_only("Blocking a file read with a FIFO requires Unix.") {
        return;
    }
    let engine = engine(|config| config.refresh_cap = 2);
    let (other, _other_dir) = demo("io-shown", &engine);
    let mut hidden = Vec::new();
    let mut interests = Vec::new();
    let mut blocked = Vec::new();
    let mut next_files = Vec::new();
    let mut dirs = Vec::new();
    for name in ["io-first", "io-second"] {
        let (repo, dir) = demo(name, &engine);
        let rebase = dir.join(".git/rebase-merge");
        std::fs::create_dir(&rebase).expect("rebase state");
        let first = rebase.join("head-name");
        let second = rebase.join("onto");
        assert!(
            Command::new("mkfifo")
                .arg(&first)
                .arg(&second)
                .status()
                .expect("mkfifo")
                .success()
        );
        interests.push(repo.keep_status_current());
        hidden.push(repo);
        next_files.push(second);
        dirs.push(dir);
        let (send, opened) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(std::fs::OpenOptions::new().write(true).open(first));
        });
        blocked.push(opened);
    }
    // Opening the FIFO proves the reader arrived. Hold the writer open through cancellation.
    let writers: Vec<_> = blocked
        .into_iter()
        .map(|opened| {
            opened
                .recv_timeout(Duration::from_secs(10))
                .expect("reader started")
                .expect("writer")
        })
        .collect();
    drop(interests);
    for repo in &hidden {
        assert!(
            engine.rt.block_on(repo.is_idle()),
            "the actor cancelled its hidden read"
        );
    }
    let shown = engine.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), other.refreshed(Scopes::STATUS)).await
    });
    drop(writers);
    let stopped = wait_until(Duration::from_secs(2), || engine.cpu.is_idle());
    // Release any reader that went on to the second file even on a failed assertion.
    for path in next_files {
        let _ = std::fs::OpenOptions::new().read(true).write(true).open(path);
    }
    assert!(stopped, "a cancelled worker went on to read onto");
    let snapshot = shown
        .expect("foreground status queued behind cancelled reads")
        .expect("status");
    assert_eq!(snapshot.status.untracked().count(), 2);
}

#[test]
fn ignored_writes_skip_refresh_but_tracked_children_still_refresh() {
    let clock = Arc::new(ManualClock::new());
    let engine = support::engine_with_clock(support::base_env(), clock.clone(), |_| {});
    let (repo, dir) = demo("ignored-writes", &engine);
    std::fs::write(dir.join(".gitignore"), "/src/\n").expect("ignore src");
    std::fs::write(dir.join("src/output.log"), "before\n").expect("create the log");
    let _shown = repo.interest(Scopes::STATUS | Scopes::UNSTAGED);
    deliver(&engine, &repo, &clock);
    let before = repo.stats().refreshes;
    std::fs::write(dir.join("src/output.log"), "ignored\n").expect("edit the ignored log");
    deliver(&engine, &repo, &clock);
    assert_eq!(repo.stats().refreshes, before);
    std::fs::write(dir.join("src/lib.rs"), "tracked\n").expect("edit a tracked file under src");
    deliver_until(&engine, &repo, &clock, || repo.stats().refreshes > before);
    assert!(
        repo.snapshot()
            .unstaged
            .file(&RepoPath::from("src/lib.rs"))
            .is_some()
    );
}

#[test]
fn watches_and_polls_report_each_index_change_without_a_staged_diff_refresh() {
    for poll in [false, true] {
        let clock = Arc::new(ManualClock::new());
        let engine = support::engine_with_clock(support::base_env(), clock.clone(), |_| {});
        if poll {
            engine.watch.set_max_watches(0);
        }
        let (repo, dir) = demo("refresh-index-changed", &engine);
        // Over-budget watches need an interested view. HEAD alone leaves the staged diff stale.
        let _branch = poll.then(|| repo.interest(Scopes::HEAD));
        deliver(&engine, &repo, &clock);
        let before = repo.stats().refreshes;
        if poll {
            assert!(engine.watch.stats().polled > 0, "the budget forced polling");
        }
        for file in ["new.txt", "a.txt"] {
            let mut events = repo.subscribe();
            git_ok(&dir, &["add", file]);
            if poll {
                deliver_by_polling(&engine, &repo, &clock, || saw_index_change(&mut events));
            } else {
                deliver_until(&engine, &repo, &clock, || saw_index_change(&mut events));
            }
            assert!(repo.snapshot().stale.contains(Scopes::STAGED));
        }
        assert_eq!(repo.stats().refreshes, before, "no view asked for the index");
    }
}

fn saw_index_change(events: &mut tokio::sync::broadcast::Receiver<RepoEvent>) -> bool {
    std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(event, RepoEvent::IndexChanged))
}

fn by_file(snapshot: &ned_git::RepoSnapshot) -> (Vec<String>, Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let status = snapshot
        .status
        .entries
        .iter()
        .map(|e| format!("{:?}", e))
        .collect();
    let raw = |diff: &ned_git::parse::diff::DiffSet| diff.files.iter().map(|f| f.raw().to_vec()).collect();
    (status, raw(&snapshot.unstaged), raw(&snapshot.staged))
}

/// Freeze the engine so the planner's one-second hold covers the write. Watches use real time.
fn targeted_engine() -> Engine {
    let watch = ned_platform::watch::WatchHub::start(Arc::new(ned_base::RealClock)).expect("watch hub");
    support::engine_with_watch(support::runtime(), Arc::new(ManualClock::new()), watch, |_| {})
}

fn hold_after_index_change(dir: &Path) {
    support::install_hook(
        dir,
        "post-index-change",
        "#!/bin/sh\necho ready > .git/written\nwhile test ! -f .git/release; do sleep 0.02; done\n",
    );
}

#[test]
fn an_index_notification_before_git_exits_keeps_the_read_targeted() {
    let engine = targeted_engine();
    let (repo, dir) = demo("refresh-early-index", &engine);
    hold_after_index_change(&dir);
    let _shown = repo.interest(Scopes::STATUS_BUFFER);
    engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a refresh");
    settle(&engine, &repo);
    let before = repo.stats();
    let mut events = repo.subscribe();
    let stage = {
        let repo = repo.clone();
        engine
            .rt
            .spawn(async move { repo.write(WriteOp::stage(&[RepoPath::from("a.txt")])).await })
    };
    let written = dir.join(".git/written");
    let notified = wait_until(Duration::from_secs(10), || {
        written.exists() && saw_index_change(&mut events)
    });
    std::fs::write(dir.join(".git/release"), "").expect("release the hook");
    let outcome = engine
        .rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(10), stage).await })
        .expect("staging finished after the hook was released")
        .expect("joined")
        .expect("staged");
    assert!(notified, "the watch reported the index while git was running");
    assert!(
        wait_until(Duration::from_secs(10), || repo.snapshot().writes
            >= outcome.write),
        "the snapshot reconciles the write"
    );
    let merged = by_file(&repo.snapshot());
    assert_eq!(repo.stats().targeted, before.targeted + 1);
    assert_eq!(repo.stats().refreshes, before.refreshes + 1);
    let full = engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a full read");
    assert_eq!(merged, by_file(&full));
}

#[test]
fn own_writes_are_reconciled_by_targeted_reads_that_equal_full_ones() {
    let engine = targeted_engine();
    // The only notifications during staging should come from the index writes.
    let root = scratch("refresh-targeted");
    fixture("demo", &root);
    let dir = root.join("demo");
    std::fs::write(dir.join("src/lib.rs"), "fn main() {}\n").expect("a change in a directory");
    let repo = engine
        .rt
        .block_on(engine.service.open(&dir))
        .expect("the demo opens");
    let _shown = repo.interest(Scopes::STATUS_BUFFER);
    engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a refresh");
    settle(&engine, &repo);
    let before = repo.stats();
    for (op, check) in [
        (WriteOp::stage(&[RepoPath::from("a.txt")]), "a.txt staged"),
        (
            WriteOp::unstage(&[RepoPath::from("b.py")], false),
            "b.py unstaged",
        ),
        (
            WriteOp::stage_untracked(&[RepoPath::from("new.txt")], false),
            "new.txt added",
        ),
        (WriteOp::stage(&[RepoPath::from("src")]), "a directory staged"),
    ] {
        let targeted = repo.stats().targeted;
        let mut events = repo.subscribe();
        let outcome = engine
            .rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(10), repo.write(op)).await })
            .expect("the write finished")
            .expect(check);
        assert!(
            wait_until(Duration::from_secs(10), || repo.snapshot().writes
                >= outcome.write),
            "{check}: reconciled"
        );
        assert_eq!(repo.stats().targeted, targeted + 1, "{check}: one targeted read");
        let merged = by_file(&repo.snapshot());
        let full = engine
            .rt
            .block_on(repo.refreshed(Scopes::all()))
            .expect("a full read");
        assert_eq!(
            merged,
            by_file(&full),
            "{check}: the targeted read equals a full one"
        );
        assert!(
            wait_until(Duration::from_secs(10), || saw_index_change(&mut events)),
            "{check}: index watch reported the write"
        );
        settle(&engine, &repo);
    }
    let after = repo.stats();
    assert_eq!(after.targeted, before.targeted + 4, "{before:?} → {after:?}");
    let snapshot = repo.snapshot();
    assert!(snapshot.staged.file(&RepoPath::from("new.txt")).is_some());
    assert!(snapshot.unstaged.file(&RepoPath::from("a.txt")).is_none());
    assert!(snapshot.staged.file(&RepoPath::from("src/lib.rs")).is_some());
}

#[test]
fn another_process_staging_right_before_a_write_shows() {
    let bin = scratch("refresh-meddle-bin");
    let trigger = bin.join("trigger");
    let meddle = git_wrapper(
        &bin.join("meddle-git"),
        GitHook::Before(include_str!("../../../tests/data/git/bin/meddle-git")),
    );
    let engine = engine(|config| config.git = meddle);
    let (repo, dir) = demo("refresh-meddle", &engine);
    engine
        .env
        .set_user_var("NED_TEST_MEDDLE", Some(dir.join("new.txt").into_os_string()));
    engine
        .env
        .set_user_var("NED_TEST_MEDDLE_TRIGGER", Some(trigger.clone().into_os_string()));
    let _shown = repo.interest(Scopes::STATUS_BUFFER);
    engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a refresh");
    settle(&engine, &repo);
    let before = repo.stats();
    std::fs::write(&trigger, b"").expect("the other process is ready");
    let outcome = engine
        .rt
        .block_on(repo.write(WriteOp::stage(&[RepoPath::from("a.txt")])))
        .expect("staged");
    assert!(!trigger.exists(), "the other process staged first");
    assert!(
        wait_until(Duration::from_secs(10), || repo.snapshot().writes
            >= outcome.write),
        "reconciled"
    );
    settle(&engine, &repo);
    let snapshot = repo.snapshot();
    assert_eq!(
        repo.stats().targeted,
        before.targeted,
        "the index changed beyond the write's files: no targeted read"
    );
    assert!(snapshot.staged.file(&RepoPath::from("new.txt")).is_some());
    assert!(snapshot.stale.is_empty());
    let full = engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a full read");
    assert_eq!(by_file(&snapshot), by_file(&full));
}

fn index_with(dir: &Path, file: &str) -> Vec<u8> {
    let copy = dir.parent().expect("the fixture root").join("index.other");
    std::fs::copy(dir.join(".git/index"), &copy).expect("a copy of the index");
    let status = support::git_command(dir)
        .args(["add", "--", file])
        .env("GIT_INDEX_FILE", &copy)
        .status()
        .expect("git runs");
    assert!(status.success());
    std::fs::read(&copy).expect("the other index")
}

#[test]
fn another_process_staging_while_a_write_waits_for_its_lock_shows() {
    let engine = engine(|_| {});
    let (repo, dir) = demo("refresh-lock-race", &engine);
    let _shown = repo.interest(Scopes::STATUS_BUFFER);
    engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a refresh");
    settle(&engine, &repo);
    let staged_elsewhere = index_with(&dir, "new.txt");
    let lock = dir.join(".git/index.lock");
    std::fs::write(&lock, b"").expect("another process takes the lock");
    let mut events = repo.subscribe();
    let stage = {
        let repo = repo.clone();
        engine
            .rt
            .spawn(async move { repo.write(WriteOp::stage(&[RepoPath::from("a.txt")])).await })
    };
    assert_eq!(
        support::wait_for_busy(&engine, &mut events),
        repo.paths().git_dir.join("index.lock")
    );
    // Git publishes the new index and releases the lock in one rename.
    std::fs::write(&lock, &staged_elsewhere).expect("its new index");
    std::fs::rename(&lock, dir.join(".git/index")).expect("and lets go");
    let outcome = engine.rt.block_on(stage).expect("joined").expect("staged");
    assert!(
        wait_until(Duration::from_secs(10), || repo.snapshot().writes
            >= outcome.write),
        "reconciled"
    );
    settle(&engine, &repo);
    let snapshot = repo.snapshot();
    assert!(snapshot.staged.file(&RepoPath::from("a.txt")).is_some());
    assert!(
        snapshot.staged.file(&RepoPath::from("new.txt")).is_some(),
        "the other process's staging shows"
    );
    assert!(snapshot.stale.is_empty() && !snapshot.busy);
    let full = engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a full read");
    assert_eq!(by_file(&snapshot), by_file(&full));
}

#[test]
fn a_write_that_completes_a_rename_is_read_in_full() {
    let engine = engine(|_| {});
    let dir = scratch("refresh-rename");
    fixture("demo", &dir);
    let dir = dir.join("demo");
    std::fs::copy(dir.join("src/lib.rs"), dir.join("moved.rs")).expect("a copy");
    git_ok(&dir, &["add", "moved.rs"]);
    std::fs::remove_file(dir.join("src/lib.rs")).expect("the original goes");
    let repo = engine
        .rt
        .block_on(engine.service.open(&dir))
        .expect("the demo opens");
    let _shown = repo.interest(Scopes::STATUS_BUFFER);
    engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a refresh");
    settle(&engine, &repo);
    let outcome = engine
        .rt
        .block_on(repo.write(WriteOp::stage(&[RepoPath::from("src/lib.rs")])))
        .expect("the deletion is staged");
    assert!(
        wait_until(Duration::from_secs(10), || repo.snapshot().writes
            >= outcome.write),
        "reconciled"
    );
    let snapshot = repo.snapshot();
    let moved = snapshot
        .staged
        .file(&RepoPath::from("moved.rs"))
        .expect("moved.rs is staged")
        .1;
    assert_eq!(
        moved.orig,
        Some(RepoPath::from("src/lib.rs")),
        "the staged diff shows the rename git sees"
    );
    let full = engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a full read");
    assert_eq!(by_file(&snapshot), by_file(&full));
}

fn upkeep_engine() -> (Engine, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new());
    let engine = upkeep_engine_on(support::runtime(), clock.clone());
    (engine, clock)
}

// Only upkeep should respond to advancing the clock, without concurrent watch events.
fn upkeep_engine_on(rt: tokio::runtime::Runtime, clock: Arc<dyn Clock>) -> Engine {
    support::engine_with_watch(rt, clock, ned_platform::watch::WatchHub::inert(), |config| {
        config.index_quiet = Some(Duration::from_secs(2))
    })
}

#[test]
fn index_upkeep_waits_for_an_interactive_rebase_to_finish() {
    let (engine, clock) = upkeep_engine();
    let (repo, dir) = demo("refresh-rebase", &engine);
    git_ok(&dir, &["stash", "push", "-q", "-u"]);
    assert!(engine.rt.block_on(repo.is_idle()));
    let _shown = repo.interest(Scopes::STATUS);
    clock.advance(Duration::from_secs(1));
    settle(&engine, &repo);

    let classes = Classes::INDEX | Classes::WORKTREE | Classes::REFS | Classes::SEQUENCER | Classes::EDITOR;
    let inv = Invocation::new(classes, ["rebase", "-i", "HEAD~2"]);
    let (op, editor) = WriteOp::with_editor(inv, "GIT_SEQUENCE_EDITOR", Editor::Sleeping);
    let writer = repo.clone();
    let rebase = engine.rt.spawn(async move { writer.write(op).await });
    let session = engine
        .rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(10), editor.opened()).await })
        .expect("the todo list opens in time")
        .expect("the todo list opens");
    let todo = std::fs::read_to_string(session.file()).expect("the todo list");
    std::fs::write(session.file(), todo.replacen("\npick ", "\nfixup ", 1)).expect("fix up Add helper");

    // Git releases the index while waiting for the list and may need it back at any moment.
    let stale = || git_ok(&dir, &["diff-files", "--name-only"]);
    support::aged(&dir.join("README.md"), support::CHANGED);
    support::aged(&dir.join("a.txt"), support::CHANGED);
    // The second read runs while upkeep requested by the first would be due.
    for _ in 0..2 {
        clock.advance(Duration::from_secs(2));
        let snapshot = engine.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), repo.refreshed(Scopes::STATUS))
                .await
                .expect("the editor leaves status reads free to run")
                .expect("status")
        });
        assert_eq!(snapshot.error, None);
    }
    assert_eq!(repo.stats().index_refreshes, 0);
    assert!(stale().contains("a.txt"));
    // Git refreshes a.txt itself when it resumes. Make it stale again before Git exits.
    let hook = dir.join(".git/hooks/post-rewrite");
    std::fs::create_dir_all(dir.join(".git/hooks")).expect("the hooks' folder");
    std::fs::write(&hook, "#!/bin/sh\ntouch -t 200101010000 a.txt\n").expect("post-rewrite");
    ned_platform::test_tools::set_mode(&hook, 0o755).expect("executable");
    session.finish(true).expect("accept the list");
    let outcome = engine.rt.block_on(rebase).expect("joined").expect("rebased");
    assert_eq!(outcome.write, 1, "the rebase finished before upkeep");
    assert!(git_ok(&dir, &["show", "HEAD:src/lib.rs"]).contains("fn helper"));
    assert_eq!(
        git_ok(&dir, &["log", "-2", "--format=%s"]),
        "Update readme [docs]\nInitial commit\n"
    );

    settle(&engine, &repo);
    support::aged(&dir.join("README.md"), support::COMMITTED);
    assert!(stale().contains("a.txt"), "the hook ran");
    clock.advance(Duration::from_secs(2));
    settle(&engine, &repo);
    assert_eq!(repo.stats().index_refreshes, 1, "upkeep resumes after the rebase");
    assert!(!stale().contains("a.txt"), "upkeep refreshed the index");
}

/// Keep the next index stat queued until the returned guard drops.
fn hold_io(engine: &Engine) -> impl Drop {
    let mut holds = Vec::new();
    for _ in 0..ned_base::PoolConfig::small().io_workers {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let job = engine
            .cpu
            .run(ned_base::Prio::Io, ned_base::CancelToken::detached(), move |_| {
                let _ = wait.recv();
            });
        holds.push((release, job));
    }
    holds
}

#[test]
fn stash_tip_probes_report_activity_and_release_the_writer_on_timeout_or_stop() {
    for (initial, stop) in [(true, false), (false, false), (true, true), (false, true)] {
        let bin = scratch("held-stash-tip-bin");
        let script = r#"case " $* " in
            *" rev-parse -q --verify refs/stash "*)
                if test -f .git/hold; then
                    : > .git/checking
                    exec sleep 60
                fi ;;
            *" stash push "*)
                echo attempt >> .git/attempts
                : > .git/hold
                echo "fatal: Unable to create '.git/index.lock': File exists." >&2
                exit 128 ;;
        esac"#;
        let engine = support::engine_on(driven_runtime(), |cfg| {
            cfg.git = git_wrapper(&bin.join("wrap"), GitHook::Before(script));
        });
        let (repo, dir) = support::open_fixture("changes", "held-stash-tip", &engine);
        if initial {
            std::fs::write(dir.join(".git/hold"), "").unwrap();
        }
        let push = WriteOp::stash_push(&[], None);
        let activity = push.invocation().observe();
        let cancel = ned_base::CancelToken::detached();
        engine.rt.block_on(async {
            let mut write = std::pin::pin!(repo.write_cancellable(push, cancel.clone()));
            while !dir.join(".git/checking").exists() {
                assert!(futures_util::poll!(&mut write).is_pending());
                tokio::task::yield_now().await;
            }
            assert_eq!(
                activity.borrow().probe,
                Some("git rev-parse -q --verify refs/stash")
            );
            tokio::time::pause();
            let budget = if stop {
                cancel.cancel();
                Duration::from_secs(2)
            } else {
                Duration::from_secs(60)
            };
            let result = tokio::time::timeout(budget, write)
                .await
                .expect("bounded tip check");
            tokio::time::resume();
            let err = result.unwrap_err();
            let attempts = dir.join(".git/attempts");
            if initial {
                if stop {
                    assert_eq!(err, ned_git::GitError::Cancelled);
                } else {
                    assert!(err.to_string().contains("timed out"), "{err}");
                }
                assert!(!attempts.exists());
            } else {
                assert!(err.to_string().contains("index.lock"), "{err}");
                assert!(err.to_string().contains("may have saved a stash"), "{err}");
                assert_eq!(std::fs::read(attempts).unwrap(), b"attempt\n");
            }
            repo.write(WriteOp::stage(&[RepoPath::from("a.txt")]))
                .await
                .unwrap();
        });
        assert!(git_ok(&dir, &["stash", "list"]).is_empty());
    }
}

#[test]
fn a_completed_write_releases_the_lane_on_stop_or_index_timeout() {
    for stop in [true, false] {
        let clock = Arc::new(ManualClock::new());
        let engine = upkeep_engine_on(driven_runtime(), clock.clone());
        let (repo, dir) = demo("held-final-stat", &engine);
        assert!(engine.rt.block_on(repo.is_idle()));
        clock.advance(Duration::from_secs(1));
        let cancel = ned_base::CancelToken::detached();
        let path = RepoPath::from("new.txt");
        let before = engine.rt.block_on(repo.refreshed(Scopes::STAGED)).unwrap();
        assert!(before.staged.file(&path).is_none());
        hold_after_index_change(&dir);
        let op = WriteOp::raw(Invocation::new(Classes::INDEX, ["add", "--", "new.txt"]));
        let mut add = std::pin::pin!(repo.write_cancellable(op, cancel.clone()));
        engine.rt.block_on(async {
            assert!(futures_util::poll!(&mut add).is_pending());
            while !dir.join(".git/written").exists() {
                tokio::task::yield_now().await;
                assert!(futures_util::poll!(&mut add).is_pending());
            }
            clock.advance(Duration::from_secs(2));
            let holds = hold_io(&engine);
            std::fs::write(dir.join(".git/release"), "").unwrap();
            while repo.stats().writes == 0 {
                tokio::task::yield_now().await;
            }
            assert!(engine.cpu.in_flight() > ned_base::PoolConfig::small().io_workers);
            assert!(futures_util::poll!(&mut add).is_pending());
            tokio::time::pause();
            let budget = if stop {
                cancel.cancel();
                Duration::from_millis(100)
            } else {
                Duration::from_secs(60)
            };
            let done = tokio::time::timeout(budget, add)
                .await
                .expect("Git already exited");
            assert!(done.unwrap().output.success());
            tokio::time::resume();
            drop(holds);
            let after = repo.refreshed(Scopes::STAGED).await.unwrap();
            assert!(after.staged.file(&path).is_some());
        });
    }
}

fn before_index_check(engine: &Engine, clock: &ManualClock, name: &str) -> (RepoHandle, Scratch, Interest) {
    let (repo, dir) = demo(name, engine);
    support::aged(&dir.join("README.md"), support::CHANGED);
    // Let the actor set the initial scan deadline before advancing past it.
    assert!(engine.rt.block_on(repo.is_idle()));
    let shown = repo.interest(Scopes::STATUS);
    clock.advance(Duration::from_secs(1));
    settle(engine, &repo);
    assert_eq!(repo.stats().index_refreshes, 0);
    (repo, dir, shown)
}

#[test]
fn an_index_check_that_falls_due_before_sleep_needs_no_other_message() {
    #[derive(Default)]
    struct UpkeepClock {
        time: ManualClock,
        after_read: Mutex<Option<Instant>>,
    }

    impl Clock for UpkeepClock {
        fn now(&self) -> Instant {
            let now = self.time.now();
            if let Some(deadline) = self.after_read.lock().take() {
                self.time.advance_to(deadline);
            }
            now
        }

        fn sleep_until(&self, at: Instant) -> futures_util::future::BoxFuture<'static, ()> {
            self.time.sleep_until(at)
        }
    }

    let clock = Arc::new(UpkeepClock::default());
    let engine = upkeep_engine_on(driven_runtime(), clock.clone());
    let (repo, _dir, _shown) = before_index_check(&engine, &clock.time, "refresh-deadline");
    let mut events = repo.subscribe();
    // Let the deadline pass between reading the clock and sleeping.
    // Ignore the idle reply because the timer may fire before it arrives.
    *clock.after_read.lock() = Some(clock.time.next_deadline().expect("an index check is due"));
    engine.rt.block_on(repo.is_idle());
    // Polling is_idle here would wake the actor and mask a lost timer.
    engine.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while repo.stats().writes == 0 {
                events.recv().await.expect("repository event");
            }
        })
        .await
        .expect("the timer alone must wake the index check");
    });
    settle(&engine, &repo);
    assert_eq!(repo.stats().index_refreshes, 1);
}

#[test]
fn an_unreadable_stash_list_leaves_the_rest_of_the_refresh() {
    let engine = engine(|_| {});
    let (repo, dir) = demo("refresh-stash-unreadable", &engine);
    std::fs::write(dir.join("a.txt"), "stashed\n").expect("a change");
    git_ok(&dir, &["stash", "push", "-qm", "kept"]);
    settle(&engine, &repo);
    let _shown = repo.interest(Scopes::STATUS_BUFFER);
    engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a refresh");
    let stashes = repo.snapshot().stashes.len();
    assert!(stashes > 0, "the new stash shows");
    let oid = git_ok(&dir, &["rev-parse", "refs/stash"]);
    let objects = dir.join(git_ok(&dir, &["rev-parse", "--git-path", "objects"]).trim());
    let oid = oid.trim();
    let object = objects.join(&oid[..2]).join(&oid[2..]);
    let saved = std::fs::read(&object).expect("the stash's commit");
    std::fs::remove_file(&object).expect("the stash's commit goes");
    assert!(
        !support::git(&dir, &["stash", "list"]).status.success(),
        "git cannot list the stashes"
    );
    let snapshot = engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("the rest of the refresh goes on");
    assert!(snapshot.error.is_some());
    assert_eq!(snapshot.failed, Scopes::STASHES);
    assert_eq!(snapshot.stashes.len(), stashes, "the list shown stays");
    std::fs::write(object, saved).expect("restore the stash");
    std::fs::write(dir.join("a.txt"), "unrelated edit").expect("edit");
    assert!(
        wait_until(Duration::from_secs(10), || repo.snapshot().failed.is_empty()),
        "the unrelated edit retried the failed stash read"
    );
    let snapshot = repo.snapshot();
    assert!(snapshot.error.is_none() && snapshot.failed.is_empty());
}
