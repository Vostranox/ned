// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Exclude async command spans from core stall timings because they include time spent waiting.

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "a bench stops at its first broken expectation; this thread waits for git as a user would, never on the core"
)]

use std::cell::RefCell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use ned_agents::review::buffer;
use ned_agents::review::model::Counts;
use ned_app::headless::{ClockMode, Harness, HarnessOpts, ext};
use ned_base::budget::{self, SpanId, bench_report};
use ned_base::{BufferId, CancelToken};
use ned_core::AsyncCx;
use ned_core::buffer::BufferFlags;
use ned_core::edit::commit::commit_buffer;
use ned_core::files::{save, visit};
use ned_core::list::target::selected_window;
use ned_core::runtime::TaskScope;
use ned_core::value::Value;
use ned_git::checkpoint::CheckpointRef;
use ned_git::{GitService, RepoHandle};
use ned_text::Selection;

const LIMIT: Duration = Duration::from_secs(120);

fn harness() -> Harness {
    Harness::new(HarnessOpts {
        clock: ClockMode::Real,
        services: ext::services("git"),
        ..HarnessOpts::default()
    })
    .expect("a harness")
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn median(mut values: Vec<Duration>) -> Duration {
    values.sort();
    values[values.len() / 2]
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

fn repository(h: &mut Harness, name: &str, files: impl FnOnce(&Path)) -> PathBuf {
    let dir = h.fixture().dir().join(name);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    let root = ned_platform::path::canonical(&dir).expect("canonical");
    git(h, &root, &["init", "-q", "-b", "main"]);
    // Detached Git maintenance would make instruction counts vary between runs.
    git(h, &root, &["config", "maintenance.auto", "false"]);
    git(h, &root, &["config", "gc.auto", "0"]);
    files(&root);
    aged_tree(&root);
    git(h, &root, &["add", "-A"]);
    git(h, &root, &["commit", "-q", "-m", "Files"]);
    root
}

/// With `GIT_OPTIONAL_LOCKS=0`, Git never refreshes the index on reads.
/// Older mtimes prevent repeated hashing when files and the index share a timestamp.
#[allow(
    clippy::disallowed_types,
    reason = "the fixture is built on the test's thread, never on the core"
)]
fn aged_tree(dir: &Path) {
    for entry in std::fs::read_dir(dir).expect("a directory") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != ".git") {
                aged_tree(&path);
            }
        } else {
            std::fs::File::options()
                .write(true)
                .open(&path)
                .expect("a file")
                .set_modified(
                    std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000),
                )
                .expect("an mtime");
        }
    }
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

fn finish<T: 'static>(h: &mut Harness, f: impl FnOnce(AsyncCx) -> LocalBoxFuture<'static, T> + 'static) -> T {
    let slot = Rc::new(RefCell::new(None));
    let put = Rc::clone(&slot);
    h.update(|cx| {
        cx.spawn(TaskScope::Detached, "bench", move |core| {
            Box::pin(async move {
                let value = f(core).await;
                *put.borrow_mut() = Some(value);
            })
        });
    });
    h.wait_for(|_| slot.borrow().is_some(), LIMIT)
        .expect("the task ends");
    slot.borrow_mut().take().expect("its value")
}

fn checkpoint(h: &Harness, repo: &RepoHandle) -> CheckpointRef {
    h.services_runtime()
        .block_on(
            repo.checkpoints()
                .create("bench", "before", CancelToken::detached()),
        )
        .expect("a checkpoint")
        .at
}

#[test]
fn closing_a_loading_review_never_returns_a_dead_buffer() {
    let mut h = harness();
    let root = repository(&mut h, "loading", |dir| {
        std::fs::write(dir.join("a"), "before").expect("fixture");
    });
    let repo = actor(&mut h, &root);
    let at = checkpoint(&h, &repo);
    std::fs::write(root.join("a"), "after").expect("change");
    finish(&mut h, move |core| {
        Box::pin(async move {
            let mut opening = std::pin::pin!(buffer::open_checkpoint(
                &core,
                repo,
                at,
                None,
                buffer::Opening::default()
            ));
            let mut closed = false;
            let result = futures_util::future::poll_fn(|cx| {
                let step = opening.as_mut().poll(cx);
                if step.is_pending() && !closed {
                    closed = core
                        .update(|cx| {
                            let ed = cx.editor();
                            let Some(b) = ed.buffers.by_name("review: bench/1") else {
                                return false;
                            };
                            if ed.view_showing(b).is_none() {
                                return false;
                            }
                            ed.kill_buffer(b);
                            true
                        })
                        .expect("close the visible review");
                }
                step
            })
            .await;
            assert!(closed, "saw the review during its initial read");
            assert!(matches!(result, Err(ned_core::CmdError::Cancelled)));
        })
    });
}

