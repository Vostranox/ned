// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a test stops at its first broken expectation, resolves the fixture's path and opens a FIFO"
)]

#[path = "support/repo.rs"]
mod repo;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::CancelToken;
use ned_core::command::invocation::{Invocation, InvokeOrigin, Prefix};
use ned_core::list::target::selected_window;
use ned_core::option::store::{SetRequest, set_now};
use ned_core::option::{OptScope, Source};
use ned_core::value::Value;
use ned_core::{Editor, space};
use ned_display::KeySeq;
use ned_git_ui::sections;
use ned_git_ui::worktree::NewWorktree;
use repo::{fixture, status_of, wait};

fn harness() -> Harness {
    Harness::new(HarnessOpts {
        services: ext::services("git"),
        ..HarnessOpts::default()
    })
    .expect("a harness")
}

fn demo(h: &mut Harness) -> PathBuf {
    let dir = fixture(h, "demo");
    status_of(h, &dir);
    dir
}

fn space_count(h: &Harness) -> usize {
    h.core().read(|r| space::count(r.editor())).expect("free")
}

fn shows(h: &mut Harness, text: &str) {
    h.wait_for(
        |h| h.screen().replace('\n', "").contains(text),
        Duration::from_secs(20),
    )
    .unwrap_or_else(|_| panic!("no {text:?} on the screen:\n{}", h.screen()));
}

fn sibling(dir: &Path, branch: &str) -> PathBuf {
    dir.with_file_name(format!("demo_{}", branch.replace('/', "-")))
}

fn set(h: &mut Harness, name: &str, value: Value) {
    h.update(|cx| {
        let option = cx.editor().reg.options.id(name).expect("defined");
        let request = SetRequest {
            option,
            scope: OptScope::Global,
            value: Some(value),
            source: Source::Session,
        };
        set_now(cx, request).expect("a value of the option's type");
    });
}

#[test]
fn an_occupied_directory_leaves_the_new_branch_in_the_error() {
    let mut h = harness();
    let dir = demo(&mut h);
    let occupied = sibling(&dir, "taken");
    std::fs::create_dir(&occupied).expect("a sibling");
    std::fs::write(occupied.join("keep"), "occupied").expect("a nonempty directory");
    h.keys("M-x git.worktree_branch RET");
    shows(&mut h, "Create branch");
    h.type_text("taken").keys("RET");
    shows(&mut h, "Create taken starting at");
    h.keys("RET");
    shows(&mut h, "Create worktree");
    h.keys("RET");
    h.wait_for(
        |h| h.buffer("Messages").contains("Branch taken exists now"),
        Duration::from_secs(20),
    )
    .expect("the error names the branch");
}

#[test]
fn prune_with_only_the_main_worktree_reports_no_stale_entries_without_asking() {
    let mut h = harness();
    demo(&mut h);
    h.keys("Z");
    shows(&mut h, "Prune stale entries");
    h.keys("p");
    wait(&mut h);
    assert_eq!(h.echo().as_deref(), Some("No stale worktree entries"));
    assert!(h.update(|cx| cx.editor().prompts.is_empty()));
}

#[test]
fn locking_a_worktree_with_non_unicode_bytes_preserves_the_selected_path() {
    if !ned_platform::test_tools::unix_only("Unix Git worktree names can contain arbitrary bytes.") {
        return;
    }
    let mut h = harness();
    let dir = demo(&mut h);
    let odd = dir.with_file_name(ned_platform::test_tools::not_unicode("linked-", ""));
    let replacement = PathBuf::from(odd.to_string_lossy().as_ref());
    std::fs::create_dir(&replacement).expect("a writable worktree parent");
    match std::fs::create_dir(&odd) {
        Err(err) if ned_platform::test_tools::invalid_name_encoding(&err) => {
            eprintln!("skipped: this file system refuses non-Unicode names ({err})");
            return;
        }
        result => result.expect("create the non-Unicode worktree directory"),
    }
    for path in [&odd, &replacement] {
        assert!(
            std::process::Command::new("git")
                .current_dir(&dir)
                .args(["worktree", "add", "--detach"])
                .arg(path)
                .status()
                .expect("git runs")
                .success()
        );
    }
    h.keys("Z L");
    shows(&mut h, "Lock worktree (");
    h.type_text("xE9").keys("RET");
    wait(&mut h);
    let listing = || {
        let out = std::process::Command::new("git")
            .current_dir(&dir)
            .args(["worktree", "list", "--porcelain", "-z"])
            .output()
            .expect("git runs");
        assert!(out.status.success());
        ned_git::worktree::parse(&out.stdout).expect("worktrees")
    };
    let locked: Vec<_> = listing()
        .into_iter()
        .filter(|w| w.locked.is_some())
        .map(|w| w.path)
        .collect();
    assert_eq!(locked, [odd]);
    h.keys("Z U");
    shows(&mut h, "Unlock worktree (");
    h.keys("RET");
    wait(&mut h);
    assert!(listing().iter().all(|w| w.locked.is_none()));
}

