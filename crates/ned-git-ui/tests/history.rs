// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "a test stops at its first broken expectation and edits the fixture's files"
)]

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::{BufferId, Pos};
use ned_core::list::target::selected_window;
use ned_core::value::Value;
use ned_git::RepoHandle;
use ned_platform::test_tools::{GitHook, git_wrapper};
use ned_text::Selection;
use support::repo::{fixture, status_of, wait};
use support::{git_in, text};

fn harness() -> Harness {
    history_harness(HarnessOpts::default())
}

fn wide_harness() -> Harness {
    history_harness(HarnessOpts {
        cols: 160,
        rows: 40,
        ..HarnessOpts::default()
    })
}

fn history_harness(opts: HarnessOpts) -> Harness {
    Harness::new(HarnessOpts {
        services: ext::services("git"),
        ..opts
    })
    .expect("a harness")
}

fn changed_file(h: &mut Harness, old: &str, new: &str) -> PathBuf {
    let dir = ned_platform::path::canonical(h.fixture().dir()).expect("the fixture exists");
    git_in(h, &dir, &["init", "-q", "-b", "main"]);
    let file = dir.join("a.txt");
    std::fs::write(&file, old).expect("written");
    git_in(h, &dir, &["add", "--", "a.txt"]);
    git_in(h, &dir, &["commit", "-q", "-m", "Add a file"]);
    std::fs::write(file, new).expect("changed");
    dir
}

const LIMIT: Duration = Duration::from_secs(20);

fn hold_git(h: &mut Harness, name: &str, hook: GitHook<'_>) -> PathBuf {
    let script = h.path(name);
    let program = git_wrapper(&script, hook);
    h.core().services().env.set_program("git", Some(program));
    script
}

fn wait_text(h: &mut Harness, b: BufferId, what: &str, ok: impl Fn(&str) -> bool) -> String {
    wait(h);
    let held = h.wait_settled(|h| ok(&text(h, b)), LIMIT);
    wait(h);
    let now = text(h, b);
    assert!(held, "{what}: the buffer reads\n{now}");
    now
}

fn put_point(h: &mut Harness, at: Pos) {
    h.update(|cx| {
        let ed = cx.editor();
        let view = selected_window(ed).expect("a window");
        let v = ed.views.get_mut(view).expect("the window");
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
    });
}

fn line_start(text: &str, line: &str) -> Pos {
    let all = format!("\n{text}");
    all.find(&format!("\n{line}\n"))
        .unwrap_or_else(|| panic!("no line {line:?} in\n{text}"))
}

fn selected_buffer(h: &Harness) -> BufferId {
    h.core()
        .read(|r| {
            let ed = r.editor();
            ed.views
                .get(selected_window(ed).expect("a window"))
                .expect("the window")
                .buffer
        })
        .expect("free")
}

fn command(h: &mut Harness, name: &str) {
    h.keys("M-x").type_text(name).keys("RET");
}

fn name(h: &Harness, b: BufferId) -> String {
    h.core()
        .read(|r| r.editor().buffers.get(b).expect("the buffer").name().to_string())
        .expect("free")
}

mod revision {
    use ned_core::list::index::Visit;
    use ned_git_ui::revision::{self, Rev};

    use super::*;

    fn open(h: &mut Harness, repo: &RepoHandle, rev: &str) -> BufferId {
        let rev = Rev {
            rev: rev.into(),
            files: std::sync::Arc::from([]),
        };
        h.update(|cx| revision::open_revision(cx, repo, rev, Visit::Other))
            .expect("the revision opens")
    }