#[test]
fn a_stale_checkout_does_not_hide_a_later_checkpoint() {
    let mut h = harness();
    let root = repository(&mut h, "main", |dir| {
        std::fs::write(dir.join("a"), "before").expect("fixture");
    });
    for path in ["../a-stale", "../z-live"] {
        git(&mut h, &root, &["worktree", "add", "--detach", path]);
    }
    let parent = root.parent().expect("fixture");
    std::fs::rename(parent.join("a-stale"), parent.join("moved")).expect("move checkout");
    let live = parent.join("z-live");
    let repo = actor(&mut h, &live);
    let at = checkpoint(&h, &repo);
    let id = h.update(|cx| ned_agents::hub::register_external(cx, "claude", "agent", Some(root)));
    let found = finish(&mut h, move |core| {
        Box::pin(async move {
            ned_agents::review::checkpoint::repo_of_session(&core, id, &at)
                .await
                .expect("find checkpoint")
        })
    });
    assert_eq!(found.paths().worktree, live);
}

fn review(h: &mut Harness, repo: &RepoHandle, at: &CheckpointRef) -> BufferId {
    let (repo, at) = (repo.clone(), at.clone());
    finish(h, move |core| {
        Box::pin(async move {
            buffer::open_checkpoint(&core, repo, at, None, buffer::Opening::default())
                .await
                .expect("the review opens")
                .0
        })
    })
}

fn counted(h: &mut Harness, b: BufferId, what: &str, done: impl Fn(Counts) -> bool) {
    h.wait_for(
        |h| {
            h.core()
                .read(|r| buffer::counts(r.editor(), b))
                .ok()
                .flatten()
                .is_some_and(&done)
        },
        LIMIT,
    )
    .unwrap_or_else(|_| panic!("the review never counted {what}"));
}

fn longest_batch() -> Duration {
    budget::report()
        .spans
        .iter()
        .filter(|span| matches!(span.id, SpanId::CoreBatch | SpanId::ServiceApply))
        .map(|span| span.max)
        .max()
        .unwrap_or_default()
}

fn worst_poll(h: &mut Harness) -> Duration {
    h.update(|cx| cx.core().stalls().worst_poll())
}

/// Batches use wall time. Task polls use thread CPU time when available.
fn blocked(h: &mut Harness, run: impl FnOnce(&mut Harness)) -> Duration {
    h.update(|cx| cx.core().stalls().reset_worst());
    budget::reset();
    run(h);
    longest_batch().max(worst_poll(h))
}

/// The core thread's CPU time (the harness runs the core on this thread).
fn core_time() -> Duration {
    ned_platform::thread_cpu_time().expect("a thread CPU clock")
}

fn put_point(h: &mut Harness, at: usize) {
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected_window(ed).expect("a window");
        let v = ed.views.get_mut(view).expect("the window");
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
    });
}

const LINES: usize = 100_000;

const STRIDE: usize = 100;

fn big_text() -> String {
    let mut text = String::with_capacity(LINES * 24);
    for n in 0..LINES {
        let _ = writeln!(text, "line {n} of the big file");
    }
    text
}

fn agent_turn(h: &mut Harness, b: BufferId, run: usize) {
    h.update(|cx| {
        let ranges: Vec<_> = {
            let text = cx.editor().buffers.get(b).expect("the file's buffer").text();
            (0..LINES)
                .step_by(STRIDE)
                .map(|n| text.line_range(u32::try_from(n).expect("a line")))
                .collect()
        };
        let mut tx = cx.edit(b).expect("writable");
        for range in ranges.into_iter().rev() {
            tx.replace(range, &format!("changed by the agent, turn {run}"))
                .expect("replaced");
        }
        commit_buffer(cx, b);
    });
    finish(h, move |core| {
        Box::pin(async move {
            save::save(&core, b, &CancelToken::detached())
                .await
                .expect("saved");
        })
    });
}

