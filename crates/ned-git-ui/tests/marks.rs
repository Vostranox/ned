// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "a test stops at its first broken expectation and reads the files git wrote"
)]

mod support;

use std::path::PathBuf;
use std::time::Duration;

use ned_app::headless::ext::git::fixture_step;
use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::{BufferId, Pos};
use ned_core::list::target::selected_window;
use ned_text::{DecorFilter, DecorKind, RegionState, Selection};
use support::repo::{self, fixture, status_of};
use support::{git_in, text};

fn harness() -> Harness {
    Harness::new(HarnessOpts {
        // Wide enough for a question naming two stashes.
        cols: 120,
        services: ext::services("git"),
        ..HarnessOpts::default()
    })
    .expect("a harness")
}

fn wait(h: &mut Harness) {
    repo::wait(h);
    h.settle();
}

fn demo_status(h: &mut Harness) -> (PathBuf, BufferId) {
    let dir = fixture(h, "demo");
    let (_, b) = status_of(h, &dir);
    h.settle();
    h.keys("C-x 1 M-2");
    wait(h);
    (dir, b)
}

fn line_at(h: &Harness, b: BufferId, line: &str) -> Pos {
    let all = format!("\n{}", text(h, b));
    all.find(&format!("\n{line}\n"))
        .unwrap_or_else(|| panic!("no line {line:?} in\n{all}"))
}

fn goto(h: &mut Harness, b: BufferId, line: &str) {
    let at = line_at(h, b, line);
    h.update(|cx| {
        let ed = cx.editor();
        let v = ed
            .views
            .get_mut(selected_window(ed).expect("a window"))
            .expect("the window");
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
        v.sels.set_region(RegionState::Inactive);
    });
    h.settle();
}

fn marked(h: &mut Harness, b: BufferId) -> Vec<String> {
    let all = text(h, b);
    h.update(|cx| {
        let ed = cx.editor();
        let ns = ed.reg.namespaces.id("git-selection").expect("the namespace");
        let face = ed.reg.faces.id("git-marked-line").expect("the face");
        let view = selected_window(ed);
        let buffer = ed.buffers.get_mut(b).expect("the status");
        let filter = DecorFilter {
            view,
            namespaces: Some(vec![ns]),
            ..DecorFilter::default()
        };
        let mut lines: Vec<Pos> = buffer
            .derived()
            .decor
            .query(0..all.len(), &filter)
            .filter_map(|(range, _, d)| match d.kind {
                DecorKind::LineFace { face: f } if f == face => Some(range.start),
                _ => None,
            })
            .collect();
        lines.sort_unstable();
        lines
            .into_iter()
            .map(|at| all[at..].lines().next().unwrap_or_default().to_owned())
            .collect()
    })
}

fn answer(h: &mut Harness, question: &str, yes: bool) {
    let prompt = format!("{question} (y or n)");
    let asked = h.wait_for(|h| h.screen().contains(&prompt), Duration::from_secs(20));
    assert!(asked.is_ok(), "the minibuffer asks {question:?}:\n{}", h.screen());
    h.keys(if yes { "y" } else { "n" });
}

#[test]
fn stash_visit_captures_the_displayed_commit_before_renumbering() {
    let mut h = harness();
    let (dir, b) = demo_status(&mut h);
    goto(&mut h, b, "stash@{0} On main: WIP stash");
    let original = git_in(&mut h, &dir, &["rev-parse", "stash@{0}"]);
    fixture_step(&h, &dir, &["stash", "push", "-m", "new", "--", "b.py"]).expect("stash b.py");
    assert_ne!(git_in(&mut h, &dir, &["rev-parse", "stash@{0}"]), original);
    assert!(text(&h, b).contains("stash@{0} On main: WIP stash"));
    h.keys("RET");
    wait(&mut h);
    let opened = h.update(|cx| {
        let ed = cx.editor();
        let view = selected_window(ed).expect("stash window");
        let buffer = ed.views[view].buffer;
        assert_ne!(buffer, b);
        ned_git_ui::sections::value_at(ed, buffer, 0).expect("stash detail")
    });
    assert_eq!(opened.rev.as_deref(), Some(original.trim()));
}