    #[test]
    fn head_keeps_its_headers_and_patch_together_until_the_new_patch_succeeds() {
        let mut h = harness();
        let dir = fixture(&mut h, "demo");
        let (repo, _) = status_of(&mut h, &dir);
        let b = open(&mut h, &repo, "HEAD");
        let shown = wait_text(&mut h, b, "HEAD's headers on the first show", |t| {
            t.contains("CommitDate:") && t.contains("1 file changed") && t.contains("+fn helper() {}")
        });
        let old = git_in(&mut h, &dir, &["rev-parse", "HEAD"]);
        assert!(shown.contains(old.trim()), "{shown}");

        let fail = r#"case " $* " in
  *" show "*--format=*)
    printf '%s\n' "$*" > .git/failed-show
    echo 'cannot read patch' >&2
    exit 2 ;;
esac"#;
        hold_git(&mut h, "fail-show", GitHook::Before(fail));
        ext::git::fixture_step(&h, &dir, &["commit", "-q", "-m", "Return ten"])
            .expect("commit the staged change to b.py");
        let new = git_in(&mut h, &dir, &["rev-parse", "HEAD"]);
        repo.refresh(ned_git::Scopes::HEAD);
        let failed = dir.join(".git/failed-show");
        h.wait_for(|_| failed.exists(), LIMIT)
            .expect("the replacement patch failed");
        wait(&mut h);
        let held = text(&h, b);
        assert!(
            held.contains(old.trim()) && held.contains("+fn helper() {}"),
            "{held}"
        );
        assert!(!held.contains(new.trim()), "{held}");
        let pinned = h
            .core()
            .read(|r| revision::shown_rev(r.editor(), b))
            .expect("free")
            .expect("revision");
        assert_eq!(&*pinned.rev, old.trim());
        assert!(std::fs::read_to_string(failed).unwrap().contains(new.trim()));

        put_point(&mut h, line_start(&held, "+fn helper() {}"));
        command(&mut h, "git.visit_other");
        let blob = format!("src/lib.rs @ {}", &old[..7]);
        assert!(
            h.wait_settled(|h| name(h, selected_buffer(h)) == blob, LIMIT),
            "{}",
            h.screen()
        );

        h.core().services().env.set_program("git", None);
        repo.refresh(ned_git::Scopes::HEAD);
        let shown = wait_text(&mut h, b, "the new HEAD's headers and patch", |t| {
            t.contains(new.trim()) && t.contains("\nReturn ten\n") && t.contains("+    return 10")
        });
        assert!(shown.contains("CommitDate:"), "{shown}");
        assert!(
            !shown.contains(old.trim()) && !shown.contains("+fn helper() {}"),
            "{shown}"
        );
    }
}

mod lifetime {
    use ned_core::list::index::Visit;
    use ned_git_ui::diff_buffer::{self, DiffSpec};
    use ned_git_ui::log::{self, LogSpec};
    use ned_git_ui::revision::{self, Rev};

    use super::*;

    fn tasks(h: &Harness, name: &str) -> usize {
        h.core()
            .live_tasks()
            .iter()
            .filter(|(task, _)| &**task == name)
            .count()
    }

    fn kill(h: &mut Harness, b: BufferId, names: &[&str]) {
        h.update(|cx| {
            cx.editor().kill_buffer(b);
        });
        h.wait_for(
            |h| names.iter().all(|name| tasks(h, name) == 0),
            Duration::from_secs(10),
        )
        .unwrap_or_else(|_| {
            panic!(
                "tasks still running after killing {b:?}: {:?}",
                h.core().live_tasks()
            )
        });
    }

    #[test]
    fn the_tasks_of_diff_log_and_revision_buffers_end_with_their_buffers() {
        let mut h = harness();
        let dir = fixture(&mut h, "demo");
        let (repo, _) = status_of(&mut h, &dir);
        for _ in 0..2 {
            let query = diff_buffer::range_query("HEAD~2..HEAD");
            let b = h
                .update(|cx| diff_buffer::open_diff(cx, &repo, DiffSpec::Query(query)))
                .expect("the diff opens");
            let shown = wait_text(&mut h, b, "the range", |t| {
                t.contains("2 files changed") && t.contains("+fn helper() {}")
            });
            assert!(
                shown.starts_with("Changes in HEAD~2..HEAD\n\n2 files changed, 2 insertions(+)\n"),
                "{shown}"
            );
            assert!(
                shown.contains("modified   README.md\n@@ -1 +1,2 @@\n # Demo\n+more\n"),
                "{shown}"
            );
            assert_eq!(tasks(&h, "git-diff-follow"), 1, "one follower while it shows");
            kill(&mut h, b, &["git-diff-follow"]);
        }
        let spec = LogSpec::new(vec!["main".into()], Vec::new(), Vec::new());
        let b = h
            .update(|cx| log::open_log(cx, &repo, log::LOG_MODE, "log: demo", spec))
            .expect("the log opens");
        wait_text(&mut h, b, "the log", |t| t.contains("Initial commit"));
        assert_eq!(tasks(&h, "git-log-follow"), 1);
        kill(&mut h, b, &["git-log-follow"]);

        let rev = Rev {
            rev: "HEAD~1".into(),
            files: std::sync::Arc::from([]),
        };
        let b = h
            .update(|cx| revision::open_revision(cx, &repo, rev, Visit::Other))
            .expect("the revision opens");
        wait_text(&mut h, b, "the revision", |t| t.contains("CommitDate:"));
        kill(&mut h, b, &["git-diff-follow", "git-revision-headers"]);
    }
}

