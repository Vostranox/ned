// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "a test stops at its first broken expectation and waits on the fixture's repository"
)]

mod support;

#[path = "support/watch.rs"]
mod watch;

use ned_app::headless::{ClockMode, Harness};
use ned_base::{BufferId, FrameId};
use ned_core::list::target::selected_window;
use ned_display::{InputEvent, UiMsg};
use ned_git::RepoHandle;
use ned_git_ui::sections;
use support::repo::{fixture, status_of, wait};
use support::{git_in, text};
use watch::harness_with_manual_watch;

fn show_modules(h: &mut Harness, repo: &RepoHandle) -> BufferId {
    h.keys("' l");
    wait(h);
    let b = h
        .core()
        .read(|r| sections::find_view(r.editor(), repo, ned_git_ui::submodule::MODULES_MODE))
        .expect("free")
        .expect("the submodule list");
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected_window(ed).expect("a window");
        ed.views.get_mut(view).expect("the window").buffer = b;
    });
    h.keys("C-x 1");
    wait(h);
    b
}

fn focus(h: &mut Harness, frame: FrameId, focused: bool) {
    h.send(UiMsg::Input(InputEvent::Focus { frame, focused }));
    wait(h);
}

#[test]
fn failed_focus_read_keeps_the_listing_and_recovers_when_focus_returns() {
    let mut h = harness_with_manual_watch(ClockMode::Manual);
    let dir = fixture(&mut h, "demo");
    let (repo, _) = status_of(&mut h, &dir);
    let frame = h.update(|cx| cx.editor().focused_frame().expect("frame"));
    let index = dir.join(".git/index");
    let saved = dir.join(".git/saved-index");
    let before = h.buffer("demo");
    focus(&mut h, frame, false);
    std::fs::rename(&index, &saved).expect("save the original index");
    std::fs::write(&index, b"not an index").expect("damage the fixture index");
    h.record_screens();
    focus(&mut h, frame, true);
    assert!(repo.snapshot().error.is_some());
    assert_eq!(h.buffer("demo"), before);
    let failed = h.screen();
    assert!(failed.contains('✗') && failed.contains("g to retry"), "{failed}");
    focus(&mut h, frame, false);
    // The original index still matches the last successful read. The failure itself
    // must cause a retry even though no other metadata has moved.
    std::fs::rename(saved, index).expect("restore index");
    let calls = repo.stats().git_calls;
    focus(&mut h, frame, true);
    assert!(repo.stats().git_calls > calls);
    assert!(repo.snapshot().error.is_none());
    assert_eq!(h.buffer("demo"), before);
    assert!(!h.screen().contains('✗'), "{}", h.screen());
    for screen in h.screens() {
        assert!(!screen.contains(" stale"), "{screen}");
    }
}

#[test]
fn a_failed_module_query_retries_on_focus_even_when_the_parent_read_succeeded() {
    let mut h = harness_with_manual_watch(ClockMode::Manual);
    let dir = fixture(&mut h, "demo");
    let (repo, _) = status_of(&mut h, &dir);
    let link = format!("160000,{},sub", repo.snapshot().head.oid.as_ref().expect("HEAD"));
    git_in(&mut h, &dir, &["update-index", "--add", "--cacheinfo", &link]);
    let frame = h.update(|cx| cx.editor().focused_frame().expect("frame"));
    focus(&mut h, frame, false);
    focus(&mut h, frame, true);
    let b = show_modules(&mut h, &repo);
    let before = text(&h, b);
    assert!(before.contains("\nsub "), "{before}");

    focus(&mut h, frame, false);
    std::fs::create_dir(dir.join("sub")).expect("fixture submodule");
    let gitfile = dir.join("sub/.git");
    std::fs::write(&gitfile, "gitdir: missing-directory\n").expect("broken checkout");
    git_in(&mut h, &dir, &["branch", "another"]);
    focus(&mut h, frame, true);
    assert!(repo.snapshot().error.is_none());
    assert!(text(&h, b).contains("\nsub "));
    let failed = h.screen();
    assert!(failed.contains('✗') && failed.contains("g to retry"), "{failed}");

    focus(&mut h, frame, false);
    std::fs::remove_file(gitfile).expect("restore unpopulated submodule");
    focus(&mut h, frame, true);
    assert_eq!(text(&h, b), before);
    assert!(!h.screen().contains('✗'), "{}", h.screen());
}
