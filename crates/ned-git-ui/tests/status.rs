// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "a test stops at its first broken expectation and reads the files git wrote"
)]

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::{BufferId, Pos};
use ned_core::files::attribution::{Attribution, Claimant, resolve};
use ned_core::list::target::selected_window;
use ned_core::value::Value;
use ned_git::parse::quoted_path::RepoPath;
use ned_git_ui::sections::Change;
use ned_text::{RegionState, Selection};
use support::repo::{fixture, git, status_of, wait};
use support::{git_in, text};

fn harness() -> Harness {
    Harness::new(HarnessOpts {
        services: ext::services("git"),
        ..HarnessOpts::default()
    })
    .expect("a harness")
}

fn demo(h: &mut Harness) -> PathBuf {
    fixture(h, "demo")
}

fn goto(h: &mut Harness, b: BufferId, line: &str, nth: usize) -> Pos {
    let all = format!("\n{}", text(h, b));
    let needle = format!("\n{line}\n");
    let at = all
        .match_indices(&needle)
        .nth(nth)
        .map(|(i, _)| i)
        .unwrap_or_else(|| panic!("no line {line:?} in\n{all}"));
    goto_pos(h, at);
    at
}

fn goto_pos(h: &mut Harness, at: Pos) {
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected_window(ed).expect("a window");
        let v = ed.views.get_mut(view).expect("the window");
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
    });
}

fn staged(h: &mut Harness, dir: &Path) -> String {
    git_in(h, dir, &["diff", "--cached", "--name-only"])
}

fn set_option_to(h: &mut Harness, name: &str, value: Value) {
    h.update(|cx| {
        let option = cx.editor().reg.options.id(name).expect("the option");
        ned_core::option::store::set_now(
            cx,
            ned_core::option::store::SetRequest {
                option,
                scope: ned_core::option::OptScope::Global,
                value: Some(value.clone()),
                source: ned_core::option::provenance::Source::Session,
            },
        )
    })
    .unwrap_or_else(|err| panic!("{name} = {value:?}: {err}"));
}

#[test]
fn work_tree_writes_claim_their_files_for_git() {
    let mut h = harness();
    let dir = demo(&mut h);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-4");
    wait(&mut h);
    goto(&mut h, b, "@@ -27,7 +27,7 @@ line 26", 0);
    h.keys("k");
    h.keys("y");
    wait(&mut h);
    let a = std::fs::read_to_string(dir.join("a.txt")).expect("a.txt");
    assert!(a.contains("\nline 30\n") && a.contains("line 3 changed"), "{a}");
    let attribution = |h: &Harness, path: &Path| {
        h.core()
            .read(|r| resolve(r.editor(), path, SystemTime::now()))
            .expect("free")
    };
    assert!(
        matches!(
            attribution(&h, &dir.join("a.txt")),
            Attribution::Claimed {
                by: Claimant::Git,
                ..
            }
        ),
        "the discard claims a.txt"
    );
    assert_eq!(attribution(&h, &dir.join("b.py")), Attribution::External);
    goto(&mut h, b, "modified   b.py", 0);
    h.keys("s");
    wait(&mut h);
    assert_eq!(
        attribution(&h, &dir.join("b.py")),
        Attribution::External,
        "staging writes no work-tree file"
    );
}

#[test]
fn a_hunk_replaced_while_a_discard_asks_is_kept() {
    let mut h = harness();
    let dir = demo(&mut h);
    let (handle, b) = status_of(&mut h, &dir);
    let stage = |h: &mut Harness| {
        git(h, "stage", vec![Value::Int(1), Value::from("a.txt")]);
        handle.refresh(ned_git::Scopes::STATUS_BUFFER);
        wait(h);
    };
    stage(&mut h);
    h.keys("M-4");
    wait(&mut h);
    let first = "@@ -1,6 +1,6 @@";
    goto(&mut h, b, first, 0);
    h.keys("k");
    let replaced = read(&dir, "a.txt").replace("line 3 changed", "replacement");
    std::fs::write(dir.join("a.txt"), &replaced).expect("replace the selected hunk");
    stage(&mut h);
    assert!(text(&h, b).contains(first) && text(&h, b).contains("+replacement"));
    answer(&mut h, "Discard hunk?", true);
    wait(&mut h);
    says_changed(&h, "a.txt");
    assert_eq!(read(&dir, "a.txt"), replaced);
    assert_eq!(git_in(&mut h, &dir, &["show", ":a.txt"]), replaced);
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap_or_default()
}

fn answer(h: &mut Harness, question: &str, yes: bool) {
    let prompt = format!("{question} (y or n)");
    let asked = h.wait_for(|h| h.screen().contains(&prompt), Duration::from_secs(20));
    assert!(asked.is_ok(), "the minibuffer asks {question:?}:\n{}", h.screen());
    h.keys(if yes { "y" } else { "n" });
}

fn select(h: &mut Harness, mark: Pos, head: Pos) {
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected_window(ed).expect("a window");
        let v = ed.views.get_mut(view).expect("the window");
        let primary = v.sels.primary_index();
        v.sels.set(
            primary,
            Selection {
                head,
                mark: Some(mark),
                goal: None,
            },
        );
        v.sels.set_region(RegionState::Active);
    });
}

fn region_active(h: &Harness) -> bool {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let view = ed
                .views
                .get(selected_window(ed).expect("a window"))
                .expect("the window");
            view.sels.region.is_active()
        })
        .expect("free")
}

#[test]
fn staging_a_region_through_the_last_line_preserves_an_open_last_line() {
    let mut h = harness();
    let dir = demo(&mut h);
    git_in(&mut h, &dir, &["config", "status.showUntrackedFiles", "OFF"]);
    std::fs::write(dir.join("last.txt"), "before\n\n").unwrap();
    git_in(&mut h, &dir, &["add", "last.txt"]);
    std::fs::write(dir.join("last.txt"), "before\n\nlast").unwrap();
    let (repo, b) = status_of(&mut h, &dir);
    assert!(repo.snapshot().status.untracked().next().is_none());
    h.keys("M-4");
    wait(&mut h);
    let line = goto(&mut h, b, "+last", 0);
    select(&mut h, line, line + "+last".len());
    h.keys("s");
    wait(&mut h);
    assert_eq!(git_in(&mut h, &dir, &["show", ":last.txt"]), "before\n\nlast");
}

#[test]
fn discarding_and_unstaging_a_later_hunk_leave_an_earlier_copy_of_its_lines_alone() {
    let mut h = harness();
    let dir = demo(&mut h);
    let lines = |from: u32, to: u32| (from..=to).map(|i| format!("L{i}\n")).collect::<String>();
    let block = |change: &str| format!("c1\nc2\nc3\n{change}\nc4\nc5\nc6\n");
    let base = format!("{}{}{}", lines(1, 29), block("OLD"), lines(37, 45));
    std::fs::write(dir.join("r.txt"), &base).expect("a file");
    git_in(&mut h, &dir, &["add", "r.txt"]);
    git_in(&mut h, &dir, &["commit", "-qm", "Add r", "--", "r.txt"]);
    // The copy is closer to the original line number than the displaced hunk is.
    let changed = format!(
        "{}{}f1\nf2\nf3\n{}{}{}",
        lines(1, 21),
        block("NEW"),
        lines(22, 29),
        block("NEW"),
        lines(37, 45)
    );
    let undone = format!(
        "{}{}f1\nf2\nf3\n{}{}{}",
        lines(1, 21),
        block("NEW"),
        lines(22, 29),
        block("OLD"),
        lines(37, 45)
    );
    std::fs::write(dir.join("r.txt"), &changed).expect("changed");
    let (repo, b) = status_of(&mut h, &dir);
    repo.refresh(ned_git::Scopes::STATUS_BUFFER);
    wait(&mut h);
    h.keys("M-4");
    wait(&mut h);
    let later = "@@ -30,7 +40,7 @@ L29";
    goto(&mut h, b, later, 0);
    let removed = goto(&mut h, b, "-OLD", 0);
    let added = goto(&mut h, b, "+NEW", 1);
    select(&mut h, removed, added + "+NEW".len());
    h.keys("k");
    answer(&mut h, "Discard region?", true);
    wait(&mut h);
    assert_eq!(
        read(&dir, "r.txt"),
        undone,
        "discarding the region undoes the later hunk alone"
    );

    std::fs::write(dir.join("r.txt"), &changed).expect("changed again");
    git_in(&mut h, &dir, &["add", "r.txt"]);
    repo.refresh(ned_git::Scopes::STATUS_BUFFER);
    wait(&mut h);
    h.keys("M-4");
    wait(&mut h);
    goto(&mut h, b, later, 0);
    h.keys("u");
    wait(&mut h);
    assert_eq!(
        git_in(&mut h, &dir, &["show", ":r.txt"]),
        undone,
        "unstaging the hunk undoes the later hunk alone"
    );
}

#[test]
fn a_region_across_hunk_bodies_never_stages_the_hunk_at_point() {
    let mut h = harness();
    let dir = demo(&mut h);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-4");
    wait(&mut h);
    let first = goto(&mut h, b, "+line 3 changed", 0);
    let last = goto(&mut h, b, "-line 30", 0);
    select(&mut h, first, last + 1);
    h.keys("s");
    wait(&mut h);
    assert!(h.buffer("Messages").contains("Select lines within one hunk"));
    assert_eq!(staged(&mut h, &dir), "b.py\n");
}

#[test]
fn marking_one_row_through_its_newline_stages_only_that_row() {
    let mut h = harness();
    let dir = demo(&mut h);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-2");
    wait(&mut h);
    let first = goto(&mut h, b, "new.txt", 0);
    let next = goto(&mut h, b, "tmpdir/", 0);
    select(&mut h, first, next);
    h.keys(";");
    assert!(!region_active(&h));
    h.keys("s");
    wait(&mut h);
    assert_eq!(staged(&mut h, &dir), "b.py\nnew.txt\n");
}

#[test]
fn a_region_selects_what_its_text_covers_never_the_section_after_it() {
    let mut h = harness();
    let dir = demo(&mut h);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-4");
    wait(&mut h);
    let first = goto(&mut h, b, "@@ -1,6 +1,6 @@", 0);
    let next = goto(&mut h, b, "@@ -27,7 +27,7 @@ line 26", 0);
    select(&mut h, first, next);
    h.keys("k");
    answer(&mut h, "Discard hunk?", true);
    wait(&mut h);
    let a = read(&dir, "a.txt");
    assert!(!a.contains("line 3 changed"), "the hunk the region covers goes");
    assert!(a.contains("line 30 changed"), "the hunk after the region stays");
    assert!(!region_active(&h), "the region goes with the command");
    // Fold the files after rendering so their hidden bodies still occupy buffer positions.
    h.keys("M-2");
    wait(&mut h);
    let file = goto(&mut h, b, "modified   a.txt", 0);
    let next = goto(&mut h, b, "modified   b.py", 0);
    select(&mut h, file, next + 3);
    h.keys("k");
    answer(&mut h, "Discard unstaged changes in 2 files?", false);
    wait(&mut h);
    select(&mut h, file, next);
    h.keys("s");
    wait(&mut h);
    assert_eq!(staged(&mut h, &dir), "a.txt\nb.py\n");
    assert_eq!(
        git_in(&mut h, &dir, &["diff", "--name-only"]),
        "b.py\n",
        "b.py's unstaged change stays unstaged"
    );
}