mod log {
    use ned_git_ui::log::{self, LogSpec};

    use super::*;

    fn log_of(h: &mut Harness, repo: &RepoHandle, spec: LogSpec) -> BufferId {
        h.update(|cx| log::open_log(cx, repo, log::LOG_MODE, "log: demo", spec))
            .expect("the log opens")
    }

    fn select_commits(h: &mut Harness, b: BufferId, rows: &str, newest: &str, oldest: &str) {
        let mark = rows.find(newest).expect("the newest commit");
        let point = rows.find(oldest).expect("the first commit Git would pick");
        assert!(mark < point, "{rows}");
        h.update(|cx| {
            let ed = cx.editor();
            ed.flush(b);
            let view = selected_window(ed).expect("the log window");
            let sels = &mut ed.views.get_mut(view).expect("the window").sels;
            sels.set(
                sels.primary_index(),
                Selection {
                    head: point,
                    mark: Some(mark),
                    goal: None,
                },
            );
            sels.set_region(ned_text::RegionState::Active);
        });
    }

    fn three_more_commits(h: &mut Harness) -> PathBuf {
        let dir = fixture(h, "linear");
        git_in(h, &dir, &["branch", "target", "HEAD"]);
        for (file, message) in [("b.txt", "Keep b"), ("c.txt", "Skip c"), ("d.txt", "Keep d")] {
            std::fs::write(dir.join(file), file).expect("a new file");
            git_in(h, &dir, &["add", file]);
            git_in(h, &dir, &["commit", "-qm", message]);
        }
        dir
    }

