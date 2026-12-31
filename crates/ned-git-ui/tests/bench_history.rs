// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "a bench stops at its first broken expectation; this thread builds the repositories and waits for git as a user would, never on the core"
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ned_app::headless::{ClockMode, Harness, HarnessOpts, ext};
use ned_base::budget::bench_report;
use ned_base::{BufferId, Pos, Version};
use ned_core::list::target::selected_window;
use ned_core::value::Value;
use ned_git::{GitService, RepoHandle};
use ned_git_ui::diff_buffer::{self, DiffSpec, Query};
use ned_git_ui::{log, sections};
use ned_text::Selection;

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

fn git(h: &mut Harness, dir: &Path, args: &[&str]) -> String {
    let mut call = vec![Value::from(dir.to_string_lossy().as_ref())];
    call.extend(args.iter().map(|a| Value::from(*a)));
    let out = ext::git::call(h, "git", call).expect("git runs");
    let Value::Map(map) = out else {
        panic!("a result table");
    };
    assert_eq!(map.get("code"), Some(&Value::Int(0)), "git {args:?}: {map:?}");
    map.get("stdout")
        .and_then(Value::as_str)
        .expect("git stdout")
        .to_owned()
}

fn repository(h: &mut Harness, name: &str, files: usize, lines: usize) -> PathBuf {
    let root = h.fixture().dir().join(name);
    std::fs::create_dir_all(&root).expect("a scratch directory");
    let root = ned_platform::path::canonical(&root).expect("canonical");
    git(h, &root, &["init", "-q", "-b", "main"]);
    // Detached Git maintenance would skew the instruction count.
    git(h, &root, &["config", "maintenance.auto", "false"]);
    git(h, &root, &["config", "gc.auto", "0"]);
    for n in 0..files {
        let mut text = String::new();
        for line in 0..lines {
            let _ = writeln!(text, "file {n} line {line}");
        }
        let path = root.join(format!("file{n:03}.txt"));
        std::fs::write(&path, text).expect("a file");
        aged(&path, COMMITTED);
    }
    git(h, &root, &["add", "-A"]);
    git(h, &root, &["commit", "-q", "-m", "Files"]);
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

fn change(root: &Path, n: usize, every: usize, tag: &str) {
    let path = root.join(format!("file{n:03}.txt"));
    let text = std::fs::read_to_string(&path).expect("a file");
    let changed: Vec<String> = text
        .lines()
        .enumerate()
        .map(|(i, line)| {
            if i % every == every / 2 {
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

fn text(h: &Harness, b: BufferId) -> String {
    h.core()
        .read(|r| {
            let text = r.editor().buffers.get(b).expect("the buffer").text();
            text.slice(0..text.len()).to_string()
        })
        .expect("free")
}

fn wait_text(h: &mut Harness, b: BufferId, ok: impl Fn(&str) -> bool) {
    h.wait_for(
        |h| ok(&text(h, b)) && h.core().read(|r| sections::settled(r.editor())).unwrap_or(false),
        LIMIT,
    )
    .expect("the buffer shows it");
}

/// The core thread's CPU time (the harness runs the core on its own thread).
fn core_time() -> Duration {
    ned_platform::thread_cpu_time().expect("a thread CPU clock")
}

fn version(h: &Harness, b: BufferId) -> Version {
    h.core()
        .read(|r| r.editor().buffers.get(b).expect("the buffer").version())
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

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_diff_refresh() {
    let mut h = harness();
    let root = repository(&mut h, "b31-diff", 100, 1000);
    for n in 0..100 {
        change(&root, n, 10, "changed");
    }
    let repo = actor(&mut h, &root);
    let query = Query::new(
        &["diff", "HEAD", "--"],
        "Changes from HEAD to working tree",
        true,
        ("HEAD", "{worktree}"),
    );
    let b = h
        .update(|cx| diff_buffer::open_diff(cx, &repo, DiffSpec::Query(query)))
        .expect("the diff opens");
    wait_text(&mut h, b, |t| {
        t.contains("100 files changed") && t.contains("file099.txt")
    });
    assert!(text(&h, b).lines().count() > 90_000, "about 100 000 diff lines");
    // Exclude the initial streamed render from refresh timings.
    h.update(|cx| cx.core().stalls().reset_worst());
    let mut times = Vec::new();
    for round in 0..RUNS {
        let tag = format!("round {round}");
        let path = root.join("file050.txt");
        let content = std::fs::read_to_string(&path).expect("a file");
        let (_, rest) = content.split_once('\n').expect("a first line");
        std::fs::write(&path, format!("file 50 line 0 {tag}\n{rest}")).expect("changed");
        let before = version(&h, b);
        let start = busy(&mut h);
        h.keys("g");
        // Copying the 3 MB buffer on every poll would cost more than the refresh.
        h.wait_for(
            |h| version(h, b) != before && h.core().read(|r| sections::settled(r.editor())).unwrap_or(false),
            LIMIT,
        )
        .expect("the refresh renders");
        times.push(busy(&mut h) - start);
        assert!(text(&h, b).contains(&tag), "the refresh shows {tag}");
    }
    bench_report("B31", "refresh", worst_core(&mut h), "ms");
    bench_report("B31", "refresh", median(times), "ms");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_large_diff_paged() {
    let mut h = Harness::new(HarnessOpts {
        clock: ClockMode::Real,
        cols: 120,
        rows: 40,
        services: ext::services("git"),
        ..HarnessOpts::default()
    })
    .expect("a harness");
    let root = repository(&mut h, "b31-paged", 100, 1000);
    for n in 0..100 {
        change(&root, n, 10, "changed");
    }
    let repo = actor(&mut h, &root);
    let query = Query::new(
        &["diff", "HEAD", "--"],
        "Changes from HEAD to working tree",
        true,
        ("HEAD", "{worktree}"),
    );
    let b = h
        .update(|cx| diff_buffer::open_diff(cx, &repo, DiffSpec::Query(query)))
        .expect("the diff opens");
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected_window(ed).expect("a window");
        ed.views.get_mut(view).expect("the window").buffer = b;
    });
    h.keys("C-x 1");
    wait_text(&mut h, b, |t| {
        t.contains("100 files changed") && t.contains("file099.txt")
    });
    h.settle();
    let mut worst: f64 = 0.0;
    let mut pages = Vec::new();
    for (fold, count) in [(None, 20), (Some("M-1"), 3)] {
        if let Some(keys) = fold {
            h.keys("M-<").keys(keys).settle();
        }
        h.update(|cx| cx.core().stalls().reset_worst());
        for _ in 0..count {
            let start = busy(&mut h);
            h.keys("C-v").settle();
            pages.push(busy(&mut h) - start);
            let screen = h.screen();
            assert!(
                !screen.contains("modified   file"),
                "a row in magit's text:\n{screen}"
            );
        }
        worst = worst.max(worst_core(&mut h));
    }
    bench_report("B31", "refresh", worst, "ms");
    println!(
        "a page of B31's diff: {:.2} ms of core work (median)",
        median(pages)
    );
}

fn typed_in_diff(name: &str, files: usize, lines: usize, every: usize, line: &str) -> Vec<Duration> {
    let mut h = harness();
    let root = repository(&mut h, name, files, lines);
    for n in 0..files {
        change(&root, n, every, "changed");
    }
    let repo = actor(&mut h, &root);
    let b = h
        .update(|cx| diff_buffer::open_diff(cx, &repo, DiffSpec::Unstaged))
        .expect("the diff opens");
    let last = format!("file{:03}.txt", files - 1);
    wait_text(&mut h, b, |t| t.contains(&last) && t.contains(line));
    let at = text(&h, b).find(line).expect("an added line") + 1;
    point(&mut h, at);
    h.keys("M-x").type_text("diff.edit_toggle").keys("RET");
    h.wait_for(
        |h| {
            h.core()
                .read(|r| ned_core::list::editable::is_editing(r.editor(), b))
                .unwrap_or(false)
        },
        LIMIT,
    )
    .expect("the diff is edited");
    h.keys("M-x").type_text("modal.insert").keys("RET").settle();
    let file = root.join("file000.txt");
    let reached = |h: &Harness, n: usize| {
        let typed = format!("{}{}", "x".repeat(n), &line[1..]);
        h.core()
            .read(|r| {
                let ed = r.editor();
                let buffer = ed.buffers.visiting(&file).and_then(|b| ed.buffers.get(b));
                buffer.is_some_and(|b| b.text().slice(0..b.text().len()).to_cow().contains(&typed))
            })
            .unwrap_or(false)
    };
    point(&mut h, at);
    h.type_text("x");
    h.wait_for(|h| reached(h, 1), LIMIT)
        .expect("the first edit visits the file");
    let mut times = Vec::new();
    for n in 2..RUNS + 2 {
        point(&mut h, at);
        let start = core_time();
        h.type_text("x").settle();
        times.push(core_time() - start);
        assert!(reached(&h, n), "the character reached the file's buffer");
    }
    times
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_edited_hunk_rediff() {
    let times = typed_in_diff("b31-edit", 1, 2000, 1, "+file 0 line 1000 changed");
    bench_report("B31", "refresh", median(times), "ms");
}

/// A small hunk isolates the cost of the surrounding diff.
#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_edited_hunk_in_a_large_diff() {
    let times = typed_in_diff("b31-edit-large", 100, 1000, 10, "+file 0 line 505 changed");
    bench_report("B31", "refresh", median(times), "ms");
}

fn point(h: &mut Harness, at: Pos) {
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected_window(ed).expect("a window");
        let v = ed.views.get_mut(view).expect("the window");
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
    });
}

/// Merge every fifth commit so graph lanes open and close.
fn history(h: &mut Harness, name: &str, commits: usize) -> PathBuf {
    let root = h.fixture().dir().join(name);
    std::fs::create_dir_all(&root).expect("a scratch directory");
    let root = ned_platform::path::canonical(&root).expect("canonical");
    git(h, &root, &["init", "-q", "-b", "main"]);
    // Detached Git maintenance would skew the instruction count.
    git(h, &root, &["config", "maintenance.auto", "false"]);
    git(h, &root, &["config", "gc.auto", "0"]);
    fn commit(stream: &mut String, mark: usize, branch: &str, message: &str, parents: &[usize]) {
        let _ = writeln!(stream, "commit refs/heads/{branch}\nmark :{mark}");
        let _ = writeln!(
            stream,
            "committer Bench <bench@example.invalid> {} +0000",
            1_700_000_000 + mark
        );
        let _ = writeln!(stream, "data {}\n{message}", message.len());
        for (i, parent) in parents.iter().enumerate() {
            let _ = writeln!(stream, "{} :{parent}", if i == 0 { "from" } else { "merge" });
        }
    }
    let mut stream = String::new();
    let (mut main, mut mark) = (0, 0);
    for n in 0..commits {
        mark += 1;
        if n % 5 == 4 {
            commit(&mut stream, mark, "side", &format!("Side {n}"), &[main]);
            let side = mark;
            mark += 1;
            commit(&mut stream, mark, "main", &format!("Merge {n}"), &[main, side]);
        } else {
            let parents: Vec<usize> = (main > 0).then_some(main).into_iter().collect();
            commit(&mut stream, mark, "main", &format!("Commit {n}"), &parents);
        }
        main = mark;
    }
    let mut child = std::process::Command::new("git")
        .args(["fast-import", "--quiet"])
        .current_dir(&root)
        .env_clear()
        .envs(h.core().services().env.build(ned_proc::ChildContext::Git, &[]))
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("git fast-import runs");
    std::io::Write::write_all(child.stdin.as_mut().expect("its input"), stream.as_bytes())
        .expect("the stream");
    drop(child.stdin.take());
    assert!(child.wait().expect("it ends").success(), "git fast-import");
    git(h, &root, &["tag", "v1", "main~100"]);
    root
}

/// Compare only the first hash. It also appears lower on the previous screen.
fn log_tips(h: &mut Harness, root: &Path) -> Vec<String> {
    let out = git(
        h,
        root,
        &["log", "--topo-order", &format!("-{RUNS}"), "--format=%h", "main"],
    );
    let tips: Vec<String> = out.lines().map(str::to_owned).collect();
    assert_eq!(tips.len(), RUNS);
    tips
}

fn first_commit(screen: &str) -> Option<&str> {
    screen
        .split_whitespace()
        .find(|s| s.len() >= 7 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[test]
#[ignore = "bench: cargo xtask bench --report B31"]
fn b31_graphed_log() {
    let mut h = harness();
    let root = history(&mut h, "log-10000", 10_000);
    let tips = log_tips(&mut h, &root);
    let repo = actor(&mut h, &root);
    let args: Vec<String> = ["--graph", "--decorate", "--max-count=20000"]
        .map(String::from)
        .to_vec();
    let mut times = Vec::new();
    for (round, tip) in tips.iter().enumerate() {
        let mut revs = vec!["main".to_owned()];
        if round > 0 {
            revs.push(format!("--skip={round}"));
        }
        h.update(|cx| cx.core().stalls().reset_worst());
        let start = Instant::now();
        let b = h
            .update(|cx| {
                let spec = log::LogSpec::new(revs, args.clone(), Vec::new());
                log::open_log(cx, &repo, log::LOG_MODE, "log: log-10000", spec)
            })
            .expect("the log opens");
        h.wait_for(|h| first_commit(&h.screen()) == Some(tip.as_str()), LIMIT)
            .expect("the first screen");
        times.push(start.elapsed());
        wait_text(&mut h, b, |t| t.contains(" Commit 0"));
    }
    let streamed = worst_core(&mut h);
    h.update(|cx| cx.core().stalls().reset_worst());
    assert!(
        h.screen()
            .chars()
            .any(|c| ned_text::GraphCell::of_char(c).is_some()),
        "the graph is drawn"
    );
    for _ in 0..20 {
        h.keys("C-v");
        h.settle();
    }
    bench_report("B31", "refresh", worst_core(&mut h), "ms");
    println!(
        "first graphed log screen of 10 000 commits: {:.1} ms (median of {RUNS}); its worst streamed batch \
         {streamed:.2} ms",
        median(times)
    );
}

#[test]
#[ignore = "bench: cargo xtask bench --report B53"]
fn b53_first_log_screen() {
    let mut h = harness();
    let root = repository(&mut h, "log-2000", 1, 10);
    for n in 0..2000 {
        git(
            &mut h,
            &root,
            &["commit", "-q", "--allow-empty", "-m", &format!("Commit {n}")],
        );
    }
    let tips = log_tips(&mut h, &root);
    let repo = actor(&mut h, &root);
    let mut times = Vec::new();
    for (round, tip) in tips.iter().enumerate() {
        let spec = log::LogSpec::new(
            vec!["main".into(), format!("--skip={round}")],
            Vec::new(),
            Vec::new(),
        );
        let start = Instant::now();
        h.update(|cx| log::open_log(cx, &repo, log::LOG_MODE, "log: log-2000", spec))
            .expect("the log opens");
        h.wait_for(|h| first_commit(&h.screen()) == Some(tip.as_str()), LIMIT)
            .expect("the first screen");
        times.push(start.elapsed());
    }
    bench_report("B53", "first_log_screen", median(times), "ms");
}
