// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Linked worktrees share refs and objects but each has its own index and `HEAD`.

use std::path::PathBuf;

use crate::cli::{GitOutput, Invocation};
use crate::error::GitError;
use crate::repo::ReadQuery;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub head: Option<String>,
    /// Its branch (`refs/heads/x`), unless detached.
    pub branch: Option<String>,
    /// In a bare repository the first record describes the repository itself.
    pub bare: bool,
    pub detached: bool,
    pub locked: Option<String>,
    pub prunable: Option<String>,
}

/// `worktree list --porcelain -z` separates worktrees with an empty record.
pub fn parse(out: &[u8]) -> Result<Vec<WorktreeInfo>, GitError> {
    let mut worktrees = Vec::new();
    let mut current: Option<WorktreeInfo> = None;
    for record in out.split(|&b| b == 0) {
        if record.is_empty() {
            worktrees.extend(current.take());
            continue;
        }
        let worktree = current.get_or_insert_with(WorktreeInfo::default);
        if let Some(path) = record.strip_prefix(b"worktree ") {
            worktree.path = gix::path::from_byte_slice(path)
                .map_err(|_| {
                    GitError::parse(
                        "worktree list",
                        "Cannot represent the worktree path on this platform",
                    )
                })?
                .to_path_buf();
            continue;
        }
        let text = String::from_utf8_lossy(record);
        let (key, value) = text.split_once(' ').unwrap_or((&text, ""));
        match key {
            "HEAD" => worktree.head = Some(value.to_owned()),
            "branch" => worktree.branch = Some(value.to_owned()),
            "bare" => worktree.bare = true,
            "detached" => worktree.detached = true,
            "locked" => worktree.locked = Some(value.to_owned()),
            "prunable" => worktree.prunable = Some(value.to_owned()),
            _ => {}
        }
    }
    worktrees.extend(current);
    Ok(worktrees)
}

/// Whether git takes `name` for a new branch, by the rules of `git check-ref-format --branch`.
pub fn valid_branch_name(name: &str) -> bool {
    let full = format!("refs/heads/{name}");
    !name.starts_with('-') && gix::validate::reference::branch_name(full.as_str().into()).is_ok()
}

/// A remote can already contain a ref that Git would refuse as a new local branch name.
pub fn valid_branch_ref(full: &str) -> bool {
    full.starts_with("refs/heads/") && gix::validate::reference::name(full.into()).is_ok()
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WorktreesQuery;

impl ReadQuery for WorktreesQuery {
    type Output = Vec<WorktreeInfo>;

    fn invocation(&self) -> Invocation {
        Invocation::read(["worktree", "list", "--porcelain", "-z"])
    }

    fn parse(self, out: GitOutput) -> Result<Vec<WorktreeInfo>, GitError> {
        parse(&out.checked("worktree list")?.stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_lists_parse() -> Result<(), GitError> {
        let out = b"worktree /src/repo\0HEAD aaaa\0branch refs/heads/main\0\0\
                    worktree /wt/agent team\n2\0HEAD bbbb\0detached\0locked agent run\0\0";
        let worktrees = parse(out)?;
        assert_eq!(worktrees.len(), 2);
        assert_eq!(worktrees[0].branch.as_deref(), Some("refs/heads/main"));
        assert!(worktrees[1].detached);
        assert_eq!(worktrees[1].locked.as_deref(), Some("agent run"));
        assert_eq!(worktrees[1].path, PathBuf::from("/wt/agent team\n2"));
        assert!(parse(b"")?.is_empty());
        Ok(())
    }

    #[test]
    fn branch_names_follow_gits_rules() {
        assert!(valid_branch_ref("refs/heads/-x"));
        assert!(valid_branch_ref("refs/heads/HEAD"));
        assert!(!valid_branch_ref("refs/heads/+topic:refs/heads/saved"));
        for name in ["topic", "feature/x", "@", "ünï", "a.b"] {
            assert!(valid_branch_name(name), "{name}");
        }
        for name in [
            "", "a b", "-x", "HEAD", "@{-1}", "a..b", ".a", "a/.b", "a.lock", "a/", "a//b", "a~1", "a:b",
            "a\\b",
        ] {
            assert!(!valid_branch_name(name), "{name}");
        }
    }
}
