// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::io::Write as _;
use std::path::Path;
use std::process::Stdio;

use ned_git::parse::diff::{DiffSet, FileStatus};
use ned_git::parse::quoted_path::RepoPath;
use ned_git::{ApplyArgs, GitError, PatchBuilder, PatchError, RepoHandle, RepoSnapshot, Scopes, WriteOp};
use support::{Engine, Scratch, engine, git_ok, golden, open_fixture};
use tokio_util::bytes::Bytes;

#[derive(Clone, Copy)]
enum Diff {
    Unstaged,
    Staged,
}

type Build = fn(&PatchBuilder<'_>, usize) -> Result<Bytes, PatchError>;

struct Case {
    name: &'static str,
    diff: Diff,
    file: &'static str,
    build: Build,
    apply: ApplyArgs,
}

fn cases() -> Vec<Case> {
    let case = |name, diff, file, build: Build, apply| Case {
        name,
        diff,
        file,
        build,
        apply,
    };
    vec![
        case(
            "hunks-subset",
            Diff::Unstaged,
            "hunks.txt",
            |b, f| b.hunks(f, &[1, 2], false),
            ApplyArgs::stage(),
        ),
        case(
            "hunk-single",
            Diff::Unstaged,
            "hunks.txt",
            |b, f| b.hunk(f, 2, false),
            ApplyArgs::stage(),
        ),
        case(
            "region-stage",
            Diff::Unstaged,
            "region.txt",
            |b, f| b.region(f, 0, 2..3, false),
            ApplyArgs::stage(),
        ),
        case(
            "region-discard",
            Diff::Unstaged,
            "region.txt",
            |b, f| b.region(f, 0, 3..4, true),
            ApplyArgs::discard(),
        ),
        case(
            "modes",
            Diff::Unstaged,
            "script.sh",
            |b, f| b.modes(f),
            ApplyArgs::stage(),
        ),
        case(
            "modes-hunk",
            Diff::Unstaged,
            "script.sh",
            |b, f| b.hunk(f, 0, false),
            ApplyArgs::stage(),
        ),
        case(
            "whole-file",
            Diff::Unstaged,
            "last.txt",
            |b, f| b.files(&[f]),
            ApplyArgs::stage(),
        ),
        case(
            "deleted",
            Diff::Unstaged,
            "gone.txt",
            |b, f| b.hunk(f, 0, false),
            ApplyArgs::stage(),
        ),
        case(
            "space-name",
            Diff::Unstaged,
            "space name.txt",
            |b, f| b.hunk(f, 0, false),
            ApplyArgs::stage(),
        ),
        case(
            "intent-to-add",
            Diff::Unstaged,
            "ita.txt",
            |b, f| b.hunk(f, 0, false),
            ApplyArgs::stage(),
        ),
        case(
            "rename-hunk",
            Diff::Staged,
            "new name.txt",
            |b, f| b.hunk(f, 0, true),
            ApplyArgs::unstage(),
        ),
        case(
            "rename-pseudo",
            Diff::Staged,
            "new name.txt",
            |b, f| b.rename(f),
            ApplyArgs::unstage(),
        ),
        case(
            "added-unstage",
            Diff::Staged,
            "added.txt",
            |b, f| b.hunk(f, 0, true),
            ApplyArgs::unstage(),
        ),
    ]
}

fn open(name: &str) -> (Engine, RepoHandle, Scratch) {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("patch", name, &engine);
    (engine, repo, dir)
}

fn read(engine: &Engine, repo: &RepoHandle) -> std::sync::Arc<RepoSnapshot> {
    let snapshot = engine
        .rt
        .block_on(repo.refreshed(Scopes::STAGING_BUFFER))
        .expect("a refresh");
    assert_eq!(snapshot.error, None);
    snapshot
}

fn file_index(diff: &DiffSet, path: &str) -> usize {
    diff.file(&RepoPath::from(path))
        .unwrap_or_else(|| panic!("{path} is in the diff"))
        .0
}

fn text(patch: &Bytes) -> &str {
    std::str::from_utf8(patch).expect("the fixture's patches are text")
}

fn git_accepts(repo: &Path, args: &ApplyArgs, patch: &Bytes) -> Result<(), String> {
    let mut argv = args.argv().expect("enough context");
    argv.insert(1, "--check".to_owned());
    let mut child = support::git_command(repo)
        .args(&argv)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("git runs");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(patch)
        .expect("the patch is written");
    let out = child.wait_with_output().expect("git ends");
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

#[test]
fn every_patch_matches_its_golden_and_git_accepts_it() {
    let (engine, repo, dir) = open("patch-goldens");
    let _shown = repo.interest(Scopes::STAGING_BUFFER);
    let snapshot = read(&engine, &repo);
    let mut refused = Vec::new();
    for case in cases() {
        if case.file == "script.sh"
            && !ned_platform::test_tools::unix_only(
                "a work tree file's mode change: Git for Windows reads no execute bit (its lstat has \
                 none, core.filemode is false), so it never sees one",
            )
        {
            continue;
        }
        let diff = match case.diff {
            Diff::Unstaged => &snapshot.unstaged,
            Diff::Staged => &snapshot.staged,
        };
        let patch = (case.build)(&PatchBuilder::new(diff), file_index(diff, case.file))
            .unwrap_or_else(|err| panic!("{}: {err}", case.name));
        golden(&format!("patch/{}.patch", case.name), text(&patch));
        if let Err(why) = git_accepts(&dir, &case.apply, &patch) {
            refused.push(format!("{}: {why}", case.name));
        }
    }
    assert!(
        refused.is_empty(),
        "git apply --check refused:\n{}",
        refused.join("\n")
    );
}

#[test]
fn staging_only_an_append_terminates_the_previous_line() {
    let (engine, repo, dir) = open("patch-append");
    git_ok(&dir, &["config", "core.autocrlf", "false"]);
    let lf = [(Some(0), Some(2)), (None, Some(3))];
    let crlf = [(Some(0), Some(0)), (Some(1), Some(3)), (None, Some(4))];
    for (before, after, rows, last_row, line) in [
        ("old", "old\nextra\n", &lf[..], 1, 3),
        ("first\r\nold", "first\r\nold\r\nextra\r\n", &crlf[..], 2, 4),
    ] {
        for paired in [false, true] {
            std::fs::write(dir.join("last"), before).unwrap();
            git_ok(&dir, &["add", "last"]);
            std::fs::write(dir.join("last"), after).unwrap();
            let snapshot = read(&engine, &repo);
            let diff = &snapshot.unstaged;
            let file = file_index(diff, "last");
            let builder = PatchBuilder::new(diff);
            let patch = if paired {
                builder.rows(file, 0, rows, |i| i == last_row, false)
            } else {
                builder.region(file, 0, line..line + 1, false)
            }
            .unwrap();
            apply(&engine, &repo, patch, ApplyArgs::stage());
            assert_eq!(git_ok(&dir, &["show", ":last"]), after, "paired: {paired}");
        }
    }
}

#[test]
fn a_paired_replacement_needs_a_newline_only_before_kept_rows() {
    let (engine, repo, dir) = open("patch-replace-last");
    git_ok(&dir, &["config", "core.autocrlf", "false"]);
    let rows = [(Some(0), Some(2)), (Some(1), None)];
    for (before, selected, expected) in [
        ("one\ntwo\n", 2, "last"),
        ("one\r\ntwo\r\n", 1, "last\r\ntwo\r\n"),
    ] {
        std::fs::write(dir.join("last"), before).unwrap();
        git_ok(&dir, &["add", "last"]);
        std::fs::write(dir.join("last"), "last").unwrap();
        let snapshot = read(&engine, &repo);
        let diff = &snapshot.unstaged;
        let patch = PatchBuilder::new(diff)
            .rows(file_index(diff, "last"), 0, &rows, |i| i < selected, false)
            .unwrap();
        apply(&engine, &repo, patch, ApplyArgs::stage());
        assert_eq!(git_ok(&dir, &["show", ":last"]), expected);
    }
}

fn apply(engine: &Engine, repo: &RepoHandle, patch: Bytes, args: ApplyArgs) {
    let shown = text(&patch).to_owned();
    engine
        .rt
        .block_on(repo.write(WriteOp::apply(patch, args).expect("an apply")))
        .unwrap_or_else(|err| panic!("{err}\n{shown}"));
}

#[test]
fn reversing_hunks_around_a_skipped_one_leaves_its_copy_of_their_lines_alone() {
    let (engine, repo, dir) = open("patch-copies");
    let lines = |from: u32, to: u32| (from..=to).map(|i| format!("L{i}\n")).collect::<String>();
    let block = |change: &str| format!("c1\nc2\nc3\n{change}\nc4\nc5\nc6\n");
    let fill: String = (1..=8).map(|i| format!("f{i}\n")).collect();
    let base = format!("{}{}{}", lines(1, 29), block("OLD"), lines(37, 45));
    // The second hunk inserts a copy of the third one's lines where the third stood before it.
    let text = |first: &str, last: &str| {
        format!(
            "{}{first}\n{}{fill}{}{}{}{}",
            lines(1, 3),
            lines(5, 21),
            block("NEW"),
            lines(22, 29),
            block(last),
            lines(37, 45)
        )
    };
    let changed = text("changed", "NEW");
    let undone = text("L4", "OLD");
    for staged in [false, true] {
        std::fs::write(dir.join("r"), &base).unwrap();
        git_ok(&dir, &["add", "r"]);
        git_ok(&dir, &["commit", "-qm", "Add r", "--allow-empty", "--", "r"]);
        std::fs::write(dir.join("r"), &changed).unwrap();
        if staged {
            git_ok(&dir, &["add", "r"]);
        }
        let snapshot = read(&engine, &repo);
        let diff = if staged {
            &snapshot.staged
        } else {
            &snapshot.unstaged
        };
        let file = file_index(diff, "r");
        assert_eq!(diff.files[file].hunks.len(), 3);
        let patch = PatchBuilder::new(diff).hunks(file, &[0, 2], true).unwrap();
        let (args, now) = if staged {
            (ApplyArgs::unstage(), vec!["show", ":r"])
        } else {
            (ApplyArgs::discard(), vec![])
        };
        apply(&engine, &repo, patch, args);
        let left = if now.is_empty() {
            std::fs::read_to_string(dir.join("r")).unwrap()
        } else {
            git_ok(&dir, &now)
        };
        assert_eq!(left, undone, "staged: {staged}");
    }
}

/// Keep enough unchanged lines for Git to detect the rename and split the edits into three hunks.
fn stage_rename_with_edits(dir: &Path) {
    let text = |change: bool| {
        (1..=30)
            .map(|i| match i {
                2 | 15 | 28 if change => format!("changed {i}\n"),
                _ => format!("line {i} of the file\n"),
            })
            .collect::<String>()
    };
    std::fs::write(dir.join("before.txt"), text(false)).expect("before.txt");
    git_ok(dir, &["add", "before.txt"]);
    git_ok(dir, &["commit", "-qm", "Add before.txt", "--", "before.txt"]);
    git_ok(dir, &["mv", "before.txt", "after.txt"]);
    std::fs::write(dir.join("after.txt"), text(true)).expect("after.txt");
    git_ok(dir, &["add", "after.txt"]);
}

#[test]
fn unstaging_part_of_a_renamed_file_keeps_the_rename() {
    let build: [(&str, Build, &[u32]); 3] = [
        ("region", |b, f| b.region(f, 0, 1..3, true), &[2]),
        (
            "rows",
            |b, f| {
                let rows: Vec<_> = [(0, 0), (1, 2), (3, 3), (4, 4), (5, 5)]
                    .map(|(old, new)| (Some(old), Some(new)))
                    .into();
                b.rows(f, 0, &rows, |row| row == 1, true)
            },
            &[2],
        ),
        ("hunks", |b, f| b.hunks(f, &[0, 2], true), &[2, 28]),
    ];
    for (name, build, gone) in build {
        let (engine, repo, dir) = open(&format!("patch-rename-{name}"));
        stage_rename_with_edits(&dir);
        let snapshot = read(&engine, &repo);
        let diff = &snapshot.staged;
        let file = file_index(diff, "after.txt");
        assert!(diff.files[file].rename_text().is_some(), "{name}: a rename");
        let patch = build(&PatchBuilder::new(diff), file).unwrap();
        apply(&engine, &repo, patch, ApplyArgs::unstage());
        let staged = git_ok(&dir, &["diff", "--cached", "-M", "--", "before.txt", "after.txt"]);
        assert!(
            staged.contains("rename from before.txt\nrename to after.txt\n"),
            "{name}: {staged}"
        );
        for line in [2, 15, 28] {
            assert_eq!(
                staged.contains(&format!("+changed {line}\n")),
                !gone.contains(&line),
                "{name}, line {line}: {staged}"
            );
        }
    }
}

#[test]
fn part_of_an_added_or_a_deleted_file_is_an_ordinary_change() {
    type OneLine = fn(&PatchBuilder<'_>, usize, bool) -> Result<Bytes, PatchError>;
    let (engine, repo, dir) = open("patch-partial-file");
    let one_line: [(&str, OneLine); 2] = [
        ("region", |b, f, reverse| b.region(f, 0, 1..2, reverse)),
        ("rows", |b, f, reverse| {
            // Added and removed lines have a filler on the opposite side.
            let side = |line| {
                if reverse {
                    (None, Some(line))
                } else {
                    (Some(line), None)
                }
            };
            b.rows(f, 0, &[side(0), side(1), side(2)], |row| row == 1, reverse)
        }),
    ];
    for (name, build) in one_line {
        let (added, deleted) = (format!("added {name}"), format!("deleted {name}"));
        std::fs::write(dir.join(&deleted), "one\ntwo\nthree\n").unwrap();
        git_ok(&dir, &["add", &deleted]);
        git_ok(&dir, &["commit", "-qm", "Add a file", "--", &deleted]);
        std::fs::remove_file(dir.join(&deleted)).unwrap();
        std::fs::write(dir.join(&added), "one\ntwo\nthree\n").unwrap();
        git_ok(&dir, &["add", &added]);
        let snapshot = read(&engine, &repo);
        let patch = build(
            &PatchBuilder::new(&snapshot.staged),
            file_index(&snapshot.staged, &added),
            true,
        )
        .unwrap();
        apply(&engine, &repo, patch, ApplyArgs::unstage());
        assert_eq!(git_ok(&dir, &["show", &format!(":{added}")]), "one\nthree\n");
        let patch = build(
            &PatchBuilder::new(&snapshot.unstaged),
            file_index(&snapshot.unstaged, &deleted),
            false,
        )
        .unwrap();
        apply(&engine, &repo, patch, ApplyArgs::stage());
        assert_eq!(git_ok(&dir, &["show", &format!(":{deleted}")]), "one\nthree\n");

        git_ok(&dir, &["add", &deleted]);
        git_ok(&dir, &["rm", "-q", "--cached", "-f", &added]);
        git_ok(&dir, &["add", "-N", &added]);
        let snapshot = read(&engine, &repo);
        let patch = PatchBuilder::new(&snapshot.staged)
            .region(file_index(&snapshot.staged, &deleted), 0, 1..2, true)
            .unwrap();
        apply(&engine, &repo, patch, ApplyArgs::unstage());
        assert_eq!(git_ok(&dir, &["show", &format!(":{deleted}")]), "two\n");
        let patch = PatchBuilder::new(&snapshot.unstaged)
            .region(file_index(&snapshot.unstaged, &added), 0, 1..2, false)
            .unwrap();
        apply(&engine, &repo, patch, ApplyArgs::stage());
        assert_eq!(git_ok(&dir, &["show", &format!(":{added}")]), "two\n");
    }
}

#[test]
fn unstaging_a_hunk_of_a_copied_file_leaves_the_copy() {
    let (engine, repo, dir) = open("patch-copy-hunk");
    git_ok(&dir, &["config", "diff.renames", "copies"]);
    let text: String = (1..=20).map(|i| format!("line {i}\n")).collect();
    std::fs::write(dir.join("one"), &text).unwrap();
    git_ok(&dir, &["add", "one"]);
    git_ok(&dir, &["commit", "-qm", "Add a file", "--", "one"]);
    std::fs::write(dir.join("one"), format!("{text}one\n")).unwrap();
    std::fs::write(dir.join("two"), format!("{text}two\n")).unwrap();
    git_ok(&dir, &["add", "one", "two"]);
    let snapshot = read(&engine, &repo);
    let diff = &snapshot.staged;
    let file = file_index(diff, "two");
    assert_eq!(diff.files[file].status, FileStatus::Copied);
    let patch = PatchBuilder::new(diff).hunk(file, 0, true).unwrap();
    apply(&engine, &repo, patch, ApplyArgs::unstage());
    assert_eq!(git_ok(&dir, &["show", ":two"]), text);
}

#[test]
fn unstaging_a_renamed_files_mode_keeps_the_rename() {
    let (engine, repo, dir) = open("patch-rename-mode");
    for (from, to) in [("plain", "moved"), ("with space", "moved with space")] {
        std::fs::write(dir.join(from), format!("the text of {from}\n")).unwrap();
        git_ok(&dir, &["add", from]);
        git_ok(&dir, &["commit", "-qm", "Add a file", "--", from]);
        git_ok(&dir, &["mv", from, to]);
        git_ok(&dir, &["update-index", "--chmod=+x", to]);
        let snapshot = read(&engine, &repo);
        let diff = &snapshot.staged;
        let patch = PatchBuilder::new(diff).modes(file_index(diff, to)).unwrap();
        apply(&engine, &repo, patch, ApplyArgs::unstage());
        let staged = git_ok(&dir, &["diff", "--cached", "-M", "--", from, to]);
        assert!(
            staged.contains(&format!("rename to {to}\n")) && !staged.contains("new mode"),
            "{staged}"
        );
    }
}

#[test]
fn a_single_hunk_keeps_gits_quoted_filename() {
    if !ned_platform::test_tools::unix_only("A newline in a filename.") {
        return;
    }
    let (engine, repo, dir) = open("patch-quoted");
    let name = "two\nlines";
    std::fs::write(dir.join(name), "before\n").unwrap();
    git_ok(&dir, &["add", name]);
    std::fs::write(dir.join(name), "after\n").unwrap();
    let snapshot = read(&engine, &repo);
    let diff = &snapshot.unstaged;
    let patch = PatchBuilder::new(diff)
        .hunk(file_index(diff, name), 0, false)
        .unwrap();
    assert!(text(&patch).contains("--- \"two\\nlines\"\n"));
    engine
        .rt
        .block_on(repo.write(WriteOp::apply(patch, ApplyArgs::stage()).unwrap()))
        .unwrap();
    assert_eq!(git_ok(&dir, &["show", &format!(":{name}")]), "after\n");
}

#[test]
fn applied_patches_stage_and_unstage_what_was_selected() {
    let (engine, repo, dir) = open("patch-apply");
    let _shown = repo.interest(Scopes::STAGING_BUFFER);
    let apply = |patch: Bytes, args: ApplyArgs| {
        let op = WriteOp::apply(patch, args).expect("an apply");
        engine.rt.block_on(repo.write(op)).expect("git applies it")
    };
    let first = read(&engine, &repo);
    let hunks = file_index(&first.unstaged, "hunks.txt");
    let patch = PatchBuilder::new(&first.unstaged)
        .hunks(hunks, &[1, 2], false)
        .expect("two hunks");
    let outcome = apply(patch, ApplyArgs::stage());
    let second = read(&engine, &repo);
    assert!(second.writes >= outcome.write, "the refresh reconciled the write");
    let staged = git_ok(&dir, &["diff", "--cached", "--no-prefix", "--", "hunks.txt"]);
    let headers: Vec<&str> = staged.lines().filter(|l| l.starts_with("@@")).collect();
    assert_eq!(headers, ["@@ -10,6 +10,7 @@ line 9", "@@ -18,6 +19,7 @@ line 17"]);
    let left = &second.unstaged.files[file_index(&second.unstaged, "hunks.txt")];
    assert_eq!(left.hunks.len(), 1, "the first hunk stays unstaged");

    let region = file_index(&second.unstaged, "region.txt");
    let patch = PatchBuilder::new(&second.unstaged)
        .region(region, 0, 2..3, false)
        .expect("a region");
    apply(patch, ApplyArgs::stage());
    let staged = git_ok(&dir, &["diff", "--cached", "--no-prefix", "--", "region.txt"]);
    assert!(
        staged.contains("-line 3\n") && !staged.contains("+line 3 changed"),
        "{staged}"
    );

    let third = read(&engine, &repo);
    let renamed = file_index(&third.staged, "new name.txt");
    let patch = PatchBuilder::new(&third.staged)
        .hunk(renamed, 0, true)
        .expect("the rename's hunk");
    apply(patch, ApplyArgs::unstage());
    let staged = git_ok(
        &dir,
        &[
            "diff",
            "--cached",
            "--no-prefix",
            "-M",
            "--",
            "new name.txt",
            "old.txt",
        ],
    );
    assert!(
        staged.contains("rename from old.txt") && !staged.contains("+new 3"),
        "{staged}"
    );

    // A new file's hunk keeps its `--- /dev/null` header: unstaging it leaves the file untracked.
    let fourth = read(&engine, &repo);
    let added = file_index(&fourth.staged, "added.txt");
    let patch = PatchBuilder::new(&fourth.staged)
        .hunk(added, 0, true)
        .expect("the new file's hunk");
    apply(patch, ApplyArgs::unstage());
    assert_eq!(
        git_ok(&dir, &["status", "--porcelain", "--", "added.txt"]),
        "?? added.txt\n"
    );

    let refused =
        engine.rt.block_on(repo.write(
            WriteOp::apply(Bytes::from_static(b"not a patch\n"), ApplyArgs::stage()).expect("an apply"),
        ));
    assert!(matches!(refused, Err(GitError::Failed { .. })), "{refused:?}");
}