#[test]
fn apply_on_the_staged_separator_needs_an_explicit_selection() {
    let mut h = harness();
    let dir = fixture(&mut h, "linear");
    for name in ["a.txt", "b.py"] {
        std::fs::write(dir.join(name), "staged\n").expect("edit");
    }
    git_in(&mut h, &dir, &["add", "a.txt", "b.py"]);
    git_in(
        &mut h,
        &dir,
        &["restore", "--source=HEAD", "--worktree", "a.txt", "b.py"],
    );
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-2");
    wait(&mut h);
    let last = goto(&mut h, b, "modified   b.py", 1);
    let end = last + text(&h, b)[last..].find("\n\n").expect("separator") + 1;
    goto_pos(&mut h, end);
    h.keys("h");
    wait(&mut h);
    assert!(!h.buffer("menu").contains("Applying changes"));
    h.keys("C-q");
    h.keys("M-x").type_text("git.apply").keys("RET");
    wait(&mut h);
    assert!(h.buffer("Messages").contains("Nothing to apply here"));
    assert_eq!(git_in(&mut h, &dir, &["diff", "--name-only"]), "a.txt\nb.py\n");
    select(&mut h, last, end);
    h.keys("h a");
    wait(&mut h);
    assert_eq!(git_in(&mut h, &dir, &["diff", "--name-only"]), "a.txt\n");
}

#[test]
fn deleting_an_untracked_directory_deletes_only_its_untracked_files() {
    let mut h = harness();
    let dir = demo(&mut h);
    std::fs::write(dir.join(".git/info/exclude"), ".env\n").expect("an exclude file");
    std::fs::write(dir.join("tmpdir/.env"), "secret\n").expect("an ignored file");
    git_in(&mut h, &dir.join("tmpdir"), &["init", "-q", "nested"]);
    std::fs::write(dir.join("tmpdir/nested/kept"), "kept\n").expect("a nested repository's file");
    let (_, b) = status_of(&mut h, &dir);
    goto(&mut h, b, "tmpdir/", 0);
    h.keys("k");
    answer(&mut h, "Delete 2 files?", true);
    wait(&mut h);
    assert!(!dir.join("tmpdir/one").exists() && !dir.join("tmpdir/two").exists());
    assert_eq!(read(&dir, "tmpdir/.env"), "secret\n", "an ignored file stays");
    assert_eq!(
        read(&dir, "tmpdir/nested/kept"),
        "kept\n",
        "a nested repository stays"
    );
    assert!(dir.join("tmpdir/nested/.git").is_dir());
    assert!(
        h.buffer("Messages")
            .contains("Left the repository tmpdir/nested/ alone"),
        "{}",
        h.buffer("Messages")
    );
}

#[test]
fn a_marked_discard_of_a_staged_deletion_and_its_untracked_copy_resurrects_and_deletes() {
    let mut h = harness();
    let dir = demo(&mut h);
    git_in(&mut h, &dir, &["rm", "-q", "--cached", "README.md"]);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-2");
    wait(&mut h);
    goto(&mut h, b, "README.md", 0);
    h.keys(";");
    goto(&mut h, b, "deleted    README.md", 0);
    h.keys("; k");
    answer(&mut h, "Discard 2 marked sections?", true);
    wait(&mut h);
    assert!(!dir.join("README.md").exists(), "the untracked copy goes");
    assert_eq!(
        git_in(&mut h, &dir, &["status", "--porcelain", "--", "README.md"]),
        " D README.md\n",
        "the index has the file again"
    );
    let messages = h.buffer("Messages");
    assert!(!messages.contains("Left README.md alone"), "{messages}");
}

#[test]
fn discarding_staged_files_goes_by_their_kind_of_change() {
    let mut h = harness();
    let dir = demo(&mut h);
    std::fs::write(dir.join("notes.txt"), "one\ntwo\n").expect("a new file");
    std::fs::write(dir.join("n.txt"), "first\n").expect("a new file");
    git_in(&mut h, &dir, &["add", "notes.txt", "n.txt"]);
    std::fs::write(dir.join("n.txt"), "first\nedited\n").expect("an unstaged edit");
    git_in(&mut h, &dir, &["rm", "-q", "src/lib.rs"]);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-2");
    wait(&mut h);
    goto(&mut h, b, "new file   notes.txt", 0);
    h.keys("k");
    answer(&mut h, "Delete \"notes.txt\"?", true);
    wait(&mut h);
    assert!(!dir.join("notes.txt").exists());
    goto(&mut h, b, "new file   n.txt", 0);
    h.keys("k");
    answer(&mut h, "Discard staged changes in \"n.txt\"?", true);
    wait(&mut h);
    assert_eq!(read(&dir, "n.txt"), "first\nedited\n");
    let status = git_in(&mut h, &dir, &["status", "--porcelain"]);
    assert!(status.contains("?? n.txt"), "{status}");
    goto(&mut h, b, "deleted    src/lib.rs", 0);
    h.keys("k");
    answer(&mut h, "Resurrect \"src/lib.rs\"?", true);
    wait(&mut h);
    assert_eq!(
        read(&dir, "src/lib.rs"),
        git_in(&mut h, &dir, &["show", "HEAD:src/lib.rs"])
    );
    assert_eq!(
        git_in(&mut h, &dir, &["status", "--porcelain", "--", "src/lib.rs"]),
        ""
    );
}

#[test]
fn discarding_an_addition_and_deletion_in_one_directory_restores_both_paths() {
    let mut h = harness();
    let dir = fixture(&mut h, "linear");
    let old = read(&dir, "src/lib.rs");
    std::fs::write(dir.join("src/new"), "unrelated\n").expect("new file");
    git_in(&mut h, &dir, &["add", "src/new"]);
    git_in(&mut h, &dir, &["rm", "-q", "src/lib.rs"]);
    let (_, b) = status_of(&mut h, &dir);
    goto(&mut h, b, "Staged changes (2)", 0);
    h.keys("k");
    answer(&mut h, "Resurrect \"src/lib.rs\"?", true);
    answer(&mut h, "Delete \"src/new\"?", true);
    wait(&mut h);
    assert!(!dir.join("src/new").exists());
    assert_eq!(read(&dir, "src/lib.rs"), old);
    assert_eq!(git_in(&mut h, &dir, &["status", "--porcelain"]), "");
}

#[test]
fn discarding_a_folded_deletion_checks_just_that_file_in_a_cut_diff() {
    use ned_git::parse::diff::DiffSet;

    let mut h = harness();
    let dir = fixture(&mut h, "linear");
    git_in(&mut h, &dir, &["rm", "-q", "a.txt", "b.py"]);
    let (repo, b) = status_of(&mut h, &dir);
    let mut shown = (*repo.snapshot()).clone();
    let mut cut = DiffSet {
        truncated: true,
        ..DiffSet::default()
    };
    cut.add_status(&shown.status, true);
    shown.staged = Arc::new(cut);
    show_old_staged_file(&mut h, &repo, b, &shown, "a.txt");
    goto(&mut h, b, "deleted    a.txt", 0);
    h.keys("k");
    answer(&mut h, "Resurrect \"a.txt\"?", true);
    wait(&mut h);
    assert_eq!(git_in(&mut h, &dir, &["status", "--porcelain"]), "D  b.py\n");
}

/// Run `act` under the index lock, then `edit` while ned's write waits for the lock.
fn while_index_is_held(
    h: &mut Harness,
    dir: &Path,
    act: impl FnOnce(&mut Harness),
    edit: impl FnOnce(&mut Harness),
) {
    let worktree = Value::from(dir.to_string_lossy().as_ref());
    git(h, "lock", vec![worktree.clone()]);
    act(h);
    assert_eq!(
        git(h, "busy", vec![Value::Int(10_000)]),
        Value::Bool(true),
        "the write waits:\n{}",
        h.screen()
    );
    edit(h);
    git(h, "unlock", vec![worktree]);
    wait(h);
}

fn says_changed(h: &Harness, name: &str) {
    let messages = h.buffer("Messages");
    assert!(
        messages.contains(&format!("{name} changed since it was shown")),
        "{messages}"
    );
}

#[test]
fn a_waiting_binary_discard_checks_bytes_even_if_the_stamp_is_unchanged() {
    let mut h = harness();
    let dir = fixture(&mut h, "linear");
    let file = dir.join("a.txt");
    std::fs::write(&file, b"new\0image").expect("binary change");
    git_in(&mut h, &dir, &["add", "a.txt"]);
    let mtime = file.metadata().expect("stat").modified().expect("mtime");
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-2");
    wait(&mut h);
    goto(&mut h, b, "modified   a.txt (binary)", 0);
    while_index_is_held(
        &mut h,
        &dir,
        |h| {
            h.keys("k");
            answer(h, "Discard staged changes in \"a.txt\"?", true);
        },
        |_| {
            std::fs::write(&file, b"my!\0image").expect("save");
            ned_platform::test_tools::set_modified(&file, mtime).expect("preserve mtime");
        },
    );
    assert_eq!(std::fs::read(&file).expect("read"), b"my!\0image");
    assert_eq!(staged(&mut h, &dir), "a.txt\n");
    says_changed(&h, "a.txt");
}

#[test]
fn a_save_stops_forced_unstage_before_the_first_commit() {
    for keys in ["u", "M-x git.file_unstage RET"] {
        let mut h = harness();
        let dir = ned_platform::path::canonical(h.fixture().dir()).expect("fixture");
        git_in(&mut h, &dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "original\n").expect("file");
        git_in(&mut h, &dir, &["add", "a.txt"]);
        if keys == "u" {
            let (_, b) = status_of(&mut h, &dir);
            h.keys("M-2");
            wait(&mut h);
            goto(&mut h, b, "new file   a.txt", 0);
        } else {
            visit(&mut h, &dir, "a.txt");
        }
        while_index_is_held(
            &mut h,
            &dir,
            |h| {
                h.keys(keys);
            },
            |_| std::fs::write(dir.join("a.txt"), "saved meanwhile\n").expect("another save"),
        );
        assert_eq!(git_in(&mut h, &dir, &["show", ":a.txt"]), "original\n");
        assert_eq!(read(&dir, "a.txt"), "saved meanwhile\n");
        says_changed(&h, "a.txt");
    }
}

#[test]
fn a_waiting_discard_keeps_what_was_saved_meanwhile() {
    let mut h = harness();
    let dir = demo(&mut h);
    std::fs::write(dir.join("notes.txt"), "one\n").expect("a new file");
    git_in(&mut h, &dir, &["add", "notes.txt"]);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-2");
    wait(&mut h);
    goto(&mut h, b, "new file   notes.txt", 0);
    let file = dir.join("notes.txt");
    while_index_is_held(
        &mut h,
        &dir,
        |h| {
            h.keys("k");
            answer(h, "Delete \"notes.txt\"?", true);
        },
        |_| std::fs::write(&file, "one\nsaved meanwhile\n").expect("another program saves"),
    );
    assert_eq!(read(&dir, "notes.txt"), "one\nsaved meanwhile\n");
    assert_eq!(
        git_in(&mut h, &dir, &["show", ":notes.txt"]),
        "one\n",
        "still staged"
    );
    says_changed(&h, "notes.txt");

    goto(&mut h, b, "modified   a.txt", 0);
    let saved = format!("{}saved meanwhile\n", read(&dir, "a.txt"));
    while_index_is_held(
        &mut h,
        &dir,
        |h| {
            h.keys("k");
            answer(h, "Discard unstaged changes in \"a.txt\"?", true);
        },
        |_| std::fs::write(dir.join("a.txt"), &saved).expect("another program saves"),
    );
    assert_eq!(read(&dir, "a.txt"), saved);
}