#[test]
fn the_repository_shell_runs_in_a_worktree_with_non_unicode_bytes() {
    if !ned_platform::test_tools::unix_only("Unix Git worktree names can contain arbitrary bytes.") {
        return;
    }
    let mut h = Harness::new(HarnessOpts {
        services: ext::services("git").or(ext::services("term")),
        ..HarnessOpts::default()
    })
    .expect("a harness");
    let dir = demo(&mut h);
    let odd = dir.with_file_name(ned_platform::test_tools::not_unicode("shell-", ""));
    // Create the lossy path too so a shell opened in the wrong worktree is detectable.
    let replacement = PathBuf::from(odd.to_string_lossy().as_ref());
    match std::fs::create_dir(&odd) {
        Err(err) if ned_platform::test_tools::invalid_name_encoding(&err) => {
            eprintln!("skipped: this file system refuses non-Unicode names ({err})");
            return;
        }
        result => result.expect("create the non-Unicode worktree directory"),
    }
    std::fs::create_dir(&replacement).expect("a writable worktree parent");
    for path in [&odd, &replacement] {
        assert!(
            std::process::Command::new("git")
                .current_dir(&dir)
                .args(["worktree", "add", "--detach"])
                .arg(path)
                .status()
                .expect("git runs")
                .success()
        );
    }
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.create_buffer(ned_core::buffer::BufferSpec::scratch("in the odd worktree"));
        ed.buffers.get_mut(b).expect("the buffer").dir = odd.clone();
        let view = selected_window(ed).expect("a window");
        ed.show_buffer(view, b);
    });
    h.keys("M-x").type_text("git.run_shell").keys("RET");
    shows(&mut h, "Async shell (");
    h.type_text("touch ran-here").keys("RET");
    h.wait_for(|_| odd.join("ran-here").exists(), Duration::from_secs(20))
        .expect("the command runs in the worktree the prompt named");
    assert!(!replacement.join("ran-here").exists());
}

fn invocation(ed: &mut Editor, cancel: CancelToken) -> Invocation {
    let view = selected_window(ed).expect("a window");
    Invocation {
        id: ed.cmdloop.new_invocation(),
        command: ed.reg.commands.id("git.worktree_branch").expect("registered"),
        frame: ed.focused_frame().expect("a frame"),
        view,
        buffer: ed.views[view].buffer,
        prompt: None,
        prefix: Prefix::None,
        keys: KeySeq::Keys(smallvec::SmallVec::new()),
        origin: InvokeOrigin::Lua,
        last: None,
        shift_translated: false,
        cancel,
        press: None,
        typed: false,
    }
}

#[test]
fn a_cancellation_while_the_new_worktrees_repository_opens_is_not_lost() {
    if !ned_platform::test_tools::unix_only("A FIFO: Windows has no named pipes in the file system.") {
        return;
    }
    let mut h = harness();
    // Before the fixture opens a service of its own, which has no cache.
    h.update(sections::service);
    let dir = demo(&mut h);
    set(&mut h, "git.worktree_space", Value::Bool(true));
    // Match the snapshot cache's FNV-1a hash of the worktree path.
    let made = sibling(&dir, "topic");
    let hash = made
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
    let cache = h.isolation().dirs().cache().join("git");
    std::fs::create_dir_all(&cache).expect("the cache directory");
    let pipe = cache.join(format!("{hash:016x}.snapshot"));
    let fifo = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(fifo.expect("mkfifo runs").success());

    let cancel = CancelToken::detached();
    let inv = h.update(|cx| invocation(cx.editor(), cancel.clone()));
    let result = Rc::new(RefCell::new(None));
    let slot = Rc::clone(&result);
    h.run("new worktree", |core| async move {
        let ask = NewWorktree::ask(&core, &inv, None, async { Ok(()) });
        let (worktree, ()) = ask.await.expect("answered");
        *slot.borrow_mut() = Some(worktree.make(&core, &inv).await.map(drop));
    });
    shows(&mut h, "Create branch");
    h.type_text("topic");
    h.keys("RET");
    shows(&mut h, "Create worktree");
    // Opening the FIFO blocks until the repository starts reading its cache.
    let reading = std::thread::spawn(move || {
        let pipe = std::fs::OpenOptions::new().write(true).open(pipe);
        cancel.cancel();
        drop(pipe.expect("the pipe opens"));
    });
    h.keys("RET");
    h.wait_for(|_| result.borrow().is_some(), Duration::from_secs(20))
        .expect("the worktree is made");
    let err = result
        .take()
        .expect("a result")
        .expect_err("the cancellation counts");
    assert!(
        err.to_string().starts_with("Cancelled. The worktree is at "),
        "{err}"
    );
    reading.join().expect("the pipe was read");
    assert!(made.join("a.txt").exists(), "the worktree stays");
    assert_eq!(space_count(&h), 1);
}
