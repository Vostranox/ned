// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::process::{Command, Output};

#[cfg(test)]
#[path = "../src/testdir.rs"]
mod testdir;
use testdir::TestDir;

fn workspace() -> TestDir {
    let dir = TestDir::new("tracked");
    dir.write(&dir.path().join("Cargo.toml"), "");
    dir.write(&dir.path().join("xtask/Cargo.toml"), "");
    dir.write(
        &dir.path().join("xtask/data/tracked.txt"),
        include_str!("../data/tracked.txt"),
    );
    dir.write(&dir.path().join(".gitignore"), include_str!("../../.gitignore"));
    dir
}

fn tracked(dir: &TestDir) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("tracked")
        .current_dir(dir.path())
        .env_remove("CARGO_MANIFEST_DIR")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
}

#[test]
fn checks_the_index_and_unignored_files_at_both_levels() {
    let dir = workspace();
    dir.git(&["init", "-q"]);
    // The developer's global ignore rules would change which files count as untracked.
    let excludes = dir.path().join(".git/no-global-excludes");
    dir.write(&excludes, "");
    dir.git(&["config", "core.excludesFile", &excludes.display().to_string()]);
    for path in [
        "README.md",
        "docs/guides/new.md",
        "docs/plugins/hello.md",
        "target/debug/xtask",
        "tests/perf/results/run.json",
        "tests/golden/png/demo/a.diff.png",
    ] {
        dir.write(&dir.path().join(path), "");
    }
    dir.git(&["add", "README.md", "docs"]);
    dir.write(&dir.path().join(".git/info/exclude"), "/PLAN.md\n");
    dir.write(&dir.path().join("PLAN.md"), "");
    let clean = tracked(&dir).unwrap();
    assert!(clean.status.success(), "{clean:?}");

    dir.write(&dir.path().join("private notes.md"), "");
    dir.write(&dir.path().join("docs/design/notes.md"), "");
    dir.git(&["add", "private notes.md", "docs/design/notes.md"]);
    dir.write(&dir.path().join("untracked.md"), "");
    dir.write(&dir.path().join("docs/guides-old/draft.md"), "");
    let out = tracked(&dir).unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let report = String::from_utf8(out.stdout).unwrap();
    assert!(report.contains("4 problem(s)"), "{report}");
    for path in [
        "private notes.md",
        "docs/design/notes.md",
        "untracked.md",
        "docs/guides-old/draft.md",
    ] {
        assert!(report.contains(path), "{report}");
    }
}