#[test]
fn a_waiting_discard_keeps_a_file_staged_anew_meanwhile() {
    let mut h = harness();
    let dir = demo(&mut h);
    std::fs::write(dir.join("notes.txt"), "one\n").expect("a new file");
    git_in(&mut h, &dir, &["add", "notes.txt"]);
    let (_, b) = status_of(&mut h, &dir);
    let other = git_in(&mut h, &dir, &["rev-parse", "HEAD:a.txt"]);
    h.keys("M-2");
    wait(&mut h);
    goto(&mut h, b, "new file   notes.txt", 0);
    let worktree = Value::from(dir.to_string_lossy().as_ref());
    // Publish the new index by rename, as Git does.
    let index = dir.join(".git/index");
    let kept = dir.join(".git/kept");
    std::fs::copy(&index, &kept).expect("a copy of the index");
    git_in(
        &mut h,
        &dir,
        &[
            "update-index",
            "--cacheinfo",
            &format!("100644,{},notes.txt", other.trim()),
        ],
    );
    let theirs = std::fs::read(&index).expect("the other index");
    std::fs::rename(&kept, &index).expect("the index of before");
    wait(&mut h);
    git(&mut h, "lock", vec![worktree]);
    h.keys("k");
    answer(&mut h, "Delete \"notes.txt\"?", true);
    assert_eq!(git(&mut h, "busy", vec![Value::Int(10_000)]), Value::Bool(true));
    std::fs::write(dir.join(".git/index.lock"), theirs).expect("the holder writes");
    std::fs::rename(dir.join(".git/index.lock"), &index).expect("the holder publishes");
    wait(&mut h);
    assert_eq!(read(&dir, "notes.txt"), "one\n");
    assert_eq!(
        git_in(&mut h, &dir, &["rev-parse", ":notes.txt"]),
        other,
        "what the other program staged stays"
    );
    says_changed(&h, "notes.txt");
}

#[test]
fn a_file_changed_while_a_discard_asks_is_kept() {
    let mut h = harness();
    let dir = demo(&mut h);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-4");
    wait(&mut h);
    for (line, question, shown, now) in [
        (
            "modified   a.txt",
            "Discard unstaged changes in \"a.txt\"?",
            "line 40\n",
            "line 40\nsaved meanwhile\n",
        ),
        (
            "@@ -27,7 +27,7 @@ line 26",
            "Discard hunk?",
            "line 30 changed\n",
            "line 30 saved meanwhile\n",
        ),
    ] {
        goto(&mut h, b, line, 0);
        h.keys("k");
        let prompt = format!("{question} (y or n)");
        h.wait_for(|h| h.screen().contains(&prompt), Duration::from_secs(20))
            .expect("the question");
        let saved = read(&dir, "a.txt").replace(shown, now);
        std::fs::write(dir.join("a.txt"), &saved).expect("another program saves");
        h.keys("y");
        wait(&mut h);
        assert_eq!(read(&dir, "a.txt"), saved, "{question}");
        says_changed(&h, "a.txt");
        h.keys("M-4");
        wait(&mut h);
    }
}

#[test]
fn staging_everything_leaves_out_a_save_during_confirmation() {
    let mut h = harness();
    let dir = demo(&mut h);
    let _ = status_of(&mut h, &dir);
    h.keys("S");
    h.wait_for(
        |h| h.screen().contains("Stage all changes?"),
        Duration::from_secs(20),
    )
    .expect("the question");
    let saved = format!("{}more\n", read(&dir, "a.txt"));
    std::fs::write(dir.join("a.txt"), &saved).expect("another save");
    h.keys("y");
    wait(&mut h);
    assert_eq!(read(&dir, "a.txt"), saved);
    assert_eq!(staged(&mut h, &dir), "b.py\n");
    says_changed(&h, "a.txt");
}

/// Two staged files with further edits. Cut the displayed patch inside its first file.
fn cut_status(
    h: &mut Harness,
    unborn: bool,
    cut_unstaged: bool,
    clean: Option<Change>,
) -> (PathBuf, BufferId) {
    use ned_core::section::{SectionWriter, render_inline};
    use ned_git::parse::diff;
    use ned_git_ui::sections::SectionData;
    use ned_git_ui::status::Sections;

    let dir = ned_platform::path::canonical(h.fixture().dir()).expect("fixture");
    git_in(h, &dir, &["init", "-q", "-b", "main"]);
    if !unborn {
        std::fs::write(dir.join("a"), "base\n").expect("base file");
        git_in(h, &dir, &["add", "a"]);
        git_in(h, &dir, &["commit", "-qm", "Base"]);
    }
    for name in ["a", "b"] {
        std::fs::write(dir.join(name), "index\n").expect("file");
    }
    git_in(h, &dir, &["add", "a", "b"]);
    for name in ["a", "b"] {
        std::fs::write(dir.join(name), "edited\n").expect("edit");
    }
    let (repo, b) = status_of(h, &dir);
    let mut shown = repo.snapshot();
    // Let the repository advance past the document about to be displayed.
    if let Some(change) = clean {
        match change {
            Change::Staged => git_in(h, &dir, &["restore", "--staged", "a", "b"]),
            Change::Unstaged => git_in(h, &dir, &["add", "a", "b"]),
            Change::Untracked => unreachable!(),
        };
        repo.refresh(ned_git::Scopes::STATUS_BUFFER);
        wait(h);
        let now = repo.snapshot();
        assert!(ned_git_ui::sections::diff_of(&now, change).is_some_and(diff::DiffSet::is_empty));
    }
    let snapshot = Arc::make_mut(&mut shown);
    const LIMIT: usize = 16;
    for (set, cached) in [(&mut snapshot.staged, true), (&mut snapshot.unstaged, false)] {
        if cached || cut_unstaged {
            let raw = set.files[0].raw();
            let mut cut = diff::captured(&raw.slice(..LIMIT), raw.len() > LIMIT);
            assert!(cut.truncated && cut.files.is_empty());
            cut.add_status(&snapshot.status, cached);
            *set = Arc::new(cut);
        }
    }
    h.update(|cx| {
        let sections = Sections::new(cx.editor(), &repo).expect("Git sections");
        let mut writer = SectionWriter::new();
        writer.data(shown.clone()).stamp_with(SectionData::stamp);
        sections.headers(&mut writer, &shown);
        sections.untracked(&mut writer, &shown, false);
        sections.changes(&mut writer, &shown, Change::Unstaged, false);
        sections.changes(&mut writer, &shown, Change::Staged, false);
        render_inline(cx, b, writer.finish()).expect("show the cut diffs");
    });
    (dir, b)
}

#[test]
fn stage_all_with_a_cut_staged_diff() {
    for (unborn, key) in [(true, "s"), (false, "S"), (true, "git.stage_all_untracked")] {
        let mut h = harness();
        std::fs::write(h.fixture().dir().join("c"), "new\n").expect("untracked file");
        let (dir, b) = cut_status(&mut h, unborn, key != "s", None);
        let include_untracked = key == "git.stage_all_untracked";
        goto(&mut h, b, "Unstaged changes (2)", 0);
        if include_untracked {
            h.keys("M-x").type_text(key).keys("RET");
        } else {
            h.keys(key);
        }
        answer(&mut h, "Stage all changes?", true);
        wait(&mut h);
        assert_eq!(git_in(&mut h, &dir, &["diff", "--name-only"]), "");
        assert_eq!(git_in(&mut h, &dir, &["show", ":b"]), "edited\n");
        let tracked = git_in(&mut h, &dir, &["ls-files", "--", "c"]);
        assert_eq!(tracked, if include_untracked { "c\n" } else { "" });
    }

    for cut_unstaged in [false, true] {
        let mut h = harness();
        let (dir, b) = cut_status(&mut h, true, cut_unstaged, None);
        goto(&mut h, b, "modified   a", 0);
        h.keys("s");
        wait(&mut h);
        assert_eq!(git_in(&mut h, &dir, &["show", ":a"]), "edited\n");
        assert_eq!(git_in(&mut h, &dir, &["show", ":b"]), "index\n");
    }

    // The separator must refuse even when the staged diff is stale.
    let mut h = harness();
    let (dir, b) = cut_status(&mut h, false, true, Some(Change::Staged));
    goto(&mut h, b, "", 1);
    h.keys("s");
    wait(&mut h);
    assert!(h.buffer("Messages").contains("Nothing to stage here"));
    goto(&mut h, b, "Unstaged changes (2)", 0);
    h.keys("s");
    answer(&mut h, "Stage all changes?", false);
    goto_pos(&mut h, 0);
    h.keys("S");
    answer(&mut h, "Stage all changes?", false);
    assert_eq!(staged(&mut h, &dir), "");
}

#[test]
fn unstage_all_with_a_cut_staged_diff() {
    for (unborn, key) in [(true, "U"), (false, "u")] {
        let mut h = harness();
        let (dir, b) = cut_status(&mut h, unborn, true, None);
        goto(&mut h, b, "Staged changes (2)", 0);
        h.keys(key);
        answer(&mut h, "Unstage all changes?", true);
        wait(&mut h);
        assert_eq!(staged(&mut h, &dir), "");
        let files = git_in(&mut h, &dir, &["ls-files"]);
        assert_eq!(files, if unborn { "" } else { "a\n" });
        assert_eq!(read(&dir, "a"), "edited\n");
        assert_eq!(read(&dir, "b"), "edited\n");
    }

    let mut h = harness();
    let (dir, b) = cut_status(&mut h, false, true, Some(Change::Unstaged));
    goto(&mut h, b, "", 2);
    h.keys("u");
    wait(&mut h);
    assert!(h.buffer("Messages").contains("Nothing to unstage here"));
    goto(&mut h, b, "Staged changes (2)", 0);
    h.keys("u");
    answer(&mut h, "Unstage all changes?", false);
    goto_pos(&mut h, 0);
    h.keys("U");
    answer(&mut h, "Unstage all changes?", false);
    assert_eq!(staged(&mut h, &dir), "a\nb\n");
    conflict_keep::unstage_during_index_change();
}

#[test]
fn staging_an_untracked_directory_only_adds_the_files_it_listed() {
    let mut h = harness();
    let dir = demo(&mut h);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-2");
    wait(&mut h);
    goto(&mut h, b, "tmpdir/", 0);
    while_index_is_held(
        &mut h,
        &dir,
        |h| {
            h.keys("s");
        },
        |_| std::fs::write(dir.join("tmpdir/late"), "later\n").expect("a new file"),
    );
    assert_eq!(staged(&mut h, &dir), "b.py\ntmpdir/one\ntmpdir/two\n");
}

#[test]
fn discarding_a_staged_new_file_with_unstaged_edits_never_stores_them() {
    for (unborn, hidden) in [(false, false), (true, false), (false, true)] {
        let mut h = harness();
        let mut dir = demo(&mut h);
        if unborn {
            dir.push("fresh");
            std::fs::create_dir(&dir).expect("a directory");
            git_in(&mut h, &dir, &["init", "-q"]);
        }
        std::fs::write(dir.join("n.txt"), "placeholder\n").expect("a new file");
        git_in(&mut h, &dir, &["add", "n.txt"]);
        if hidden {
            git_in(&mut h, &dir, &["update-index", "--assume-unchanged", "n.txt"]);
        }
        std::fs::write(dir.join("n.txt"), "placeholder\nprivate\n").expect("an unstaged edit");
        let (repo, b) = status_of(&mut h, &dir);
        if hidden {
            let mut shown = (*repo.snapshot()).clone();
            Arc::make_mut(&mut shown.staged).truncated = true;
            show_old_staged_file(&mut h, &repo, b, &shown, "n.txt");
        } else {
            h.keys("M-2");
            wait(&mut h);
        }
        goto(&mut h, b, "new file   n.txt", 0);
        h.keys("k");
        answer(&mut h, "Discard staged changes in \"n.txt\"?", true);
        wait(&mut h);
        let status = git_in(&mut h, &dir, &["status", "--porcelain", "--", "n.txt"]);
        assert_eq!(status, "?? n.txt\n");
        assert_eq!(read(&dir, "n.txt"), "placeholder\nprivate\n");
        let blob = git_in(&mut h, &dir, &["hash-object", "n.txt"]);
        let stored = git_in(
            &mut h,
            &dir,
            &["cat-file", "--batch-all-objects", "--batch-check=%(objectname)"],
        );
        assert!(!stored.contains(blob.trim()), "the edits are in no object");
    }
}