    #[test]
    fn donating_commits_with_another_between_them_moves_nothing() {
        let mut h = wide_harness();
        let dir = three_more_commits(&mut h);
        let main = git_in(&mut h, &dir, &["rev-parse", "main"]);
        let target = git_in(&mut h, &dir, &["rev-parse", "target"]);
        let (repo, _) = status_of(&mut h, &dir);
        let spec = LogSpec::new(vec!["main".into()], vec!["--grep=Keep".into()], vec![]);
        let b = log_of(&mut h, &repo, spec);
        let rows = wait_text(&mut h, b, "the filtered log", |t| {
            t.contains("Keep b") && !t.contains("Skip c")
        });
        select_commits(&mut h, b, &rows, "Keep d", "Keep b");
        h.keys("A d");
        h.wait_for(
            |h| h.screen().contains("Move 2 cherries to branch"),
            Duration::from_secs(20),
        )
        .expect("the destination prompt");
        h.type_text("target").keys("RET");
        wait(&mut h);
        let echo = h.echo().unwrap_or_default();
        assert!(echo.contains("other commits lie between them"), "{echo}");
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "main"]), main);
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "target"]), target);
        assert_eq!(git_in(&mut h, &dir, &["branch", "--show-current"]), "main\n");
        assert!(!dir.join(".git/CHERRY_PICK_HEAD").exists());
    }

    #[test]
    fn donating_from_a_branch_changed_during_the_prompt_moves_nothing() {
        let mut h = wide_harness();
        let dir = three_more_commits(&mut h);
        let target = git_in(&mut h, &dir, &["rev-parse", "target"]);
        let (repo, _) = status_of(&mut h, &dir);
        let spec = LogSpec::new(vec!["main".into()], vec![], vec![]);
        let b = log_of(&mut h, &repo, spec);
        let rows = wait_text(&mut h, b, "the log", |t| t.contains("Keep d"));
        select_commits(&mut h, b, &rows, "Keep d", "Skip c");
        h.keys("A d");
        h.wait_for(
            |h| h.screen().contains("Move 2 cherries to branch"),
            Duration::from_secs(20),
        )
        .expect("the destination prompt");
        git_in(
            &mut h,
            &dir,
            &["commit", "-q", "--amend", "-m", "Keep d, amended"],
        );
        let amended = git_in(&mut h, &dir, &["rev-parse", "main"]);
        h.type_text("target").keys("RET");
        wait(&mut h);
        let echo = h.echo().unwrap_or_default();
        assert!(echo.contains("main changed meanwhile"), "{echo}");
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "main"]), amended);
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "target"]), target);
        assert!(!dir.join(".git/CHERRY_PICK_HEAD").exists());
    }

    fn two_more_on_feature(h: &mut Harness) -> PathBuf {
        let dir = fixture(h, "branches");
        git_in(h, &dir, &["checkout", "-q", "feature/x"]);
        std::fs::write(dir.join("more.txt"), "more work\n").expect("a new file");
        git_in(h, &dir, &["add", "more.txt"]);
        git_in(h, &dir, &["commit", "-qm", "More work"]);
        std::fs::write(dir.join("more.txt"), "more work\neven more\n").expect("extend it");
        git_in(h, &dir, &["commit", "-qam", "Even more"]);
        git_in(h, &dir, &["checkout", "-q", "main"]);
        dir
    }

    fn until_ended(h: &mut Harness, what: &str) {
        let idle = |h: &Harness| h.core().update(|cx| cx.gate().is_idle()).expect("free");
        assert!(h.wait_for(idle, LIMIT).is_ok(), "{what} ends");
        wait(h);
    }

    #[test]
    fn quitting_a_harvest_while_it_checks_moves_nothing() {
        let mut h = wide_harness();
        let dir = two_more_on_feature(&mut h);
        let main = git_in(&mut h, &dir, &["rev-parse", "main"]);
        let feature = git_in(&mut h, &dir, &["rev-parse", "feature/x"]);
        let (repo, _) = status_of(&mut h, &dir);
        let spec = LogSpec::new(vec!["--branches".into()], vec![], vec![]);
        let b = log_of(&mut h, &repo, spec);
        let rows = wait_text(&mut h, b, "the branches", |t| t.contains("Even more"));
        // Hold the ref listing until the input gate expires.
        let hold_checks = r#"case " $* " in
  *" for-each-ref --format=%(refname) refs/heads refs/remotes refs/tags "*)
    if test -f "$0.first"; then touch "$0.listing"; while test -f "$0.first"; do sleep .02; done; fi ;;
  *" merge-base "*) touch "$0.entered"; while test -f "$0.hold"; do sleep .02; done ;;
esac"#;
        let script = hold_git(&mut h, "hold-checks", GitHook::Before(hold_checks));
        let first = script.with_extension("first");
        let gate = script.with_extension("hold");
        std::fs::write(&first, "").expect("hold the ref listing");
        std::fs::write(&gate, "").expect("hold the checks");
        select_commits(&mut h, b, &rows, "Even more", "More work");
        h.keys("A h");
        h.wait_for(
            |_| script.with_extension("listing").exists(),
            Duration::from_secs(20),
        )
        .expect("the harvest lists the refs");
        // Quit must still cancel the harvest after the gate releases queued keys.
        h.advance(Duration::from_secs(1));
        std::fs::remove_file(&first).expect("release the ref listing");
        h.wait_for(
            |_| script.with_extension("entered").exists(),
            Duration::from_secs(20),
        )
        .expect("the harvest checks its commits");
        h.update(|cx| cx.editor().clear_echo());
        h.advance(Duration::from_millis(300));
        h.wait_for(
            |h| {
                h.echo()
                    .is_some_and(|e| e.contains("Resolving Git revisions (C-g to cancel)"))
            },
            Duration::from_secs(20),
        )
        .expect("the notice of the slow check");
        h.keys("C-g");
        std::fs::remove_file(&gate).expect("release the checks");
        until_ended(&mut h, "the harvest");
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "main"]), main);
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "feature/x"]), feature);
        assert!(!dir.join(".git/CHERRY_PICK_HEAD").exists());
    }

    #[test]
    fn harvesting_while_another_branch_is_checked_out_moves_nothing() {
        let mut h = wide_harness();
        let dir = two_more_on_feature(&mut h);
        git_in(&mut h, &dir, &["branch", "other", "main"]);
        let main = git_in(&mut h, &dir, &["rev-parse", "main"]);
        let feature = git_in(&mut h, &dir, &["rev-parse", "feature/x"]);
        let (repo, _) = status_of(&mut h, &dir);
        let spec = LogSpec::new(vec!["--branches".into()], vec![], vec![]);
        let b = log_of(&mut h, &repo, spec);
        let rows = wait_text(&mut h, b, "the branches", |t| t.contains("Even more"));
        let hold_adjacency = r#"case " $* " in
  *" --no-walk=unsorted "*) touch "$0.entered"; while test -f "$0.hold"; do sleep .02; done ;;