#[test]
fn k_drops_the_marked_stashes_and_keeps_the_ones_between() {
    let mut h = harness();
    let (dir, b) = demo_status(&mut h);
    fixture_step(&h, &dir, &["stash", "push", "-m", "one", "--", "a.txt"]).expect("stash a.txt");
    fixture_step(&h, &dir, &["stash", "push", "-m", "two", "--", "b.py"]).expect("stash b.py");
    fixture_step(&h, &dir, &["stash", "push", "-u", "-m", "three", "--", "new.txt"]).expect("stash new.txt");
    h.keys("g");
    wait(&mut h);
    goto(&mut h, b, "stash@{0} On main: three");
    h.keys(";");
    goto(&mut h, b, "stash@{2} On main: one");
    h.keys(";");
    assert_eq!(
        marked(&mut h, b),
        ["stash@{0} On main: three", "stash@{2} On main: one"]
    );
    h.keys("k");
    answer(
        &mut h,
        "Drop 2 stashes (stash@{0} \"On main: three\", stash@{2} \"On main: one\")?",
        true,
    );
    wait(&mut h);
    assert_eq!(
        git_in(&mut h, &dir, &["stash", "list", "--format=%gs"]),
        "On main: two\nOn main: WIP stash\n",
        "the marked stashes go, the one between them and the demo's own stay"
    );
    assert_eq!(marked(&mut h, b), Vec::<String>::new());
}

#[test]
fn marks_follow_their_stash_and_go_when_a_refresh_gives_their_hunk_to_another() {
    let mut h = harness();
    let (dir, b) = demo_status(&mut h);
    goto(&mut h, b, "stash@{0} On main: WIP stash");
    h.keys(";");
    fixture_step(&h, &dir, &["stash", "push", "-m", "fresh", "--", "b.py"]).expect("stash b.py");
    h.keys("g");
    wait(&mut h);
    assert_eq!(
        marked(&mut h, b),
        ["stash@{1} On main: WIP stash"],
        "no mark on the new stash@{{0}}"
    );
    h.keys("M-U");
    // A replacement hunk at the same line must lose the mark.
    h.keys("M-4");
    wait(&mut h);
    goto(&mut h, b, "@@ -27,7 +27,7 @@ line 26");
    h.keys(";");
    let a = std::fs::read_to_string(dir.join("a.txt")).expect("a.txt");
    std::fs::write(
        dir.join("a.txt"),
        a.replace("line 30 changed", "line 30 changed again"),
    )
    .expect("a.txt");
    h.keys("g");
    wait(&mut h);
    assert!(text(&h, b).contains("\n@@ -27,7 +27,7 @@ line 26\n"));
    assert_eq!(
        marked(&mut h, b),
        Vec::<String>::new(),
        "no mark on the changed hunk"
    );
    goto(&mut h, b, "stash@{1} On main: WIP stash");
    h.keys(";");
    goto(&mut h, b, "stash@{0} On main: fresh");
    h.keys("k");
    answer(&mut h, "Drop stash@{1} \"On main: WIP stash\"?", true);
    wait(&mut h);
    assert_eq!(
        git_in(&mut h, &dir, &["stash", "list", "--format=%gs"]),
        "On main: fresh\n"
    );
}

#[test]
fn marks_a_command_does_not_take_are_not_passed_over_for_point() {
    let mut h = harness();
    let (dir, b) = demo_status(&mut h);
    let staged = git_in(&mut h, &dir, &["diff", "--cached"]);
    goto(&mut h, b, "stash@{0} On main: WIP stash");
    h.keys(";");
    goto(&mut h, b, "modified   b.py");
    h.keys("s");
    wait(&mut h);
    let refusal = "1 stash marked: staging takes marked files and hunks";
    assert!(h.screen().contains(refusal), "{refusal:?}:\n{}", h.screen());
    assert_eq!(
        git_in(&mut h, &dir, &["diff", "--cached"]),
        staged,
        "nothing is staged"
    );
    h.keys("k");
    answer(&mut h, "Drop stash@{0} \"On main: WIP stash\"?", false);
    wait(&mut h);
    assert_eq!(git_in(&mut h, &dir, &["diff", "--name-only"]), "a.txt\nb.py\n");
    assert_eq!(
        git_in(&mut h, &dir, &["stash", "list", "--format=%gs"]),
        "On main: WIP stash\n"
    );
    h.keys("M-U");
    goto(&mut h, b, "modified   b.py");
    h.keys(";");
    goto(&mut h, b, "stash@{0} On main: WIP stash");
    for keys in ["z k", "k"] {
        h.keys(keys);
        h.wait_for(|h| h.screen().contains("Drop stash"), Duration::from_secs(20))
            .expect("Stash Drop asks for a stash, even with file marks");
        h.keys("C-g");
        wait(&mut h);
        assert_eq!(git_in(&mut h, &dir, &["diff", "--name-only"]), "a.txt\nb.py\n");
        assert_eq!(marked(&mut h, b), ["modified   b.py"]);
    }
    // Off a stash row, Discard acts on the marked file instead of the file at point.
    goto(&mut h, b, "modified   a.txt");
    h.keys("k");
    answer(&mut h, "Discard unstaged changes in \"b.py\"?", true);
    wait(&mut h);
    assert_eq!(git_in(&mut h, &dir, &["diff", "--name-only"]), "a.txt\n");
    assert_eq!(
        git_in(&mut h, &dir, &["stash", "list", "--format=%gs"]),
        "On main: WIP stash\n"
    );
}