#[test]
fn unstaging_a_renamed_file_unstages_both_its_names() {
    let mut h = harness();
    let dir = demo(&mut h);
    git_in(&mut h, &dir, &["mv", "README.md", "moved.md"]);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-2");
    wait(&mut h);
    let heading = "renamed    README.md -> moved.md";
    goto(&mut h, b, heading, 0);
    h.keys("u");
    wait(&mut h);
    assert_eq!(
        git_in(
            &mut h,
            &dir,
            &["status", "--porcelain", "--", "README.md", "moved.md"]
        ),
        " D README.md\n?? moved.md\n"
    );
}

#[test]
fn discarding_a_new_submodule_is_refused_before_anything_changes() {
    let mut h = harness();
    let dir = demo(&mut h);
    let module = dir.join("module");
    std::fs::create_dir(&module).expect("a directory");
    git_in(&mut h, &module, &["init", "-q"]);
    std::fs::write(module.join("f"), "in the module\n").expect("a file");
    git_in(&mut h, &module, &["add", "f"]);
    git_in(&mut h, &module, &["commit", "-qm", "First"]);
    git_in(
        &mut h,
        &dir,
        &["-c", "advice.addEmbeddedRepo=false", "add", "module"],
    );
    let before = git_in(&mut h, &dir, &["ls-files", "-s"]);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-2");
    wait(&mut h);
    goto(&mut h, b, "new file   module", 0);
    h.keys("k");
    wait(&mut h);
    let messages = h.buffer("Messages");
    assert!(
        messages.contains("module is a submodule") && !h.screen().contains("(y or n)"),
        "{messages}\n{}",
        h.screen()
    );
    assert_eq!(git_in(&mut h, &dir, &["ls-files", "-s"]), before);
    assert_eq!(read(&module, "f"), "in the module\n");
}

#[test]
fn an_unstaged_discard_keeps_the_staged_copy_it_would_restore_from() {
    let mut h = harness();
    let dir = demo(&mut h);
    let saved = read(&dir, "b.py");
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-2");
    wait(&mut h);
    goto(&mut h, b, "modified   b.py", 0);
    h.keys("k");
    h.wait_for(
        |h| h.screen().contains("Discard unstaged changes in"),
        Duration::from_secs(20),
    )
    .expect("the question");
    git_in(&mut h, &dir, &["restore", "--staged", "--", "b.py"]);
    h.keys("y");
    wait(&mut h);
    assert_eq!(read(&dir, "b.py"), saved);
    says_changed(&h, "b.py");
}

/// A failed staged read leaves its previous rows alongside the new HEAD and status.
fn show_old_staged_file(
    h: &mut Harness,
    repo: &ned_git::RepoHandle,
    b: BufferId,
    old: &ned_git::RepoSnapshot,
    name: &str,
) {
    use ned_core::section::{SectionWriter, render_inline};
    use ned_git_ui::sections::SectionData;
    use ned_git_ui::status::Sections;

    repo.refresh(ned_git::Scopes::STATUS_BUFFER);
    wait(h);
    let mut shown = repo.snapshot();
    Arc::make_mut(&mut shown).staged = Arc::clone(&old.staged);
    let (file, _) = shown.staged.file(&RepoPath::from(name)).expect("old staged file");
    h.update(|cx| {
        let sections = Sections::new(cx.editor(), repo).expect("Git sections");
        let mut writer = SectionWriter::new();
        writer.data(shown.clone()).stamp_with(SectionData::stamp);
        sections.file(&mut writer, &shown, Change::Staged, file, false);
        render_inline(cx, b, writer.finish()).expect("show the retained diff");
    });
}

fn staged_copy(h: &mut Harness) -> (PathBuf, ned_git::RepoHandle, BufferId) {
    let dir = demo(h);
    git_in(h, &dir, &["config", "diff.renames", "copies"]);
    git_in(h, &dir, &["config", "status.renames", "copies"]);
    std::fs::copy(dir.join("README.md"), dir.join("copy.md")).expect("copy");
    std::fs::write(dir.join("README.md"), "changed source\n").expect("source");
    git_in(h, &dir, &["add", "README.md", "copy.md"]);
    let (repo, b) = status_of(h, &dir);
    let shown = repo.snapshot();
    let (_, copy) = shown.staged.file(&RepoPath::from("copy.md")).expect("copy");
    assert_eq!(copy.status, ned_git::parse::diff::FileStatus::Copied);
    assert_eq!(copy.blobs(), None);
    (dir, repo, b)
}

#[test]
fn an_old_copy_heading_cannot_delete_the_replacement_in_a_newer_status() {
    let mut h = harness();
    let (dir, repo, b) = staged_copy(&mut h);
    let old = repo.snapshot();
    std::fs::write(dir.join("copy.md"), "replacement\n").expect("new content");
    git_in(&mut h, &dir, &["add", "copy.md"]);
    show_old_staged_file(&mut h, &repo, b, &old, "copy.md");
    goto(&mut h, b, "new file   README.md -> copy.md", 0);
    h.keys("k");
    wait(&mut h);
    says_changed(&h, "copy.md");
    assert!(!h.screen().contains("Delete \"copy.md\"?"));
    assert_eq!(read(&dir, "copy.md"), "replacement\n");
    assert_eq!(git_in(&mut h, &dir, &["show", ":copy.md"]), "replacement\n");
}

#[test]
fn a_copy_without_an_index_line_is_bound_to_the_shown_entry() {
    let mut h = harness();
    let (dir, _repo, b) = staged_copy(&mut h);
    h.keys("M-2");
    wait(&mut h);
    goto(&mut h, b, "new file   README.md -> copy.md", 0);
    h.keys("k");
    h.wait_for(
        |h| h.screen().contains("Delete \"copy.md\"?"),
        Duration::from_secs(20),
    )
    .expect("the question");
    std::fs::write(dir.join("copy.md"), "replacement\n").expect("new content");
    git_in(&mut h, &dir, &["add", "copy.md"]);
    h.keys("y");
    wait(&mut h);
    assert_eq!(read(&dir, "copy.md"), "replacement\n");
    assert_eq!(git_in(&mut h, &dir, &["show", ":copy.md"]), "replacement\n");
    says_changed(&h, "copy.md");
}

#[test]
fn discarding_marked_copy_hunks_keeps_the_unmarked_change() {
    let mut h = harness();
    let dir = demo(&mut h);
    git_in(&mut h, &dir, &["config", "diff.renames", "copies"]);
    git_in(&mut h, &dir, &["config", "status.renames", "copies"]);
    let base = git_in(&mut h, &dir, &["show", "HEAD:a.txt"]);
    let keep = base.replace("line 30\n", "copy thirty\n");
    let copy = keep
        .replace("line 3\n", "copy three\n")
        .replace("line 16\n", "copy sixteen\n");
    std::fs::write(dir.join("copy.txt"), copy).expect("copy");
    git_in(&mut h, &dir, &["add", "a.txt", "copy.txt"]);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-4");
    wait(&mut h);
    goto(&mut h, b, "+copy three", 0);
    h.keys(";");
    goto(&mut h, b, "+copy sixteen", 0);
    h.keys("; k");
    answer(&mut h, "Discard 2 marked sections?", true);
    wait(&mut h);
    assert_eq!(read(&dir, "copy.txt"), keep);
    assert_eq!(git_in(&mut h, &dir, &["show", ":copy.txt"]), keep);
}

#[test]
fn restore_in_scratch_asks_for_a_file_even_at_the_repository_root() {
    let mut h = harness();
    let dir = demo(&mut h);
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.create_buffer(ned_core::buffer::BufferSpec::scratch("in repo").in_dir(dir.clone()));
        let view = selected_window(ed).expect("a window");
        ed.show_buffer(view, b);
    });
    h.keys("M-x").type_text("git.file_restore").keys("RET");
    h.wait_for(|h| h.screen().contains("Restore file"), Duration::from_secs(20))
        .expect("the tracked file picker");
    h.keys("C-g");
}

#[test]
fn restoring_a_directory_checks_every_tracked_child_before_writing() {
    let mut h = harness();
    let dir = demo(&mut h);
    for file in ["first", "second"] {
        std::fs::write(dir.join("src").join(file), "base\n").expect("a file");
    }
    git_in(&mut h, &dir, &["add", "src"]);
    std::fs::write(dir.join("src/first"), "before\n").expect("an edit");
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.create_buffer(ned_core::buffer::BufferSpec::scratch("in src"));
        let listing = ed.buffers.get_mut(b).expect("the buffer");
        listing.dir = dir.join("src");
        listing.props.kind = Arc::from(ned_core::buffer::kind::DIR_LISTING);
        let view = selected_window(ed).expect("a window");
        ed.show_buffer(view, b);
    });
    h.keys("M-x").type_text("git.file_restore").keys("RET");
    h.wait_for(
        |h| h.screen().contains("Restore 3 tracked files in src?"),
        Duration::from_secs(20),
    )
    .expect("the question");
    std::fs::write(dir.join("src/second"), "saved meanwhile\n").expect("another edit");
    h.keys("y");
    wait(&mut h);
    assert_eq!(read(&dir, "src/second"), "saved meanwhile\n");
    assert_eq!(read(&dir, "src/first"), "before\n");
    says_changed(&h, "src/second");

    // Git would remove the entire replacement directory to restore a tracked file.
    std::fs::rename(dir.join("src/second"), dir.join("saved")).expect("move the edit aside");
    std::fs::create_dir(dir.join("src/second")).expect("replacement directory");
    std::fs::write(dir.join("src/second/notes"), "untracked work\n").expect("new file");
    h.keys("M-x").type_text("git.file_restore").keys("RET");
    h.wait_for(
        |h| h.screen().contains("Cannot restore over src/second"),
        Duration::from_secs(20),
    )
    .expect("the directory blocks the entire restore");
    assert_eq!(read(&dir, "src/second/notes"), "untracked work\n");
    assert_eq!(read(&dir, "src/first"), "before\n");
}

#[test]
fn a_file_checkout_keeps_an_edit_staged_only_in_the_index() {
    let mut h = harness();
    let dir = demo(&mut h);
    let saved = read(&dir, "a.txt");
    visit(&mut h, &dir, "a.txt");
    h.keys("M-x").type_text("git.file_checkout").keys("RET");
    for prompt in ["Checkout file", "from revision"] {
        h.wait_for(|h| h.screen().contains(prompt), Duration::from_secs(20))
            .expect("the prompt");
        h.keys("RET");
    }
    h.wait_for(|h| h.screen().contains("(y or n)"), Duration::from_secs(20))
        .expect("the question");
    let other = git_in(&mut h, &dir, &["rev-parse", "HEAD:b.py"]);
    git_in(
        &mut h,
        &dir,
        &[
            "update-index",
            "--cacheinfo",
            &format!("100644,{},a.txt", other.trim()),
        ],
    );
    h.keys("y");
    wait(&mut h);
    assert_eq!(git_in(&mut h, &dir, &["rev-parse", ":a.txt"]), other);
    assert_eq!(read(&dir, "a.txt"), saved);
    says_changed(&h, "a.txt");
}

fn twins(first: &str, second: &str) -> String {
    let lines = |from: u32| (from..from + 10).map(|i| format!("L{i}\n")).collect::<String>();
    let block = |change: &str| format!("c1\nc2\nc3\n{change}\nc4\nc5\nc6\n");
    format!(
        "{}{}{}{}{}",
        lines(1),
        block(first),
        lines(11),
        block(second),
        lines(21)
    )
}

#[test]
fn reapplying_a_reversed_hunk_leaves_its_shifted_twin_alone() {
    let mut h = harness();
    let dir = fixture(&mut h, "linear");
    let file = dir.join("t.txt");
    std::fs::write(&file, twins("OLD", "OLD")).expect("base");
    git_in(&mut h, &dir, &["add", "t.txt"]);
    git_in(&mut h, &dir, &["commit", "-qm", "Twins"]);
    let shifted = |second| "prefix\n".repeat(17) + &twins("OLD", second);
    std::fs::write(&file, shifted("NEW")).expect("two changes");
    git_in(&mut h, &dir, &["add", "t.txt"]);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-4");
    wait(&mut h);
    goto(&mut h, b, "+NEW", 0);
    h.keys("v");
    answer(&mut h, "Reverse hunk?", true);
    wait(&mut h);
    assert_eq!(read(&dir, "t.txt"), shifted("OLD"));
    for _ in 0..2 {
        h.keys("M-4");
        wait(&mut h);
        goto(&mut h, b, "+NEW", 0);
        h.keys("a");
        wait(&mut h);
        assert_eq!(read(&dir, "t.txt"), shifted("NEW"));
    }
}

