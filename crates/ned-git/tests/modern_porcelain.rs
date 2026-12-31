// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use support::{git, git_ok, scratch};

#[test]
fn deleting_a_remote_ref_preserves_the_other_namespace() {
    let parent = scratch("delete-refs");
    let origin = parent.join("origin");
    let repo = parent.join("repo");
    git_ok(&parent, &["init", "-q", "-b", "main", "origin"]);
    git_ok(&origin, &["commit", "-q", "--allow-empty", "-m", "First"]);
    git_ok(&origin, &["branch", "feature"]);
    git_ok(&parent, &["clone", "-q", "origin", "repo"]);
    git_ok(&origin, &["tag", "feature"]);
    git_ok(&origin, &["tag", "old"]);
    let delete = |refs: &[&str]| {
        let op = ned_git::NetworkOp::delete_refs("origin", refs.iter().copied());
        let args: Vec<_> = op
            .invocation()
            .args()
            .iter()
            .map(|a| a.to_str().expect("ASCII ref"))
            .collect();
        git_ok(&repo, &args);
    };

    delete(&["refs/heads/feature"]);
    assert!(
        !git(&origin, &["show-ref", "--verify", "refs/heads/feature"])
            .status
            .success()
    );
    git_ok(&origin, &["show-ref", "--verify", "refs/tags/feature"]);

    git_ok(&origin, &["branch", "feature"]);
    delete(&["refs/tags/feature", "refs/tags/old"]);
    assert!(git_ok(&origin, &["tag", "--list"]).is_empty());
    git_ok(&origin, &["show-ref", "--verify", "refs/heads/feature"]);
}
