// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "a bench stops at its first broken expectation; this thread builds the repositories and waits for git as a user would, never on the core"
)]

#[path = "support/watch.rs"]
mod watch;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ned_app::headless::{ClockMode, Harness, HarnessOpts, ext};
use ned_base::budget::{self, SpanId, bench_report};
use ned_base::{BufferId, Generation};
use ned_core::list::target::selected_window;
use ned_core::section::SectionState;
use ned_core::value::Value;
use ned_git::{GitService, RepoHandle, RepoSnapshot, Scopes};
use ned_git_ui::sections;
use ned_git_ui::status;
use ned_text::Selection;
use watch::harness_with_manual_watch;

const RUNS: usize = 9;

const LIMIT: Duration = Duration::from_secs(60);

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
    let started = Instant::now();
    let out = ext::git::call(h, "git", call)
        .unwrap_or_else(|err| panic!("git {args:?} after {:?}: {err}", started.elapsed()));
    let Value::Map(map) = out else {
        panic!("a result table");
    };
    assert_eq!(map.get("code"), Some(&Value::Int(0)), "git {args:?}: {map:?}");
}

fn scratch(h: &Harness, name: &str) -> PathBuf {
    let dir = h.fixture().dir().join(name);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    ned_platform::path::canonical(&dir).expect("canonical")
}