#[test]
fn discarding_an_edit_that_moved_to_its_twin_is_refused() {
    let mut h = harness();
    let dir = demo(&mut h);
    let write = |a, b| std::fs::write(dir.join("t.txt"), twins(a, b)).expect("write");
    write("OLD", "OLD");
    git_in(&mut h, &dir, &["add", "t.txt"]);
    write("NEW", "OLD");
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-4");
    wait(&mut h);
    goto(&mut h, b, "+NEW", 0);
    h.keys("k");
    h.wait_for(|h| h.screen().contains("Discard hunk?"), Duration::from_secs(20))
        .expect("the question");
    write("OLD", "NEW");
    h.keys("y");
    wait(&mut h);
    assert_eq!(read(&dir, "t.txt"), twins("OLD", "NEW"));
    says_changed(&h, "t.txt");
}

#[test]
fn an_old_staged_hunk_with_a_new_head_cannot_reverse_a_commit() {
    let mut h = harness();
    let dir = demo(&mut h);
    let (repo, b) = status_of(&mut h, &dir);
    let old = repo.snapshot();
    git_in(&mut h, &dir, &["commit", "-qm", "Other commit"]);
    show_old_staged_file(&mut h, &repo, b, &old, "b.py");
    assert_ne!(repo.snapshot().head.oid, old.head.oid);
    goto(&mut h, b, "+    return 10", 0);
    h.keys("u");
    wait(&mut h);
    says_changed(&h, "b.py");
    assert_eq!(staged(&mut h, &dir), "");
}

#[test]
fn a_new_head_stops_a_waiting_hunk_unstage_discard_or_amend() {
    for (keys, line) in [
        ("u", "+    return 10"),
        ("k", "+added line"),
        ("c e", "+    return 10"),
    ] {
        let mut h = harness();
        let dir = demo(&mut h);
        std::fs::write(dir.join("added.txt"), "added line\n").expect("new file");
        git_in(&mut h, &dir, &["add", "added.txt"]);
        let tree = git_in(&mut h, &dir, &["write-tree"]);
        let other = git_in(
            &mut h,
            &dir,
            &["commit-tree", tree.trim(), "-p", "HEAD", "-m", "Other commit"],
        );
        let (_, b) = status_of(&mut h, &dir);
        h.keys("M-4");
        wait(&mut h);
        goto(&mut h, b, line, 0);
        while_index_is_held(
            &mut h,
            &dir,
            |h| {
                h.keys(keys);
                if keys == "k" {
                    answer(h, "Delete \"added.txt\"?", true);
                }
            },
            |h| {
                git_in(h, &dir, &["update-ref", "HEAD", other.trim()]);
            },
        );
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "HEAD"]), other);
        assert_eq!(staged(&mut h, &dir), "");
        assert_eq!(read(&dir, "added.txt"), "added line\n");
        assert!(h.buffer("Messages").contains("changed meanwhile"), "{keys}");
    }
}

#[test]
fn the_process_log_keeps_a_diagnostic_beyond_the_raw_capture() {
    use std::cell::RefCell;
    use std::rc::Rc;

    use ned_git::cli::Invocation;
    use ned_git::repo::class::Classes;
    use ned_git_ui::process_buffer::{self, GitRun};

    let mut h = harness();
    let dir = demo(&mut h);
    let (repo, _) = status_of(&mut h, &dir);
    let inv = Invocation::new(Classes::INDEX, ["add", "--", "missing-for-log"]).limit(8);
    let result = Rc::new(RefCell::new(None));
    let slot = Rc::clone(&result);
    h.run("git add", move |core| async move {
        let op = GitRun::Write(ned_git::WriteOp::raw(inv));
        *slot.borrow_mut() = Some(process_buffer::run(&core, &repo, op).await);
    });
    h.wait_for(|_| result.borrow().is_some(), Duration::from_secs(20))
        .expect("the job finishes");
    assert!(result.take().expect("a result").is_err());
    h.keys("$");
    wait(&mut h);
    let log = h.buffer("process: demo");
    assert!(
        log.lines()
            .any(|line| line.contains("fatal:") && line.contains("missing-for-log")),
        "{log}"
    );
}

#[test]
fn a_directory_created_during_a_rename_wait_cannot_redirect_the_move() {
    let mut h = harness();
    let dir = demo(&mut h);
    visit(&mut h, &dir, "a.txt");
    let before = read(&dir, "a.txt");
    while_index_is_held(
        &mut h,
        &dir,
        |h| {
            h.keys("M-x git.file_rename RET");
            h.wait_for(
                |h| h.screen().contains("Rename a.txt to file"),
                Duration::from_secs(20),
            )
            .expect("rename prompt");
            h.keys("C-a C-k").type_text("src").keys("RET");
        },
        |_| std::fs::create_dir(dir.join("src/a.txt")).expect("new directory"),
    );
    says_changed(&h, "src/a.txt");
    assert_eq!(read(&dir, "a.txt"), before);
    assert!(!dir.join("src/a.txt/a.txt").exists());
    assert_eq!(git_in(&mut h, &dir, &["ls-files", "--", "a.txt"]), "a.txt\n");
    h.update(|cx| assert!(cx.editor().buffers.visiting(&dir.join("a.txt")).is_some()));
}

#[test]
fn a_queued_patch_cannot_stage_the_wrong_twin_after_an_index_change() {
    let mut h = harness();
    let dir = demo(&mut h);
    let write = |text| std::fs::write(dir.join("t.txt"), text).expect("write");
    let other = format!("{}{}", "more\n".repeat(17), twins("OLD", "OLD"));
    write(other.clone());
    git_in(&mut h, &dir, &["add", "t.txt"]);
    let theirs = std::fs::read(dir.join(".git/index")).expect("another index");
    write(twins("OLD", "OLD"));
    git_in(&mut h, &dir, &["add", "t.txt"]);
    write(twins("OLD", "NEW"));
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-4");
    wait(&mut h);
    goto(&mut h, b, "+NEW", 0);
    git(&mut h, "lock", vec![Value::from(dir.to_string_lossy().as_ref())]);
    h.keys("s");
    assert_eq!(git(&mut h, "busy", vec![Value::Int(10_000)]), Value::Bool(true));
    let lock = dir.join(".git/index.lock");
    std::fs::write(&lock, theirs).expect("the holder writes");
    std::fs::rename(&lock, dir.join(".git/index")).expect("the holder publishes");
    wait(&mut h);
    assert_eq!(git_in(&mut h, &dir, &["show", ":t.txt"]), other);
    says_changed(&h, "t.txt");
}

/// The second block has a staged edit covered by an unstaged one.
fn overlapping_hunks(h: &mut Harness, first: &str) -> (PathBuf, BufferId) {
    let dir = demo(h);
    let write = |a, b| std::fs::write(dir.join("t.txt"), twins(a, b)).expect("write");
    write("OLD_A", "OLD_B");
    git_in(h, &dir, &["add", "t.txt"]);
    git_in(h, &dir, &["commit", "-qm", "Add t", "--", "t.txt"]);
    write("OLD_A", "STAGED");
    git_in(h, &dir, &["add", "t.txt"]);
    write(first, "OTHER");
    let (_, b) = status_of(h, &dir);
    h.keys("M-4");
    wait(h);
    (dir, b)
}

#[test]
fn discarding_or_reversing_a_staged_hunk_cannot_change_its_twin() {
    let mut h = harness();
    let (dir, b) = overlapping_hunks(&mut h, "STAGED");
    for (key, question) in [("k", "Discard hunk?"), ("v", "Reverse hunk?")] {
        goto(&mut h, b, "-OLD_B", 0);
        h.keys(key);
        answer(&mut h, question, true);
        wait(&mut h);
        assert_eq!(read(&dir, "t.txt"), twins("STAGED", "OTHER"));
        assert_eq!(
            git_in(&mut h, &dir, &["show", ":t.txt"]),
            twins("OLD_A", "STAGED")
        );
    }
}

#[test]
fn a_marked_discard_checks_unmarked_overlaps_before_the_first_write() {
    let mut h = harness();
    let (dir, b) = overlapping_hunks(&mut h, "FIRST");
    goto(&mut h, b, "+FIRST", 0);
    h.keys(";");
    goto(&mut h, b, "+STAGED", 0);
    h.keys("; k");
    answer(&mut h, "Discard 2 marked sections?", true);
    wait(&mut h);
    assert_eq!(read(&dir, "t.txt"), twins("FIRST", "OTHER"));
    assert_eq!(
        git_in(&mut h, &dir, &["show", ":t.txt"]),
        twins("OLD_A", "STAGED")
    );
    assert!(h.buffer("Messages").contains("Unstaged changes in t.txt overlap"));
}

#[test]
fn discarding_a_staged_hunk_finds_it_below_unstaged_changes() {
    let mut h = harness();
    let dir = demo(&mut h);
    let write = |text: &str| std::fs::write(dir.join("t.txt"), text).expect("a file");
    write(&twins("OLD_A", "OLD_B"));
    git_in(&mut h, &dir, &["add", "t.txt"]);
    git_in(&mut h, &dir, &["commit", "-qm", "Add t", "--", "t.txt"]);
    write(&twins("OLD_A", "NEW"));
    git_in(&mut h, &dir, &["add", "t.txt"]);
    // Unstaged lines move the staged hunk down and leave a copy in its place.
    let copy = "c1\nc2\nc3\nNEW\nc4\nc5\nc6\n";
    let changed = |second: &str| twins("OLD_A", second).replacen("L14\n", &format!("L14\n{copy}"), 1);
    write(&changed("NEW"));
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-4");
    wait(&mut h);
    goto(&mut h, b, "-OLD_B", 0);
    h.keys("k");
    answer(&mut h, "Discard hunk?", true);
    wait(&mut h);
    assert_eq!(git_in(&mut h, &dir, &["show", ":t.txt"]), twins("OLD_A", "OLD_B"));
    assert_eq!(read(&dir, "t.txt"), changed("OLD_B"));
}

/// Delete the first file to release Git. The second appears when Git is blocked.
fn hold_git(h: &mut Harness, word: &str) -> (PathBuf, PathBuf) {
    use ned_platform::test_tools::{GitHook, git_wrapper};
    let script = h.path("hold-git");
    let hold = format!(
        r#"case " $* " in
  *" {word} "*) touch "$0.entered"; while test -f "$0.hold"; do sleep .02; done ;;
esac"#
    );
    let program = git_wrapper(&script, GitHook::Before(&hold));
    let gate = script.with_extension("hold");
    std::fs::write(&gate, "").expect("a gate");
    h.core().services().env.set_program("git", Some(program));
    (gate, script.with_extension("entered"))
}

#[test]
fn staging_the_next_hunk_before_the_diff_is_read_again_stages_its_own_lines() {
    let mut h = harness();
    let dir = demo(&mut h);
    let write = |text: &str| std::fs::write(dir.join("t.txt"), text).expect("a file");
    write(&twins("OLD", "OLD"));
    git_in(&mut h, &dir, &["add", "t.txt"]);
    git_in(&mut h, &dir, &["commit", "-qm", "Add t", "--", "t.txt"]);
    // The first hunk moves the first block to where the second one stood.
    let more = format!("L1\n{}", "more\n".repeat(17));
    let changed = twins("OLD", "NEW").replacen("L1\n", &more, 1);
    write(&changed);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-4");
    wait(&mut h);
    let second = goto(&mut h, b, "+NEW", 0);
    goto(&mut h, b, "+more", 0);
    let (gate, entered) = hold_git(&mut h, "diff");
    h.keys("s");
    h.wait_for(|_| entered.exists(), Duration::from_secs(20))
        .expect("the first hunk is staged, and the diff read again");
    goto_pos(&mut h, second);
    h.keys("s");
    std::fs::remove_file(&gate).expect("git goes on");
    wait(&mut h);
    assert_eq!(
        git_in(&mut h, &dir, &["show", ":t.txt"]),
        changed,
        "{}",
        h.buffer("Messages")
    );
}