esac"#;
        let script = hold_git(&mut h, "hold-adjacency", GitHook::Before(hold_adjacency));
        let gate = script.with_extension("hold");
        std::fs::write(&gate, "").expect("hold the source's check");
        select_commits(&mut h, b, &rows, "Even more", "More work");
        h.keys("A h");
        h.wait_for(
            |_| script.with_extension("entered").exists(),
            Duration::from_secs(20),
        )
        .expect("the harvest checks its source");
        git_in(&mut h, &dir, &["checkout", "-q", "other"]);
        std::fs::remove_file(&gate).expect("release the check");
        until_ended(&mut h, "the harvest");
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "other"]), main);
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "main"]), main);
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "feature/x"]), feature);
        assert!(!dir.join(".git/CHERRY_PICK_HEAD").exists());
        let echo = h.echo().unwrap_or_default();
        assert!(echo.contains("main is no longer checked out"), "{echo}");
    }

    #[test]
    fn harvesting_a_branch_by_name_keeps_the_commit_it_gained_meanwhile() {
        let mut h = wide_harness();
        let dir = two_more_on_feature(&mut h);
        // `topic` gains `Even more` while the pick runs.
        let gained = git_in(&mut h, &dir, &["rev-parse", "feature/x"])
            .trim()
            .to_owned();
        git_in(&mut h, &dir, &["branch", "topic", "feature/x~1"]);
        git_in(&mut h, &dir, &["branch", "-D", "-q", "feature/x"]);
        let main = git_in(&mut h, &dir, &["rev-parse", "main"]);
        let (repo, _) = status_of(&mut h, &dir);
        let b = log_of(&mut h, &repo, LogSpec::new(vec!["main".into()], vec![], vec![]));
        wait_text(&mut h, b, "the log", |t| t.contains("Initial commit"));
        let hold_pick = r#"case " $* " in
  *" cherry-pick "*) touch "$0.entered"; while test -f "$0.hold"; do sleep .02; done ;;