/// Fixture setup only. On Windows, adding thousands of objects can exceed the harness's 10 s limit.
fn fixture_git(dir: &Path, args: &[&str]) {
    let mut git = std::process::Command::new("git");
    git.current_dir(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE");
    for (name, value) in ext::git::isolation() {
        git.env(name, value);
    }
    let out = git.output().expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn repository(h: &mut Harness, name: &str, files: usize, lines: usize) -> PathBuf {
    let root = scratch(h, name);
    fixture_git(&root, &["init", "-q", "-b", "main"]);
    // Detached Git maintenance would skew the instruction count.
    fixture_git(&root, &["config", "maintenance.auto", "false"]);
    fixture_git(&root, &["config", "gc.auto", "0"]);
    for n in 0..files {
        let path = file(&root, n);
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("a directory");
        let mut text = String::new();
        for line in 0..lines {
            let _ = writeln!(text, "file {n} line {line}");
        }
        std::fs::write(&path, text).expect("a file");
        aged(&path, COMMITTED);
    }
    fixture_git(&root, &["add", "-A"]);
    fixture_git(&root, &["commit", "-q", "-m", "Files"]);
    root
}

const COMMITTED: u64 = 1_600_000_000;
const CHANGED: u64 = 1_600_000_100;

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

fn file(root: &Path, n: usize) -> PathBuf {
    root.join(format!("dir{:02}/file{n:04}.txt", n / 100))
}

fn change(root: &Path, n: usize, from: usize, lines: usize, tag: &str) {
    let path = file(root, n);
    let text = std::fs::read_to_string(&path).expect("a file");
    let changed: Vec<String> = text
        .lines()
        .enumerate()
        .map(|(i, line)| {
            if (from..from + lines).contains(&i) {
                format!("{line} {tag}")
            } else {
                line.to_owned()
            }
        })
        .collect();
    std::fs::write(path, changed.join("\n") + "\n").expect("changed");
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

/// The repository can advance before the buffer shows the snapshot and pending writes settle.
#[track_caller]
fn wait_for_snapshot(h: &mut Harness, b: BufferId, ready: impl Fn(&RepoSnapshot) -> bool) {
    h.wait_for(
        |h| {
            h.core()
                .read(|r| {
                    let ed = r.editor();
                    let shown = ed.buffers.get(b)?.ext.get::<SectionState>()?.data()?;
                    Some(ready(shown.downcast_ref::<RepoSnapshot>()?) && sections::settled(ed))
                })
                .expect("free")
                .unwrap_or(false)
        },
        LIMIT,
    )
    .unwrap_or_else(|err| {
        let failure = h
            .core()
            .read(|r| sections::repo_of(r.editor(), b)?.snapshot().error.clone())
            .expect("free");
        panic!(
            "waiting for the rendered status: {err}, Git error: {failure:?}\n{}",
            h.screen()
        );
    });
}

/// A progress notification can advance the generation before any status data has been read.
fn shown_after(h: &mut Harness, b: BufferId, after: Generation) {
    wait_for_snapshot(h, b, |shown| {
        Scopes::STATUS_BUFFER
            .iter()
            .all(|scope| shown.refreshed(scope) > after)
    });
}

fn settled(h: &mut Harness) {
    h.wait_for(
        |h| h.core().read(|r| sections::settled(r.editor())).unwrap_or(false),
        LIMIT,
    )
    .expect("the status settles");
}

fn text(h: &Harness, b: BufferId) -> String {
    h.core()
        .read(|r| {
            let text = r.editor().buffers.get(b).expect("the buffer").text();
            text.slice(0..text.len()).to_string()
        })
        .expect("free")
}

fn goto(h: &mut Harness, b: BufferId, prefix: &str) {
    let all = format!("\n{}", text(h, b));
    let at = all
        .find(&format!("\n{prefix}"))
        .unwrap_or_else(|| panic!("missing status line starting with {prefix:?}"));
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected_window(ed).expect("a window");
        let v = ed.views.get_mut(view).expect("the window");
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
    });
}

fn status(h: &mut Harness, root: &Path) -> (RepoHandle, BufferId) {
    let repo = actor(h, root);
    let before = repo.snapshot().generation;
    let b = h
        .run("status", |core| status::open_status(core, repo.clone(), true))
        .expect("the status command ran")
        .expect("the status opens");
    shown_after(h, b, before);
    (repo, b)
}

fn b20_repository(h: &mut Harness) -> PathBuf {
    let root = repository(h, "b20", 6000, 12);
    for n in (0..6000).step_by(6000 / 401).take(401) {
        change(&root, n, 5, 1, "changed");
        aged(&file(&root, n), CHANGED);
    }
    root
}

#[test]
#[ignore = "bench: cargo xtask bench --report B20"]
fn b20_git_status() {
    let mut h = harness();
    let root = b20_repository(&mut h);
    let (repo, b) = status(&mut h, &root);
    assert!(text(&h, b).contains("Unstaged changes (401)"), "{}", h.screen());
    let mut times = Vec::new();
    for run in 0..RUNS + 2 {
        let before = repo.snapshot().generation;
        let start = Instant::now();
        h.keys("g");
        shown_after(&mut h, b, before);
        if run >= 2 {
            times.push(start.elapsed());
        }
    }
    bench_report("B20", "git_status", median(times), "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B20"]
fn b20_stage_reconciled() {
    let mut h = harness();
    let root = b20_repository(&mut h);
    let (repo, b) = status(&mut h, &root);
    h.keys("M-2");
    settled(&mut h);
    goto(&mut h, b, "modified   dir00/file0000.txt\n");
    h.keys("TAB");
    settled(&mut h);
    let mut times = Vec::new();
    for run in 0..RUNS + 2 {
        goto(&mut h, b, "@@ -3,7 +3,7 @@");
        let start = Instant::now();
        h.keys("s");
        wait_for_snapshot(&mut h, b, |shown| {
            matches!(shown.staged.files.as_slice(), [file]
                if file.path.as_bytes() == b"dir00/file0000.txt" && file.hunks.len() == 1)
        });
        let took = start.elapsed();
        if run >= 2 {
            times.push(took);
        }
        git(&mut h, &root, &["reset", "-q"]);
        let before = repo.snapshot().generation;
        h.keys("g");
        shown_after(&mut h, b, before);
    }
    bench_report("B20", "stage_reconciled", median(times), "ms");
}

/// Worst core batch and median refresh time, in milliseconds.
fn status_renders(name: &str, files: usize, lines: usize, hunks: usize, width: usize) -> (f64, f64) {
    status_renders_as(name, (files, lines, hunks, width), None)
}

fn status_renders_as(name: &str, shape: (usize, usize, usize, usize), layout: Option<&str>) -> (f64, f64) {
    let (files, lines, hunks, width) = shape;
    // Each edit must be discovered by the timed refresh.
    let mut h = harness_with_manual_watch(ClockMode::Real);
    if let Some(layout) = layout {
        h.update(|cx| {
            let option = cx
                .editor()
                .reg
                .options
                .id("git.side_by_side")
                .expect("the option");
            ned_core::option::store::set_now(
                cx,
                ned_core::option::store::SetRequest {
                    option,
                    scope: ned_core::option::OptScope::Global,
                    value: Some(ned_core::value::Value::from(layout)),
                    source: ned_core::option::provenance::Source::Session,
                },
            )
        })
        .expect("the layout");
    }
    let root = repository(&mut h, name, files, lines);
    let stride = lines / hunks;
    for n in 0..files {
        for hunk in 0..hunks {
            change(&root, n, stride / 2 + hunk * stride, width, "changed");
        }
    }
    h.core().stalls().reset_worst();
    let (repo, b) = status(&mut h, &root);
    h.keys("M-4");
    settled(&mut h);
    // Side by side, a change's removed and added lines share rows.
    let open = if layout.is_some() { 50_000 } else { 100_000 };
    let edited_file = files / 2;
    let edited_line = stride / 2;
    let old = format!("file {edited_file} line {edited_line}");
    let mut expected_row = if layout.is_some() {
        format!("{old}\u{1f}{old} changed")
    } else {
        format!("+{old} changed")
    };
    // The edit adds no lines. Locate its row once so each sample only needs to read that row.
    let row = text(&h, b)
        .lines()
        .position(|row| row == expected_row)
        .unwrap_or_else(|| panic!("missing rendered hunk row {expected_row:?}"));
    let row = u32::try_from(row).expect("a buffer line number");
    let check_open = |h: &Harness, expected: &str| {
        let (lines, actual) = h
            .core()
            .read(|r| {
                let text = r.editor().buffers.get(b).expect("the status buffer").text();
                (text.line_count(), text.slice(text.line_range(row)).to_string())
            })
            .expect("free");
        assert!(
            lines > open,
            "expected over {open} open rows, got {lines}\n{}",
            h.screen()
        );
        assert_eq!(actual, expected, "rendered hunk at row {row}");
    };
    check_open(&h, &expected_row);
    let stalls = h.core().stalls();
    // Time batches individually because several can share one turn's 4 ms budget.
    let streamed = stalls.worst_apply().max(stalls.worst_poll());
    stalls.reset_worst();
    let mut times = Vec::new();
    for round in 0..RUNS {
        let tag = format!("round {round}");
        change(&root, edited_file, edited_line, 1, &tag);
        expected_row.push(' ');
        expected_row.push_str(&tag);
        let before = repo.snapshot().generation;
        let start = h.core().stalls().busy();
        h.keys("g");
        shown_after(&mut h, b, before);
        times.push(h.core().stalls().busy() - start);
        check_open(&h, &expected_row);
    }
    let stalls = h.core().stalls();
    let worst = streamed
        .max(stalls.worst_batch())
        .max(stalls.worst_apply())
        .max(stalls.worst_poll());
    (worst.as_secs_f64() * 1e3, median(times))
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_status_refresh() {
    let (worst, refresh) = status_renders("b31", 100, 2000, 10, 50);
    bench_report("B31", "refresh", worst, "ms");
    bench_report("B31", "refresh", refresh, "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_status_refresh_side_by_side() {
    let (worst, refresh) = status_renders_as("b31-sbs", (100, 2000, 10, 50), Some("always"));
    bench_report("B31", "refresh", worst, "ms");
    bench_report("B31", "refresh", refresh, "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_status_refresh_many_files() {
    let (worst, refresh) = status_renders("b31-files", 10_000, 12, 1, 3);
    bench_report("B31", "refresh", worst, "ms");
    bench_report("B31", "refresh", refresh, "ms");
}

fn longest_batch() -> Duration {
    budget::report()
        .spans
        .iter()
        .filter(|span| {
            matches!(
                span.id,
                SpanId::CoreBatch | SpanId::Command | SpanId::ServiceApply
            )
        })
        .map(|span| span.max)
        .max()
        .unwrap_or_default()
}

#[test]
#[ignore = "bench: cargo xtask bench --report B29"]
fn b29_show_level() {
    let mut h = harness();
    let root = b20_repository(&mut h);
    let (_, b) = status(&mut h, &root);
    h.keys("M-4");
    settled(&mut h);
    assert_eq!(
        text(&h, b).lines().filter(|line| line.starts_with("@@ ")).count(),
        401
    );
    goto(&mut h, b, "Unstaged changes (401)");
    let levels = ["M-3", "M-2", "M-1", "M-4"];
    for level in levels {
        h.keys(level);
        settled(&mut h);
    }
    budget::reset();
    for level in levels {
        h.keys(level);
        settled(&mut h);
    }
    bench_report("B29", "core_batch_max", longest_batch().as_secs_f64() * 1e3, "ms");
}

fn discard_batch_p99_ms(times: &[Duration]) -> f64 {
    budget::bench_percentile(times, 99).as_secs_f64() * 1e3
}

#[test]
#[ignore = "bench: cargo xtask bench --report B2"]
fn b2_discard_staged_list() {
    let mut h = harness();
    let root = repository(&mut h, "b2-discard", 3000, 12);
    for n in 0..3000 {
        change(&root, n, 5, 1, "changed");
        if n == 1499 {
            fixture_git(&root, &["add", "-u"]);
        }
    }
    let (_, b) = status(&mut h, &root);
    assert!(text(&h, b).contains("Unstaged changes (1500)"), "{}", h.screen());
    goto(&mut h, b, "Staged changes (1500)");
    let question = "Discard staged changes in 1500 files? (y or n)";
    let mut times = Vec::new();
    for run in 0..RUNS + 2 {
        budget::reset();
        h.keys("k");
        h.wait_for(|h| h.screen().contains(question), LIMIT)
            .expect("k asks");
        let took = longest_batch();
        h.keys("n");
        settled(&mut h);
        if run >= 2 {
            times.push(took);
        }
    }
    bench_report("B2", "core_batch_p99", discard_batch_p99_ms(&times), "ms");
}