fn visit(h: &mut Harness, dir: &Path, name: &str) -> BufferId {
    let path = dir.join(name);
    h.keys("C-x C-f");
    h.type_text(&path.to_string_lossy()).keys("RET");
    wait(h);
    h.update(|cx| cx.editor().buffers.visiting(&path).expect("the file's buffer"))
}

#[test]
fn marked_staged_and_unstaged_hunks_of_a_file_are_discarded_together() {
    let mut h = harness();
    let dir = demo(&mut h);
    let write = |text: &str| std::fs::write(dir.join("t.txt"), text).expect("a file");
    write(&twins("OLD_A", "OLD_B"));
    git_in(&mut h, &dir, &["add", "t.txt"]);
    git_in(&mut h, &dir, &["commit", "-qm", "Add t", "--", "t.txt"]);
    write(&twins("OLD_A", "NEW"));
    git_in(&mut h, &dir, &["add", "t.txt"]);
    write(&twins("OLD_A", "NEW").replacen("L3\n", "L3\nmore\nand more\n", 1));
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-4");
    wait(&mut h);
    goto(&mut h, b, "-OLD_B", 0);
    h.keys(";");
    goto(&mut h, b, "+more", 0);
    h.keys("; k");
    answer(&mut h, "Discard 2 marked sections?", true);
    wait(&mut h);
    assert_eq!(
        read(&dir, "t.txt"),
        twins("OLD_A", "OLD_B"),
        "{}",
        h.buffer("Messages")
    );
    assert_eq!(
        git_in(&mut h, &dir, &["status", "--porcelain", "--", "t.txt"]),
        ""
    );
}

#[test]
fn a_waiting_write_of_the_visited_file_leaves_out_what_was_saved_meanwhile() {
    let mut h = harness();
    let dir = demo(&mut h);
    let path = dir.join("a.txt");
    visit(&mut h, &dir, "a.txt");
    for (command, question) in [("git.file_stage", None), ("git.file_checkout", Some("revision"))] {
        let saved = format!("{}saved meanwhile\n", read(&dir, "a.txt"));
        while_index_is_held(
            &mut h,
            &dir,
            |h| {
                h.keys("M-x").type_text(command).keys("RET");
                if question.is_some() {
                    for prompt in ["Checkout file", "from revision"] {
                        h.wait_for(|h| h.screen().contains(prompt), Duration::from_secs(20))
                            .unwrap_or_else(|_| panic!("{prompt}:\n{}", h.screen()));
                        h.keys("RET");
                    }
                    h.wait_for(|h| h.screen().contains("(y or n)"), Duration::from_secs(20))
                        .expect("the question");
                    h.keys("y");
                }
            },
            |_| std::fs::write(&path, &saved).expect("another program saves"),
        );
        assert_eq!(read(&dir, "a.txt"), saved, "{command}");
        assert_eq!(staged(&mut h, &dir), "b.py\n", "{command}");
        says_changed(&h, "a.txt");
    }
}

#[test]
fn a_gutter_revert_keeps_the_file_when_its_index_entry_changed() {
    let mut h = harness();
    let dir = demo(&mut h);
    let b = visit(&mut h, &dir, "a.txt");
    goto(&mut h, b, "line 3 changed", 0);
    let saved = read(&dir, "a.txt");
    h.keys("M-x").type_text("git.hunk_revert").keys("RET");
    h.wait_for(
        |h| h.screen().contains("Revert current hunk"),
        Duration::from_secs(20),
    )
    .expect("the question");
    git_in(&mut h, &dir, &["add", "a.txt"]);
    h.keys("y");
    wait(&mut h);
    assert_eq!(read(&dir, "a.txt"), saved);
    assert_eq!(git_in(&mut h, &dir, &["show", ":a.txt"]), saved);
    assert!(
        h.buffer("Messages")
            .contains("The index changed meanwhile; try again")
    );
}

#[test]
fn a_waiting_hunk_stage_keeps_what_another_program_staged_meanwhile() {
    let mut h = harness();
    let dir = demo(&mut h);
    let b = visit(&mut h, &dir, "a.txt");
    goto(&mut h, b, "line 3 changed", 0);
    let other = git_in(&mut h, &dir, &["rev-parse", "HEAD:b.py"]);
    let index = dir.join(".git/index");
    let kept = dir.join(".git/kept");
    std::fs::copy(&index, &kept).expect("a copy of the index");
    git_in(
        &mut h,
        &dir,
        &[
            "update-index",
            "--cacheinfo",
            &format!("100644,{},a.txt", other.trim()),
        ],
    );
    let theirs = std::fs::read(&index).expect("the other index");
    std::fs::rename(&kept, &index).expect("the index of before");
    wait(&mut h);
    git(&mut h, "lock", vec![Value::from(dir.to_string_lossy().as_ref())]);
    h.keys("M-x").type_text("git.hunk_stage").keys("RET");
    assert_eq!(
        git(&mut h, "busy", vec![Value::Int(10_000)]),
        Value::Bool(true),
        "{}",
        h.screen()
    );
    std::fs::write(dir.join(".git/index.lock"), theirs).expect("the holder writes");
    std::fs::rename(dir.join(".git/index.lock"), &index).expect("the holder publishes");
    wait(&mut h);
    assert_eq!(git_in(&mut h, &dir, &["rev-parse", ":a.txt"]), other);
    assert!(
        h.buffer("Messages")
            .contains("The index changed meanwhile; try again")
    );
}

#[test]
fn restoring_a_file_keeps_what_was_typed_while_git_ran() {
    let mut h = harness();
    let dir = demo(&mut h);
    let path = dir.join("a.txt");
    visit(&mut h, &dir, "a.txt");
    let typed = |h: &mut Harness, text: &str| {
        h.update(|cx| {
            let b = cx.editor().buffers.visiting(&path).expect("the file's buffer");
            let mut tx = cx.edit(b).expect("an edit");
            tx.insert(0, text).expect("inserted");
        });
    };
    let (gate, entered) = hold_git(&mut h, "restore");
    h.keys("M-x").type_text("git.file_restore").keys("RET");
    answer(&mut h, "Restore a.txt?", true);
    h.wait_for(|_| entered.exists(), Duration::from_secs(20))
        .expect("git runs");
    typed(&mut h, "typed meanwhile\n");
    std::fs::remove_file(&gate).expect("git goes on");
    wait(&mut h);
    assert_eq!(
        git_in(&mut h, &dir, &["diff", "--name-only"]),
        "b.py\n",
        "git restored it"
    );
    let kept = h.buffer("a.txt");
    assert!(kept.starts_with("typed meanwhile\n"), "{kept}");
    let messages = h.buffer("Messages");
    assert!(
        messages.contains("a.txt was edited while git restored it"),
        "{messages}"
    );
}

#[test]
fn intent_to_add_files_are_left_alone_by_discards_and_unstaged_by_u() {
    let mut h = harness();
    let dir = demo(&mut h);
    std::fs::write(dir.join("ita.txt"), "never staged\n").expect("a new file");
    git_in(&mut h, &dir, &["add", "-N", "ita.txt"]);
    let (_, b) = status_of(&mut h, &dir);
    h.keys("M-2");
    wait(&mut h);
    goto(&mut h, b, "modified   ita.txt", 0);
    h.keys("k");
    wait(&mut h);
    assert_eq!(read(&dir, "ita.txt"), "never staged\n", "k leaves it alone");
    assert!(
        h.buffer("Messages")
            .contains("Left ita.txt alone (intent to add)"),
        "{}",
        h.buffer("Messages")
    );
    goto(&mut h, b, "Unstaged changes (3)", 0);
    h.keys("k");
    answer(&mut h, "Discard unstaged changes in 2 files?", true);
    wait(&mut h);
    assert_eq!(read(&dir, "ita.txt"), "never staged\n", "the list's k too");
    assert_eq!(git_in(&mut h, &dir, &["diff", "--name-only"]), "ita.txt\n");
    goto(&mut h, b, "modified   ita.txt", 0);
    h.keys("u");
    wait(&mut h);
    let status = git_in(&mut h, &dir, &["status", "--porcelain"]);
    assert!(status.contains("?? ita.txt"), "u takes the intent away: {status}");
}

#[test]
fn an_unstage_right_after_a_stage_waits_for_the_stages_wip_snapshot() {
    let mut h = harness();
    let dir = demo(&mut h);
    let (repo, b) = status_of(&mut h, &dir);
    set_option_to(&mut h, "git.wip_mode", Value::Bool(true));
    // Block the snapshot's first read so unstage starts after the index write but before the snapshot ends.
    let hold = r#"case " $* " in
  *" symbolic-ref --quiet HEAD "*)
    if test -f "$0.hold"; then touch "$0.entered"; while test -f "$0.hold"; do sleep .02; done; fi ;;
esac"#;
    let script = h.path("hold-wip");
    let program =
        ned_platform::test_tools::git_wrapper(&script, ned_platform::test_tools::GitHook::Before(hold));
    let gate = script.with_extension("hold");
    std::fs::write(&gate, "").expect("hold the snapshot");
    h.core().services().env.set_program("git", Some(program));
    goto(&mut h, b, "new.txt", 0);
    h.keys("M-x").type_text("git.stage_all_untracked").keys("RET");
    answer(&mut h, "Stage all changes?", true);
    h.wait_for(
        |_| script.with_extension("entered").exists(),
        Duration::from_secs(20),
    )
    .expect("the stage's snapshot starts");
    assert!(staged(&mut h, &dir).contains("new.txt"), "the stage wrote");
    repo.refresh(ned_git::Scopes::STATUS_BUFFER);
    drop(h.wait_for(
        |_| {
            let shown = repo.snapshot();
            shown.unstaged.is_empty() && shown.status.untracked().next().is_none()
        },
        Duration::from_secs(10),
    ));
    h.keys("M-x").type_text("git.unstage_all").keys("RET");
    // Only a snapshot with unstaged changes prompts here.
    if h.wait_for(
        |h| h.screen().contains("Unstage all changes? (y or n)"),
        Duration::from_secs(2),
    )
    .is_ok()
    {
        h.keys("y");
    }
    std::fs::remove_file(&gate).expect("release the snapshot");
    h.wait_for(
        |h| {
            h.core()
                .live_tasks()
                .iter()
                .all(|(task, _)| &**task != "git-apply")
        },
        Duration::from_secs(20),
    )
    .expect("both commands and their snapshots finish");
    wait(&mut h);
    assert_eq!(staged(&mut h, &dir), "", "the unstage wrote");
    let snapshots = git_in(
        &mut h,
        &dir,
        &[
            "log",
            "--format=%s",
            "refs/wip/index/refs/heads/main",
            "--",
            "new.txt",
        ],
    );
    assert!(
        snapshots.contains("autosave tracked files after git.stage_all_untracked"),
        "the stage's snapshot has new.txt: {snapshots}"
    );
}

fn visit_staged(h: &mut Harness, dir: &Path) -> (BufferId, PathBuf) {
    let (_, b) = status_of(h, dir);
    h.keys("M-4");
    wait(h);
    goto(h, b, "+    return 10", 0);
    h.keys("RET");
    wait(h);
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected_window(ed).expect("a window");
        let blob = ed.views.get(view).expect("the window").buffer;
        (blob, ed.buffers.get(blob).expect("the blob").dir.clone())
    })
}