esac"#;
        let script = hold_git(&mut h, "hold-pick", GitHook::After(hold_pick));
        let gate = script.with_extension("hold");
        std::fs::write(&gate, "").expect("hold after the pick");
        h.keys("A h");
        h.wait_for(|h| h.screen().contains("Harvest cherry"), Duration::from_secs(20))
            .expect("the revision prompt");
        h.keys("C-a C-k").type_text("topic").keys("RET");
        h.wait_for(
            |_| script.with_extension("entered").exists(),
            Duration::from_secs(20),
        )
        .expect("the harvest picks");
        git_in(&mut h, &dir, &["branch", "-f", "topic", &gained]);
        std::fs::remove_file(&gate).expect("release the pick");
        until_ended(&mut h, "the harvest");
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "topic"]).trim(), gained);
        assert_eq!(
            git_in(&mut h, &dir, &["log", "-1", "--format=%s", "main"]),
            "More work\n",
            "the picked commit, and only it"
        );
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "main~1"]), main);
        let echo = h.echo().unwrap_or_default();
        assert!(
            echo.contains("topic changed meanwhile: the commits are on main and still on topic"),
            "{echo}"
        );
    }

    #[test]
    fn donating_commits_a_merge_follows_moves_nothing() {
        let mut h = wide_harness();
        let dir = fixture(&mut h, "linear");
        git_in(&mut h, &dir, &["branch", "target", "HEAD"]);
        for (file, message) in [("b.txt", "Move b"), ("c.txt", "Move c")] {
            std::fs::write(dir.join(file), file).expect("a new file");
            git_in(&mut h, &dir, &["add", file]);
            git_in(&mut h, &dir, &["commit", "-qm", message]);
        }
        git_in(&mut h, &dir, &["checkout", "-qb", "side"]);
        std::fs::write(dir.join("s.txt"), "side\n").expect("a side file");
        git_in(&mut h, &dir, &["add", "s.txt"]);
        git_in(&mut h, &dir, &["commit", "-qm", "Side work"]);
        git_in(&mut h, &dir, &["checkout", "-q", "main"]);
        git_in(&mut h, &dir, &["merge", "-q", "--no-ff", "--no-commit", "side"]);
        // A file only the merge brings: flattening the merge would drop it.
        std::fs::write(dir.join("m.txt"), "merge only\n").expect("a merge file");
        git_in(&mut h, &dir, &["add", "m.txt"]);
        git_in(&mut h, &dir, &["commit", "-qm", "Merge side"]);
        let main = git_in(&mut h, &dir, &["rev-parse", "main"]);
        let target = git_in(&mut h, &dir, &["rev-parse", "target"]);
        let (repo, _) = status_of(&mut h, &dir);
        let spec = LogSpec::new(vec!["main".into()], vec!["--first-parent".into()], vec![]);
        let b = log_of(&mut h, &repo, spec);
        let rows = wait_text(&mut h, b, "the log", |t| t.contains("Merge side"));
        select_commits(&mut h, b, &rows, "Move c", "Move b");
        h.keys("A d");
        h.wait_for(
            |h| h.screen().contains("Move 2 cherries to branch"),
            Duration::from_secs(20),
        )
        .expect("the destination prompt");
        h.type_text("target").keys("RET");
        wait(&mut h);
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "main"]), main);
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "target"]), target);
        assert_eq!(git_in(&mut h, &dir, &["branch", "--show-current"]), "main\n");
        assert!(!dir.join(".git/CHERRY_PICK_HEAD").exists());
        let echo = h.echo().unwrap_or_default();
        assert!(echo.contains("merges follow them"), "{echo}");
    }

    #[test]
    fn harvesting_checks_that_the_source_contains_the_middle_commit() {
        let mut h = wide_harness();
        let dir = fixture(&mut h, "branches");
        // From a third branch, both tips are new, but the middle row belongs only to main.
        let main = git_in(&mut h, &dir, &["rev-parse", "main"]);
        git_in(&mut h, &dir, &["checkout", "-q", "feature/x"]);
        std::fs::write(dir.join("feat.txt"), "feature\nmore work\n").expect("extend the feature");
        git_in(&mut h, &dir, &["commit", "-qam", "More work"]);
        let feature = git_in(&mut h, &dir, &["rev-parse", "feature/x"]);
        git_in(&mut h, &dir, &["checkout", "-qb", "third", "main~1"]);
        let head = git_in(&mut h, &dir, &["rev-parse", "HEAD"]);
        let (repo, _) = status_of(&mut h, &dir);
        let spec = LogSpec::new(vec!["--branches".into()], vec![], vec![]);
        let b = log_of(&mut h, &repo, spec);
        let rows = wait_text(&mut h, b, "the branches", |t| t.contains("Initial commit"));
        select_commits(&mut h, b, &rows, "More work", "Add feature file");
        h.keys("A h");
        wait(&mut h);
        let echo = h.echo().unwrap_or_default();
        assert!(echo.contains("feature/x") && echo.contains(&main[..7]), "{echo}");
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "HEAD"]), head);
        assert_eq!(git_in(&mut h, &dir, &["rev-parse", "feature/x"]), feature);
        assert!(!dir.join(".git/CHERRY_PICK_HEAD").exists());
    }
}

mod commit {
    use super::*;