fn saved(h: &Harness, b: BufferId) -> bool {
    h.core()
        .read(|r| r.editor().buffers.get(b).is_some_and(|b| !b.modified()))
        .unwrap_or(false)
}

fn text(h: &Harness, b: BufferId) -> String {
    h.core()
        .read(|r| {
            let t = r.editor().buffers.get(b).expect("the buffer").text().clone();
            t.slice(0..t.len()).to_string()
        })
        .expect("free")
}

fn gone(h: &mut Harness, b: BufferId) {
    h.wait_for(
        |h| {
            h.core()
                .read(|r| r.editor().buffers.get(b).is_none())
                .unwrap_or(false)
        },
        LIMIT,
    )
    .expect("the buffer goes");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B30"]
fn b30_review_reject_in_buffer() {
    const RUNS: usize = 5;
    let mut h = harness();
    let original = big_text();
    let root = repository(&mut h, "b30", |root| {
        std::fs::write(root.join("big.txt"), &original).expect("the file");
    });
    let repo = actor(&mut h, &root);
    let path = root.join("big.txt");
    let b = finish(&mut h, move |core| {
        Box::pin(async move {
            visit::find_noselect(&core, &path, &CancelToken::detached())
                .await
                .expect("visited")
        })
    });
    let at = checkpoint(&h, &repo);
    let hunks = LINES / STRIDE;
    let mut worst = Duration::ZERO;
    for run in 0..RUNS {
        agent_turn(&mut h, b, run);
        let shown = review(&mut h, &repo, &at);
        counted(&mut h, shown, "every hunk pending", |c| c.pending == hunks);
        let took = blocked(&mut h, |h| {
            h.keys("K");
            h.keys("y");
            counted(h, shown, "every hunk rejected", |c| c.rejected == hunks);
            h.wait_for(|h| saved(h, b), LIMIT).expect("the buffer is saved");
        });
        worst = worst.max(took);
        assert!(text(&h, b) == original, "every hunk went back");
        h.keys("C-c C-k");
        gone(&mut h, shown);
    }
    // The user adds 300 lines on top once the review shows: every hunk is 300 lines from its number.
    agent_turn(&mut h, b, RUNS);
    let shown = review(&mut h, &repo, &at);
    counted(&mut h, shown, "every hunk pending", |c| c.pending == hunks);
    let top = "added on top\n".repeat(300);
    h.update(|cx| {
        let mut tx = cx.edit(b).expect("writable");
        tx.replace(0..0, &top).expect("inserted");
        commit_buffer(cx, b);
    });
    finish(&mut h, move |core| {
        Box::pin(async move {
            save::save(&core, b, &CancelToken::detached())
                .await
                .expect("saved");
        })
    });
    let start = std::time::Instant::now();
    let took = blocked(&mut h, |h| {
        h.keys("K");
        h.keys("y");
        counted(h, shown, "every hunk rejected", |c| c.rejected == hunks);
        h.wait_for(|h| saved(h, b), LIMIT).expect("the buffer is saved");
    });
    let shifted = start.elapsed();
    worst = worst.max(took);
    assert!(
        text(&h, b) == format!("{top}{original}"),
        "every hunk went back where it moved"
    );
    println!(
        "reject {hunks} hunks in a buffer of {LINES} lines: the core blocked for {:.3} ms at most; {:.3} ms in all with the hunks moved",
        ms(worst),
        ms(shifted)
    );
    bench_report("B30", "apply_prepared", ms(worst), "ms");
}

const FILES: usize = 100;
const FILE_LINES: usize = 1000;
const HUNKS: usize = 10;
const CHANGED: usize = 50;

fn file(root: &Path, n: usize) -> PathBuf {
    root.join(format!("dir{:02}/file{n:04}.txt", n / 10))
}

fn tag_line(root: &Path, n: usize, line: usize, tag: &str) {
    let path = file(root, n);
    let text = std::fs::read_to_string(&path).expect("a file");
    let changed: String = text
        .lines()
        .enumerate()
        .map(|(i, l)| {
            if i == line {
                format!("{l} {tag}\n")
            } else {
                format!("{l}\n")
            }
        })
        .collect();
    std::fs::write(path, changed).expect("changed");
}

fn version(h: &Harness, b: BufferId) -> u64 {
    h.core()
        .read(|r| r.editor().buffers.get(b).map_or(0, |b| b.version().0))
        .unwrap_or(0)
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_review_refresh() {
    const RUNS: usize = 9;
    let mut h = harness();
    let root = repository(&mut h, "b31", |root| {
        for n in 0..FILES {
            let path = file(root, n);
            std::fs::create_dir_all(path.parent().expect("a directory")).expect("a directory");
            let mut text = String::new();
            for line in 0..FILE_LINES {
                let _ = writeln!(text, "file {n} line {line}");
            }
            std::fs::write(path, text).expect("a file");
        }
    });
    let repo = actor(&mut h, &root);
    let at = checkpoint(&h, &repo);
    let stride = FILE_LINES / HUNKS;
    for n in 0..FILES {
        let path = file(&root, n);
        let text = std::fs::read_to_string(&path).expect("a file");
        let changed: String = text
            .lines()
            .enumerate()
            .map(|(i, line)| {
                if (stride / 4..stride / 4 + CHANGED).contains(&(i % stride)) {
                    format!("{line} changed\n")
                } else {
                    format!("{line}\n")
                }
            })
            .collect();
        std::fs::write(path, changed).expect("changed");
    }
    let units = FILES * HUNKS;
    let mut b = None;
    let first = blocked(&mut h, |h| {
        let shown = review(h, &repo, &at);
        counted(h, shown, "every hunk pending", |c| c.pending == units);
        b = Some(shown);
    });
    let b = b.expect("the review");
    let lines = text(&h, b).lines().count();
    assert!(lines > 100_000, "the review shows {lines} lines");
    let mut worst = Duration::ZERO;
    let mut decisions = Vec::new();
    for run in 0..RUNS {
        let all = format!("\n{}", text(&h, b));
        let hunk = all
            .match_indices("\n@@ ")
            .nth(run * 37)
            .map(|(at, _)| at)
            .expect("a hunk");
        put_point(&mut h, hunk);
        let start = core_time();
        worst = worst.max(blocked(&mut h, |h| {
            h.keys("s");
            counted(h, b, "the kept hunk", |c| c.kept == run + 1);
        }));
        decisions.push(core_time() - start);
    }
    let mut refreshes = Vec::new();
    for run in 0..RUNS {
        tag_line(&root, run, stride / 4, &format!("round {run}"));
        let before = version(&h, b);
        let start = core_time();
        worst = worst.max(blocked(&mut h, |h| {
            h.keys("g");
            h.wait_for(|h| version(h, b) > before, LIMIT)
                .expect("the review shows the change");
        }));
        refreshes.push(core_time() - start);
        assert!(
            text(&h, b).contains(&format!("round {run}")),
            "the refresh shows the change"
        );
    }
    let (decision, refresh) = (median(decisions), median(refreshes));
    println!(
        "review of {lines} lines: its first render blocked the core for {:.3} ms; a decision or a refresh for {:.3} ms at most; a decision takes {:.3} ms of the core's CPU time, a refresh {:.3} ms",
        ms(first),
        ms(worst),
        ms(decision),
        ms(refresh)
    );
    bench_report("B31", "refresh", ms(worst), "ms");
}

const SWEEP_FILES: usize = 120;
const SWEEP_STRIDE: usize = 10;

/// Count total CPU time to catch work spread across short polls.
fn decision_blocked(h: &mut Harness, run: impl FnOnce(&mut Harness)) -> Duration {
    let start = core_time();
    let took = blocked(h, run);
    took.max(core_time() - start)
}

/// Space the edits far enough apart to keep all 12,000 hunks separate.
fn sweep(h: &mut Harness, name: &str) -> (PathBuf, RepoHandle, CheckpointRef, usize) {
    let root = repository(h, name, |root| {
        for n in 0..SWEEP_FILES {
            let path = file(root, n);
            std::fs::create_dir_all(path.parent().expect("a directory")).expect("a directory");
            let mut text = String::new();
            for line in 0..FILE_LINES {
                let _ = writeln!(text, "file {n} line {line}");
            }
            std::fs::write(path, text).expect("a file");
        }
    });
    let repo = actor(h, &root);
    let at = checkpoint(h, &repo);
    for n in 0..SWEEP_FILES {
        let path = file(&root, n);
        let text = std::fs::read_to_string(&path).expect("a file");
        let changed: String = text
            .lines()
            .enumerate()
            .map(|(i, line)| {
                if i % SWEEP_STRIDE == SWEEP_STRIDE / 2 {
                    format!("{line} swept\n")
                } else {
                    format!("{line}\n")
                }
            })
            .collect();
        std::fs::write(path, changed).expect("changed");
    }
    (root, repo, at, SWEEP_FILES * FILE_LINES / SWEEP_STRIDE)
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_review_small_hunks() {
    const RUNS: usize = 9;
    let mut h = harness();
    let (root, repo, at, units) = sweep(&mut h, "b31-sweep");
    let mut b = None;
    let first = blocked(&mut h, |h| {
        let shown = review(h, &repo, &at);
        counted(h, shown, "every hunk pending", |c| c.pending == units);
        b = Some(shown);
    });
    let b = b.expect("the review");
    // `review.keep_all` decorates in slices, so measure the longest batch separately from total CPU time.
    let start = core_time();
    let mut worst = blocked(&mut h, |h| {
        h.keys("S");
        counted(h, b, "every hunk kept", |c| c.kept == units);
    });
    let keep_all = (worst, core_time() - start);
    let mut decisions = Vec::new();
    for run in 0..RUNS {
        let all = format!("\n{}", text(&h, b));
        let hunk = all
            .match_indices("\n@@ ")
            .nth(run * 1301)
            .map(|(at, _)| at)
            .expect("a hunk");
        put_point(&mut h, hunk);
        let took = decision_blocked(&mut h, |h| {
            h.keys("u");
            counted(h, b, "the hunk back to pending", |c| c.pending == run + 1);
        });
        decisions.push(took);
        worst = worst.max(took);
    }
    let mut refreshes = Vec::new();
    for run in 0..RUNS {
        tag_line(&root, run, 1, &format!("round {run}"));
        let before = version(&h, b);
        let took = blocked(&mut h, |h| {
            h.keys("g");
            h.wait_for(|h| version(h, b) > before, LIMIT)
                .expect("the review shows the change");
        });
        refreshes.push(took);
        worst = worst.max(took);
        assert!(
            text(&h, b).contains(&format!("round {run}")),
            "the refresh shows the change"
        );
    }
    let counts = h
        .core()
        .read(|r| buffer::counts(r.editor(), b))
        .expect("free")
        .expect("the review");
    assert!(
        counts.kept >= units - RUNS - RUNS,
        "the decisions stay: {counts:?}"
    );
    let (decided, refreshed) = (
        decisions.iter().max().copied().unwrap_or_default(),
        refreshes.iter().max().copied().unwrap_or_default(),
    );
    println!(
        "review of {units} small hunks: its first render blocked the core for {:.3} ms; S for {:.3} ms ({:.3} ms of the core's CPU time in all); a u for {:.3} ms (median; {:.3} at most), a refresh for {:.3} ms (median; {:.3} at most)",
        ms(first),
        ms(keep_all.0),
        ms(keep_all.1),
        ms(median(decisions)),
        ms(decided),
        ms(median(refreshes)),
        ms(refreshed)
    );
    bench_report("B31", "refresh", ms(worst), "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B29"]
fn b29_review_edit_start() {
    let mut h = harness();
    let (_, repo, at, units) = sweep(&mut h, "b29-sweep");
    let b = review(&mut h, &repo, &at);
    counted(&mut h, b, "every hunk pending", |c| c.pending == units);
    // The session is armed once its fields take text: the list is read-only until then.
    let armed = |h: &Harness| {
        h.core()
            .read(|r| {
                let ed = r.editor();
                ned_core::list::editable::is_editing(ed, b)
                    && ed
                        .buffers
                        .get(b)
                        .is_some_and(|buffer| !buffer.flags.contains(BufferFlags::READ_ONLY))
            })
            .expect("free")
    };
    let took = blocked(&mut h, |h| {
        h.keys("M-x list.edit_toggle RET");
        h.wait_for(armed, LIMIT).expect("the session starts");
    });
    let fields = h.update(|cx| ned_core::list::editable::field_ranges(cx.editor(), b).len());
    assert_eq!(
        fields,
        units * 7,
        "one changed line and six context lines per hunk"
    );
    println!(
        "M-a in the review of {units} small hunks ({fields} fields) blocked the core for {:.3} ms",
        ms(took)
    );
    bench_report("B29", "core_batch_max", ms(took), "ms");
}