#[test]
fn each_repository_has_its_own_blob_buffers() {
    let mut h = harness();
    let (one, two) = (demo(&mut h), demo(&mut h));
    let (first, first_dir) = visit_staged(&mut h, &one);
    let staged = "def f():\n    return 10\n";
    std::fs::write(two.join("b.py"), staged).expect("the second b.py");
    git_in(&mut h, &two, &["add", "b.py"]);
    let (second, second_dir) = visit_staged(&mut h, &two);
    assert_ne!(first, second, "a buffer of each repository's index");
    assert_eq!(
        (first_dir, second_dir),
        (one.clone(), two),
        "each blob in its repository"
    );
    assert_eq!(
        text(&h, first),
        git_in(&mut h, &one, &["show", ":b.py"]),
        "the first index's b.py"
    );
    assert_eq!(text(&h, second), staged, "the second index's b.py");
    assert_eq!(
        visit_staged(&mut h, &one).0,
        first,
        "the first repository's buffer again"
    );
}

mod conflict_keep {
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

    use futures_util::future::BoxFuture;
    use ned_base::CancelToken;
    use ned_platform::fs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs};
    use tokio::sync::Notify;

    use super::*;

    /// Reading `a.txt` sets `ready`. Tests can set it earlier and skip selected checks.
    #[derive(Default)]
    struct SaveCheck {
        armed: AtomicBool,
        ready: AtomicBool,
        skip: AtomicIsize,
        entered: AtomicBool,
        release: Notify,
        /// Holds the save once the file is written, instead of a `stat`.
        written: AtomicBool,
        hold_remove: AtomicBool,
        hold_stats: AtomicBool,
        unreadable: AtomicBool,
        short_reply: AtomicBool,
    }

    struct HeldSaveCheck {
        inner: Arc<dyn Vfs>,
        gate: Arc<SaveCheck>,
    }

    impl HeldSaveCheck {
        fn hold<'a, T: Send + 'a>(&'a self, flag: &AtomicBool, work: BoxFuture<'a, T>) -> BoxFuture<'a, T> {
            if !flag.swap(false, Ordering::SeqCst) {
                return work;
            }
            self.gate.entered.store(true, Ordering::SeqCst);
            Box::pin(async move {
                self.gate.release.notified().await;
                work.await
            })
        }

        fn watched(&self, path: &Path) -> bool {
            self.gate.armed.load(Ordering::SeqCst) && path.ends_with("a.txt")
        }
    }

    impl Vfs for HeldSaveCheck {
        fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            if self.watched(path) {
                self.gate.ready.store(true, Ordering::SeqCst);
            }
            self.inner.read(path)
        }

        fn read_at(&self, path: &Path, offset: u64, len: u64) -> BoxFuture<'_, io::Result<Bytes>> {
            if self.watched(path) {
                self.gate.ready.store(true, Ordering::SeqCst);
            }
            self.inner.read_at(path, offset, len)
        }

        fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            if self.gate.unreadable.load(Ordering::SeqCst) && path.ends_with("a.txt") {
                return Box::pin(async { Err(io::ErrorKind::PermissionDenied.into()) });
            }
            let stat = self.inner.stat(path);
            if !self.watched(path)
                || self.gate.written.load(Ordering::SeqCst)
                || !self.gate.ready.load(Ordering::SeqCst)
                || self.gate.skip.fetch_sub(1, Ordering::SeqCst) > 0
                || self.gate.entered.swap(true, Ordering::SeqCst)
            {
                return stat;
            }
            Box::pin(async move {
                self.gate.release.notified().await;
                stat.await
            })
        }

        fn lstat_many_checked(
            &self,
            mut paths: Vec<PathBuf>,
        ) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
            if self.gate.short_reply.load(Ordering::SeqCst) {
                paths.pop();
            }
            if self.gate.unreadable.load(Ordering::SeqCst) {
                return Box::pin(async move {
                    let mut stats = Vec::new();
                    for path in paths {
                        stats.push(self.stat(&path).await);
                    }
                    Ok(stats)
                });
            }
            self.hold(&self.gate.hold_stats, self.inner.lstat_many_checked(paths))
        }

        fn remove(&self, path: &Path, opts: ned_platform::fs::RemoveOpts) -> BoxFuture<'_, io::Result<()>> {
            self.hold(&self.gate.hold_remove, self.inner.remove(path, opts))
        }

        fn remove_file(&self, path: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.hold(&self.gate.hold_remove, self.inner.remove_file(path))
        }

        fn canonicalize(&self, path: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
            self.inner.canonicalize(path)
        }

        fn writable(&self, path: &Path) -> BoxFuture<'_, io::Result<bool>> {
            self.inner.writable(path)
        }

        fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.inner.list_dir(path)
        }

        fn create_dir_all(&self, path: &Path) -> BoxFuture<'_, io::Result<()>> {
            self.inner.create_dir_all(path)
        }

        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            let saved = self.inner.save(p, data, request);
            if !self.watched(p) || !self.gate.written.load(Ordering::SeqCst) {
                return saved;
            }
            Box::pin(async move {
                let saved = saved.await;
                self.gate.entered.store(true, Ordering::SeqCst);
                self.gate.release.notified().await;
                saved
            })
        }
    }

    fn with_gate(gate: &Arc<SaveCheck>) -> Harness {
        let mut services = ext::services("git");
        let held = Arc::clone(gate);
        services.vfs = Some(Arc::new(move |inner| {
            Arc::new(HeldSaveCheck {
                inner,
                gate: Arc::clone(&held),
            })
        }));
        Harness::new(HarnessOpts {
            services,
            ..HarnessOpts::default()
        })
        .expect("a harness")
    }

    pub(super) fn unstage_during_index_change() {
        for edited in [false, true] {
            let gate = Arc::new(SaveCheck::default());
            let mut h = with_gate(&gate);
            let dir = ned_platform::path::canonical(h.fixture().dir()).expect("fixture");
            git_in(&mut h, &dir, &["init", "-q", "-b", "main"]);
            std::fs::write(dir.join("a"), "index\n").expect("file");
            git_in(&mut h, &dir, &["add", "a"]);
            if edited {
                std::fs::write(dir.join("a"), "edited\n").expect("edit");
            }
            std::fs::write(dir.join("other"), "replacement\n").expect("untracked file");
            let other = git_in(&mut h, &dir, &["hash-object", "-w", "other"]);
            let _ = status_of(&mut h, &dir);
            h.keys("U");
            h.wait_for(
                |h| h.screen().contains("Unstage all changes?"),
                Duration::from_secs(20),
            )
            .expect("the question");
            gate.hold_stats.store(true, Ordering::SeqCst);
            h.keys("y");
            h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(20))
                .expect("the write checks the work tree");
            git_in(
                &mut h,
                &dir,
                &[
                    "update-index",
                    "--cacheinfo",
                    &format!("100644,{},a", other.trim()),
                ],
            );
            gate.release.notify_one();
            wait(&mut h);
            assert_eq!(git_in(&mut h, &dir, &["rev-parse", ":a"]), other);
        }
    }

    #[test]
    fn quitting_during_the_only_unlink_stops_a_marked_restore() {
        let gate = Arc::new(SaveCheck::default());
        let mut h = with_gate(&gate);
        let dir = demo(&mut h);
        let before = read(&dir, "a.txt");
        let (_, b) = status_of(&mut h, &dir);
        h.keys("M-2");
        wait(&mut h);
        goto(&mut h, b, "new.txt", 0);
        h.keys(";");
        goto(&mut h, b, "modified   a.txt", 0);
        gate.hold_remove.store(true, Ordering::SeqCst);
        h.keys("; k");
        answer(&mut h, "Discard 2 marked sections?", true);
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(20))
            .expect("the sole unlink");
        h.keys("C-g");
        gate.release.notify_one();
        wait(&mut h);
        assert!(!dir.join("new.txt").exists());
        assert_eq!(read(&dir, "a.txt"), before);
        assert!(h.buffer("Messages").contains("deleted new.txt"));
    }

    #[test]
    fn quitting_during_an_unlink_keeps_the_remaining_untracked_files() {
        let gate = Arc::new(SaveCheck::default());
        let mut h = with_gate(&gate);
        let dir = demo(&mut h);
        let (_, b) = status_of(&mut h, &dir);
        goto(&mut h, b, "tmpdir/", 0);
        gate.hold_remove.store(true, Ordering::SeqCst);
        h.keys("k");
        answer(&mut h, "Delete 2 files?", true);
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(20))
            .expect("the first unlink");
        h.keys("C-g");
        gate.release.notify_one();
        wait(&mut h);
        assert!(!dir.join("tmpdir/one").exists());
        assert!(dir.join("tmpdir/two").exists());
        assert!(h.buffer("Messages").contains("deleted tmpdir/one"));
    }

    #[test]
    fn each_unlink_checks_its_own_file_and_reports_earlier_work() {
        let gate = Arc::new(SaveCheck::default());
        let mut h = with_gate(&gate);
        let dir = demo(&mut h);
        for name in ["one.txt", "two.txt"] {
            std::fs::write(dir.join(name), "new\n").expect("new file");
        }
        git_in(&mut h, &dir, &["add", "one.txt", "two.txt"]);
        let (_, b) = status_of(&mut h, &dir);
        h.keys("M-2");
        wait(&mut h);
        goto(&mut h, b, "new file   one.txt", 0);
        h.keys(";");
        goto(&mut h, b, "new file   two.txt", 0);
        gate.hold_remove.store(true, Ordering::SeqCst);
        h.keys("; k");
        answer(&mut h, "Discard 2 marked sections?", true);
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(20))
            .expect("the first unlink");
        std::fs::write(dir.join("two.txt"), "saved meanwhile\n").expect("another save");
        gate.release.notify_one();
        wait(&mut h);
        assert!(!dir.join("one.txt").exists());
        assert_eq!(read(&dir, "two.txt"), "saved meanwhile\n");
        assert_eq!(staged(&mut h, &dir), "b.py\n");
        let messages = h.buffer("Messages");
        assert!(messages.contains("unstaged one.txt, two.txt"), "{messages}");
        assert!(messages.contains("deleted one.txt"), "{messages}");
        says_changed(&h, "two.txt");
    }

    #[test]
    fn a_short_metadata_reply_stops_the_whole_stage() {
        let gate = Arc::new(SaveCheck::default());
        let mut h = with_gate(&gate);
        let dir = demo(&mut h);
        let (_, b) = status_of(&mut h, &dir);
        h.keys("M-2");
        wait(&mut h);
        goto(&mut h, b, "modified   a.txt", 0);
        gate.short_reply.store(true, Ordering::SeqCst);
        h.keys("s");
        wait(&mut h);
        assert_eq!(staged(&mut h, &dir), "b.py\n");
        assert!(h.buffer("Messages").contains("Could not check every file"));
    }

    #[test]
    fn a_failed_lookup_cannot_confirm_a_missing_file() {
        let gate = Arc::new(SaveCheck::default());
        let mut h = with_gate(&gate);
        let dir = demo(&mut h);
        std::fs::remove_file(dir.join("a.txt")).expect("remove");
        let (_, b) = status_of(&mut h, &dir);
        h.keys("M-2");
        wait(&mut h);
        goto(&mut h, b, "deleted    a.txt", 0);
        while_index_is_held(
            &mut h,
            &dir,
            |h| {
                h.keys("s");
            },
            |_| {
                std::fs::write(dir.join("a.txt"), "new version\n").expect("write");
                gate.unreadable.store(true, Ordering::SeqCst);
            },
        );
        assert_eq!(staged(&mut h, &dir), "b.py\n");
        assert!(h.buffer("Messages").contains("Cannot look at a.txt"));
    }

    fn conflicted(gate: &Arc<SaveCheck>, lines: &[u32]) -> (Harness, PathBuf, BufferId) {
        let mut h = with_gate(gate);
        let dir = fixture(&mut h, "linear");
        let change = |h: &mut Harness, branch: &str| {
            let text: String = (1..=40)
                .map(|n| {
                    if lines.contains(&n) {
                        format!("line {n} on {branch}\n")
                    } else {
                        format!("line {n}\n")
                    }
                })
                .collect();
            std::fs::write(dir.join("a.txt"), text).expect("write a.txt");
            git_in(h, &dir, &["commit", "-q", "-a", "-m", branch]);
        };
        git_in(&mut h, &dir, &["checkout", "-q", "-b", "topic"]);
        change(&mut h, "topic");
        git_in(&mut h, &dir, &["checkout", "-q", "main"]);
        change(&mut h, "main");
        let mut merge = vec![Value::from(dir.to_string_lossy().as_ref())];
        merge.extend(["merge", "topic"].map(Value::from));
        let Value::Map(merged) = git(&mut h, "git", merge) else {
            panic!("a result table");
        };
        assert_eq!(
            merged.get("code"),
            Some(&Value::Int(1)),
            "the merge stops: {merged:?}"
        );
        let (_, b) = status_of(&mut h, &dir);
        let last = lines.last().expect("a conflict");
        for _ in 0..3 {
            let shown = text(&h, b);
            if shown.contains(&format!("line {last} on topic")) {
                break;
            }
            let at = shown.find("a.txt").expect("a.txt in the status");
            goto_pos(&mut h, shown[..at].rfind('\n').map_or(0, |nl| nl + 1));
            h.keys("TAB");
            wait(&mut h);
            h.settle();
        }
        goto_conflict(&mut h, b, *last);
        (h, dir, b)
    }

    fn goto_conflict(h: &mut Harness, b: BufferId, line: u32) {
        let shown = text(h, b);
        let at = shown
            .find(&format!("line {line} on topic"))
            .unwrap_or_else(|| panic!("the conflict shows:\n{shown}"));
        goto_pos(h, shown[..at].rfind('\n').map_or(0, |nl| nl + 1));
    }

    /// Interrupt the save after the command has gone into the background.
    fn stop_keep(h: &mut Harness, gate: &SaveCheck) {
        h.keys("M-x git.conflict_keep_lower RET");
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(10))
            .expect("the command checks the file");
        h.advance(Duration::from_millis(250));
        h.interrupt();
        h.advance(Duration::ZERO);
        gate.release.notify_one();
        h.settle();
        wait(h);
    }

    fn visiting(h: &Harness, dir: &Path) -> Option<BufferId> {
        let path = dir.join("a.txt");
        h.core()
            .read(|r| r.editor().buffers.visiting(&path))
            .expect("free")
    }

    fn visit(h: &mut Harness, dir: &Path) -> BufferId {
        let path = dir.join("a.txt");
        h.run("visit", move |core| async move {
            ned_core::files::visit::find_noselect(&core, &path, &CancelToken::never()).await
        })
        .expect("the visit ends")
        .expect("a.txt opens")
    }

    #[test]
    fn a_stopped_conflict_keep_leaves_nothing_for_the_next_one_to_save() {
        let gate = Arc::new(SaveCheck::default());
        let (mut h, dir, b) = conflicted(&gate, &[10, 30]);
        let before = read(&dir, "a.txt");
        gate.armed.store(true, Ordering::SeqCst);
        stop_keep(&mut h, &gate);
        assert_eq!(read(&dir, "a.txt"), before, "the stopped save writes nothing");
        assert_eq!(visiting(&h, &dir), None, "nor keeps its resolution in a buffer");
        goto_conflict(&mut h, b, 10);
        h.keys("M-x git.conflict_keep_lower RET");
        h.settle();
        wait(&mut h);
        let after = read(&dir, "a.txt");
        assert!(
            after.contains("line 10 on topic\n") && !after.contains("line 10 on main"),
            "the next keep saves its own choice:\n{after}"
        );
        assert_eq!(
            after.matches("<<<<<<<").count(),
            1,
            "the stopped one stays a conflict:\n{after}"
        );
    }

    #[test]
    fn a_stopped_conflict_keep_takes_its_resolution_back_from_an_open_buffer() {
        let gate = Arc::new(SaveCheck::default());
        let (mut h, dir, _) = conflicted(&gate, &[30]);
        let open = visit(&mut h, &dir);
        let before = text(&h, open);
        assert!(before.contains("<<<<<<<"), "{before}");
        // The visit looks at the path and checks the open buffer's file, then the save checks it.
        gate.ready.store(true, Ordering::SeqCst);
        gate.skip.store(2, Ordering::SeqCst);
        gate.armed.store(true, Ordering::SeqCst);
        stop_keep(&mut h, &gate);
        assert_eq!(text(&h, open), before, "the buffer holds the conflict again");
        let modified = h
            .core()
            .read(|r| r.editor().buffers.get(open).map(|b| b.modified()))
            .expect("free");
        assert_eq!(modified, Some(false), "and is unmodified, as before");
        assert_eq!(read(&dir, "a.txt"), before, "the stopped save writes nothing");
    }

    fn open_through_link(h: &mut Harness, dir: &Path) -> Option<BufferId> {
        let link = h.path("link");
        ned_platform::test_tools::symlink_or_skip(dir, &link).then(|| visit(h, &link))
    }

    /// Run `meanwhile` after the conflict resolution reaches disk but before the save returns.
    fn keep_and_meanwhile(meanwhile: impl FnOnce(&mut ned_core::Cx<'_>, BufferId)) -> (Harness, BufferId) {
        let gate = Arc::new(SaveCheck::default());
        let (mut h, dir, _) = conflicted(&gate, &[30]);
        gate.written.store(true, Ordering::SeqCst);
        gate.armed.store(true, Ordering::SeqCst);
        h.keys("M-x git.conflict_keep_lower RET");
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(10))
            .expect("the save writes the file");
        let opened = visiting(&h, &dir).expect("the command's buffer");
        h.update(|cx| meanwhile(cx, opened));
        gate.armed.store(false, Ordering::SeqCst);
        gate.release.notify_one();
        h.settle();
        wait(&mut h);
        let saved = read(&dir, "a.txt");
        assert!(
            saved.contains("line 30 on topic\n") && !saved.contains("<<<<<<<"),
            "{saved}"
        );
        (h, opened)
    }

    fn is_open(h: &Harness, b: BufferId) -> bool {
        h.core()
            .read(|r| r.editor().buffers.get(b).is_some())
            .expect("free")
    }

    #[test]
    fn a_conflict_keep_closes_only_the_buffer_nobody_used_meanwhile() {
        let (h, opened) = keep_and_meanwhile(|_, _| {});
        assert!(!is_open(&h, opened), "the command's own buffer goes");
        let (h, edited) = keep_and_meanwhile(|cx, b| {
            cx.edit(b)
                .expect("writable")
                .insert(0, "mine\n")
                .expect("inserted");
        });
        assert!(is_open(&h, edited), "an edit made during the save stays");
        assert!(text(&h, edited).starts_with("mine\n"));
        let (h, shown) = keep_and_meanwhile(|cx, b| {
            let ed = cx.editor();
            let view = selected_window(ed).expect("a window");
            ed.show_buffer(view, b);
        });
        assert!(is_open(&h, shown), "a buffer shown meanwhile stays");
    }

    #[test]
    fn a_conflict_keep_cannot_save_another_edit_made_during_the_check() {
        let gate = Arc::new(SaveCheck::default());
        let (mut h, dir, _) = conflicted(&gate, &[30]);
        let before = read(&dir, "a.txt");
        let linked = open_through_link(&mut h, &dir);
        let open = linked.unwrap_or_else(|| visit(&mut h, &dir));
        // Let the visit check the path and refresh the buffer. A link also needs a
        // target check and a stat of both names before the save.
        gate.ready.store(true, Ordering::SeqCst);
        gate.skip
            .store(if linked.is_some() { 5 } else { 2 }, Ordering::SeqCst);
        gate.armed.store(true, Ordering::SeqCst);
        h.keys("M-x git.conflict_keep_lower RET");
        h.wait_for(|_| gate.entered.load(Ordering::SeqCst), Duration::from_secs(10))
            .expect("the save checks the file");
        assert!(!text(&h, open).contains("<<<<<<<"));
        h.update(|cx| {
            cx.edit(open)
                .expect("editable")
                .insert(0, "mine\n")
                .expect("insert")
        });
        gate.armed.store(false, Ordering::SeqCst);
        gate.release.notify_one();
        h.settle();
        wait(&mut h);
        assert_eq!(read(&dir, "a.txt"), before);
        assert!(text(&h, open).starts_with("mine\n"));
        h.keys("M-x git.conflict_keep_lower RET");
        h.settle();
        wait(&mut h);
        assert!(is_open(&h, open), "the retry reused the user's buffer");
        assert!(text(&h, open).starts_with("mine\n"));
        assert_eq!(read(&dir, "a.txt"), before);
    }
}