    #[test]
    fn a_broken_index_stops_absorb_and_autofixup_before_the_base_prompt() {
        let mut h = harness();
        let dir = fixture(&mut h, "staging");
        status_of(&mut h, &dir);
        let tools = dir.join(".git");
        h.core()
            .services()
            .env
            .set_exec_path(vec![tools.clone().into_os_string()], vec![]);
        std::fs::write(tools.join("index"), b"broken").expect("truncate the index");
        for tool in ["absorb", "autofixup"] {
            let script = tools.join(format!("git-{tool}"));
            std::fs::write(&script, "#!/bin/sh\nexit 1\n").expect("a helper");
            ext::proc::call(
                &mut h,
                "script",
                vec![Value::from(script.to_string_lossy().as_ref())],
            )
            .expect("executable");
            h.update(|cx| cx.editor().clear_echo());
            command(&mut h, &format!("git.commit_{tool}"));
            wait(&mut h);
            let echo = h.echo().unwrap_or_default();
            assert!(
                echo.contains("index file smaller than expected"),
                "{tool}: {echo}\n{}",
                h.screen()
            );
            assert!(!name(&h, selected_buffer(&h)).starts_with("git-log-select"));
        }
    }
}

mod edit {
    use ned_git_ui::diff_buffer::{self, DiffSpec};

    use super::*;

    fn end_of(h: &mut Harness, b: BufferId, line: &str) {
        let at = line_start(&text(h, b), line) + line.len();
        put_point(h, at);
    }

    #[test]
    fn a_failed_diff_edit_leaves_the_buffers_undo_policy_intact() {
        let mut h = harness();
        let dir = changed_file(&mut h, "old\n", "");
        let (repo, _) = status_of(&mut h, &dir);
        let b = h
            .update(|cx| diff_buffer::open_diff(cx, &repo, DiffSpec::Unstaged))
            .expect("the diff opens");
        wait_text(&mut h, b, "a deletion without editable lines", |t| {
            t.contains("-old\n")
        });
        h.update(|cx| {
            cx.editor()
                .buffers
                .get_mut(b)
                .expect("the diff")
                .set_history_policy(ned_text::HistoryPolicy::Record);
        });
        end_of(&mut h, b, "-old");
        h.update(|cx| cx.editor().clear_echo());
        command(&mut h, "diff.edit_toggle");
        assert!(h.wait_settled(|h| h.echo().is_some_and(|s| s.contains("nothing to edit")), LIMIT));
        assert!(!editing(&h, b));
        let policy = h.update(|cx| cx.editor().buffers.get(b).expect("the diff").history().policy());
        assert_eq!(policy, ned_text::HistoryPolicy::Record);
    }

    #[test]
    fn a_blank_context_line_can_be_edited_and_saved_when_git_suppresses_its_prefix() {
        let mut h = harness();
        let dir = changed_file(&mut h, "old\n\nlast\n", "new\n\nlast\n");
        git_in(&mut h, &dir, &["config", "diff.suppressBlankEmpty", "true"]);
        let (repo, _) = status_of(&mut h, &dir);
        let b = h
            .update(|cx| diff_buffer::open_diff(cx, &repo, DiffSpec::Unstaged))
            .expect("the diff opens");
        wait_text(&mut h, b, "the prefixed blank context line", |t| {
            t.contains("+new\n \n last\n")
        });
        end_of(&mut h, b, " ");
        command(&mut h, "diff.edit_toggle");
        h.settle();
        assert!(editing(&h, b), "{:?}", h.echo());
        command(&mut h, "modal.insert");
        h.type_text("filled").settle();
        h.keys("C-x C-s").settle();
        wait_text(&mut h, b, "the saved diff", |t| t.contains("+filled\n"));
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).expect("saved"),
            "new\nfilled\nlast\n"
        );
    }

    #[test]
    fn a_diff_neither_edits_nor_saves_the_file_chosen_by_save_as() {
        use ned_core::files::save::{save_as, write_path};
        use ned_core::prompt::Asker;

        let mut h = harness();
        let dir = changed_file(&mut h, "old\n", "new\n");
        let (repo, _) = status_of(&mut h, &dir);
        let b = h
            .update(|cx| diff_buffer::open_diff(cx, &repo, DiffSpec::Unstaged))
            .expect("the diff opens");
        wait_text(&mut h, b, "the added line", |t| t.contains("+new\n"));
        end_of(&mut h, b, "+new");
        command(&mut h, "diff.edit_toggle");
        h.settle();
        command(&mut h, "modal.insert");
        end_of(&mut h, b, "+new");
        h.type_text(" X").settle();
        let a = dir.join("a.txt");
        let file = wait_file(&mut h, &a, |t| t == "new X\n");
        let c = h.path("elsewhere.txt");
        let other = c.clone();
        h.run("save as", move |core| async move {
            let cancel = ned_base::CancelToken::detached();
            let asker = core
                .read(|r| Asker::focused(r.editor(), cancel.clone()))
                .expect("free")
                .expect("window");
            let to = write_path(&core, file, asker, other).expect("destination");
            save_as(&core, file, to, &cancel).await.expect("saved");
        });
        assert_eq!(wait_file(&mut h, &c, |t| t == "new X\n"), file);
        h.type_text("Y").settle();
        assert_eq!(text(&h, file), "new X\n", "the diff no longer owns this buffer");
        h.update(|cx| {
            cx.edit(file)
                .expect("editable")
                .insert(0, "mine ")
                .expect("insert")
        });
        h.keys("C-c C-k").settle();
        assert!(editing(&h, b), "abort cannot restore another file's history");
        assert_eq!(text(&h, file), "mine new X\n");
        h.keys("C-x C-s").settle();
        assert!(editing(&h, b), "the refused edit stays open for correction");
        end_of(&mut h, b, "+new XY");
        h.keys("DEL C-x C-s").settle();
        assert!(!editing(&h, b));
        assert_eq!(std::fs::read_to_string(a).expect("original"), "new\n");
        assert_eq!(std::fs::read_to_string(c).expect("copy"), "new X\n");
        assert_eq!(text(&h, file), "mine new X\n");
    }

    fn wait_file(h: &mut Harness, path: &Path, ok: impl Fn(&str) -> bool) -> BufferId {
        let visited = |h: &Harness| {
            h.core()
                .read(|r| r.editor().buffers.visiting(path))
                .expect("free")
        };
        let ready = |h: &Harness| visited(h).is_some_and(|file| ok(&text(h, file)));
        assert!(
            h.wait_settled(ready, LIMIT),
            "{} is not as expected: {:?}\n{}",
            path.display(),
            h.echo(),
            h.screen()
        );
        visited(h).expect("the file's buffer")
    }

    #[test]
    fn an_edit_below_a_line_typed_into_an_earlier_hunk_lands_on_its_own_line() {
        let mut h = harness();
        let dir = fixture(&mut h, "staging");
        let mut lines: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();
        lines.extend((1..=20).map(|i| format!("m{i}")));
        lines.extend(["y", "y", "z", "w"].map(String::from));
        let original = lines.join("\n") + "\n";
        std::fs::write(dir.join("c.txt"), &original).expect("c.txt");
        git_in(&mut h, &dir, &["add", "c.txt"]);
        git_in(&mut h, &dir, &["commit", "-q", "-m", "c"]);
        let changed = original.replace("\nb\n", "\nB\n").replace("\nz\n", "\nZ\n");
        std::fs::write(dir.join("c.txt"), &changed).expect("c.txt");
        let (repo, _) = status_of(&mut h, &dir);
        let b = h
            .update(|cx| diff_buffer::open_diff(cx, &repo, DiffSpec::Unstaged))
            .expect("the diff opens");
        wait_text(&mut h, b, "c.txt's two hunks", |t| {
            t.contains("\n+B\n") && t.contains("\n+Z\n")
        });
        end_of(&mut h, b, "+B");
        command(&mut h, "diff.edit_toggle");
        h.settle();
        wait(&mut h);
        command(&mut h, "modal.insert");
        end_of(&mut h, b, "+B");
        h.keys("RET").type_text("inserted").settle();
        let path = dir.join("c.txt");
        let file = wait_file(&mut h, &path, |t| t.contains("\nB\ninserted\nc\n"));
        // The second context `y`, the one above `-z`: the first hunk's new line moved it down.
        let shown = text(&h, b);
        let second = shown.find("\n y\n-z").expect("the second y") + 3;
        put_point(&mut h, second);
        h.type_text(" EDIT").settle();
        wait_file(&mut h, &path, |t| t.contains("EDIT"));
        let expected = changed
            .replace("\nB\n", "\nB\ninserted\n")
            .replace("\ny\nZ\n", "\ny EDIT\nZ\n");
        assert_eq!(text(&h, file), expected, "{:?}", h.echo());
    }

    fn editing(h: &Harness, b: BufferId) -> bool {
        h.core()
            .read(|r| ned_core::list::editable::is_editing(r.editor(), b))
            .expect("free")
    }
}