#[test]
fn a_quit_while_the_index_side_stages_keeps_the_edit() {
    use ned_platform::test_tools::{GitHook, git_wrapper};

    let mut h = harness();
    // No gutter: only the comparison reads blobs.
    set_option_to(&mut h, "git.gutter", Value::Bool(false));
    let dir = demo(&mut h);
    h.keys("C-x C-f")
        .type_text(&dir.join("a.txt").to_string_lossy())
        .keys("RET");
    wait(&mut h);
    h.keys("M-x").type_text("git.compare_stage").keys("RET");
    h.wait_for(
        |h| h.screen().contains("Stage file") && h.screen().contains("a.txt"),
        Duration::from_secs(20),
    )
    .expect("the file prompt");
    h.keys("RET");
    let index_side = |h: &Harness| {
        h.core()
            .read(|r| r.editor().buffers.by_name("a.txt @ index"))
            .expect("free")
    };
    h.wait_for(|h| index_side(h).is_some(), Duration::from_secs(20))
        .expect("the index side");
    let index = h.update(|cx| {
        cx.editor()
            .buffers
            .by_name("a.txt @ index")
            .expect("the index side")
    });
    let edit = |h: &mut Harness, line: &str| {
        h.update(|cx| {
            cx.edit(index).expect("editable").insert(0, line).expect("insert");
        });
    };
    let staged = |h: &mut Harness, line: &str| git_in(h, &dir, &["show", ":a.txt"]).contains(line);
    edit(&mut h, "# one\n");
    for _ in 0..200 {
        if staged(&mut h, "# one") {
            break;
        }
        drop(h.wait_for(|_| false, Duration::from_millis(50)));
    }
    assert!(staged(&mut h, "# one"), "the first edit is staged");
    // Once the blob reader retires, reading the staged blob starts a new `cat-file` that waits.
    h.advance(Duration::from_secs(3));
    drop(h.wait_for(|_| false, Duration::from_millis(2500)));
    let script = h.fixture().dir().join("hold-cat-file");
    let hold = r#"case " $* " in
  *" cat-file "*) touch "$0.entered"; while test -f "$0.hold"; do sleep .02; done ;;
esac"#;
    let program = git_wrapper(&script, GitHook::Before(hold));
    let gate = script.with_extension("hold");
    std::fs::write(&gate, "").expect("hold cat-file");
    h.core().services().env.set_program("git", Some(program));
    edit(&mut h, "# two\n");
    let mut reached = false;
    for _ in 0..400 {
        reached = script.with_extension("entered").exists() || staged(&mut h, "# two");
        if reached {
            break;
        }
        drop(h.wait_for(|_| false, Duration::from_millis(50)));
    }
    assert!(reached, "the second edit stages");
    // A quit meant for something else.
    h.keys("C-g");
    std::fs::remove_file(&gate).expect("release cat-file");
    wait(&mut h);
    for _ in 0..200 {
        if staged(&mut h, "# two") {
            break;
        }
        drop(h.wait_for(|_| false, Duration::from_millis(50)));
    }
    h.keys("M-x").type_text("compare.end").keys("RET");
    wait(&mut h);
    assert!(
        staged(&mut h, "# two\n# one\n"),
        "the edit reached the index: {}",
        git_in(&mut h, &dir, &["show", ":a.txt"])
    );
}
