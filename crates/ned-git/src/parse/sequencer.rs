// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Read Git's sequencer state from the worktree's git directory.
//! [`read`] blocks on files, so run it on the CPU pool's I/O class.

use std::fs;
use std::io;
use std::path::Path;

use ned_base::CancelToken;

use crate::error::GitError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SequenceKind {
    /// The merge backend's todo list also counts as interactive.
    Rebase {
        interactive: bool,
    },
    Am,
    CherryPick,
    Revert,
    Merge,
    Bisect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sequence {
    pub kind: SequenceKind,
    /// The branch being rebased (`refs/heads/feature`), when not detached.
    pub head_name: Option<String>,
    pub onto: Option<String>,
    pub stopped: Option<String>,
    pub todo: Vec<TodoLine>,
    pub done: Vec<TodoLine>,
    pub heads: Vec<String>,
    pub autostash: Option<String>,
    /// For `am` and a rebase with the apply backend: the patch being applied and the number of patches.
    pub patches: Option<(u32, u32)>,
    /// The refresh fills in `onto..HEAD` newest first, plus `onto_commit` and `stopped_commit`.
    pub rewritten: Vec<SequenceCommit>,
    pub onto_commit: Option<SequenceCommit>,
    pub stopped_commit: Option<SequenceCommit>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SequenceCommit {
    pub oid: String,
    pub abbrev: String,
    pub subject: String,
}

impl SequenceCommit {
    pub const FORMAT: &'static str = "--format=%H%x00%h%x00%s";

    pub fn parse(out: &[u8]) -> Vec<SequenceCommit> {
        String::from_utf8_lossy(out)
            .lines()
            .filter_map(|line| {
                let mut fields = line.splitn(3, '\0');
                Some(SequenceCommit {
                    oid: fields.next()?.to_owned(),
                    abbrev: fields.next()?.to_owned(),
                    subject: fields.next().unwrap_or_default().to_owned(),
                })
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodoLine {
    /// The command as written (`pick`, `p`, `exec`, `merge` …).
    pub action: String,
    pub oid: Option<String>,
    /// The subject without Git's separator, an `exec` command, or a label.
    pub rest: String,
}

impl TodoLine {
    /// The command's long name (`p` → `pick`).
    pub fn command(&self) -> &str {
        long_command(&self.action)
    }
}

fn long_command(action: &str) -> &str {
    match action {
        "p" => "pick",
        "r" => "reword",
        "e" => "edit",
        "s" => "squash",
        "f" => "fixup",
        "x" => "exec",
        "b" => "break",
        "d" => "drop",
        "l" => "label",
        "t" => "reset",
        "m" => "merge",
        "u" => "update-ref",
        other => other,
    }
}

/// Labels live under refs/rewritten, whereas update-ref takes a full ref.
pub fn todo_target<'a>(action: &str, target: &'a str) -> Option<&'a str> {
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    let name = match action {
        "label" if target == "#" => return None,
        "label" => format!("refs/rewritten/{target}"),
        "update-ref" if target.starts_with("refs/") => target.to_owned(),
        "update-ref" => return None,
        _ => return Some(target),
    };
    gix::validate::reference::name(name.as_str().into()).ok()?;
    Some(target)
}

/// Only Git's todo commands are steps. The prefix of the help text is configurable.
pub fn parse_todo(text: &str) -> Vec<TodoLine> {
    text.lines().map(str::trim).filter_map(todo_line).collect()
}

pub fn todo_line(line: &str) -> Option<TodoLine> {
    let (action, rest) = line.split_once([' ', '\t']).unwrap_or((line, ""));
    let rest = rest.trim_start();
    let (oid, rest) = match long_command(action) {
        "pick" | "reword" | "edit" | "squash" | "fixup" | "drop" | "revert" => {
            // `fixup` can put `-C` or `-c` before the commit.
            let rest = rest
                .strip_prefix("-C ")
                .or_else(|| rest.strip_prefix("-c "))
                .unwrap_or(rest);
            let (oid, subject) = rest.split_once([' ', '\t']).unwrap_or((rest, ""));
            let subject = subject.strip_prefix("# ").unwrap_or(subject);
            (Some(oid.to_owned()), subject.to_owned())
        }
        "merge" => merge_line(rest),
        "break" | "exec" | "label" | "noop" | "reset" | "update-ref" => (None, rest.to_owned()),
        _ => return None,
    };
    Some(TodoLine {
        action: action.to_owned(),
        oid,
        rest,
    })
}

/// `merge [-C <commit> | -c <commit>] <label> [# <oneline>]`.
fn merge_line(rest: &str) -> (Option<String>, String) {
    match rest.strip_prefix("-C ").or_else(|| rest.strip_prefix("-c ")) {
        Some(after) => {
            let (oid, label) = after.split_once(' ').unwrap_or((after, ""));
            (Some(oid.to_owned()), label.to_owned())
        }
        None => (None, rest.to_owned()),
    }
}

pub fn read(git_dir: &Path, cancel: &CancelToken) -> Result<Option<Sequence>, GitError> {
    let file = |name: &str| read_file(&git_dir.join(name), cancel);
    cancel.check()?;
    let rebase_merge = git_dir.join("rebase-merge");
    if rebase_merge.is_dir() {
        let dir = |name: &str| read_file(&rebase_merge.join(name), cancel);
        let exists = |name: &str| {
            cancel.check()?;
            Ok::<_, GitError>(rebase_merge.join(name).exists())
        };
        return Ok(Some(Sequence {
            kind: SequenceKind::Rebase {
                interactive: exists("interactive")? || exists("git-rebase-todo")?,
            },
            head_name: dir("head-name")?.and_then(head_name),
            onto: dir("onto")?.and_then(object_name),
            stopped: dir("stopped-sha")?.and_then(object_name),
            todo: dir("git-rebase-todo")?
                .map(|t| parse_todo(&t))
                .unwrap_or_default(),
            done: dir("done")?.map(|t| parse_todo(&t)).unwrap_or_default(),
            heads: Vec::new(),
            autostash: dir("autostash")?.and_then(object_name),
            patches: None,
            rewritten: Vec::new(),
            onto_commit: None,
            stopped_commit: None,
        }));
    }
    cancel.check()?;
    let rebase_apply = git_dir.join("rebase-apply");
    if rebase_apply.is_dir() {
        return apply_sequence(&rebase_apply, cancel).map(Some);
    }
    for (name, kind) in [
        ("CHERRY_PICK_HEAD", SequenceKind::CherryPick),
        ("REVERT_HEAD", SequenceKind::Revert),
        ("MERGE_HEAD", SequenceKind::Merge),
    ] {
        if let Some(heads) = file(name)? {
            return Ok(Some(Sequence {
                todo: file("sequencer/todo")?
                    .map(|t| parse_todo(&t))
                    .unwrap_or_default(),
                heads: heads
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(str::to_owned)
                    .collect(),
                ..Sequence::new(kind)
            }));
        }
    }
    if let Some(todo) = file("sequencer/todo")? {
        // A multi-commit cherry-pick or revert between its commits.
        let todo = parse_todo(&todo);
        let kind = match todo.first().map(TodoLine::command) {
            Some("revert") => SequenceKind::Revert,
            _ => SequenceKind::CherryPick,
        };
        return Ok(Some(Sequence {
            todo,
            ..Sequence::new(kind)
        }));
    }
    cancel.check()?;
    if git_dir.join("BISECT_LOG").exists() {
        return Ok(Some(Sequence::new(SequenceKind::Bisect)));
    }
    Ok(None)
}

impl Sequence {
    /// A cherry-pick or revert keeps the stopped commit at the front of the todo.
    /// Rebase has already moved that line to `done`.
    pub fn remaining(&self) -> impl Iterator<Item = &TodoLine> {
        let stopped = matches!(self.kind, SequenceKind::CherryPick | SequenceKind::Revert);
        self.todo
            .iter()
            .skip(usize::from(stopped))
            .filter(|line| line.command() != "drop")
    }

    fn new(kind: SequenceKind) -> Self {
        Self {
            kind,
            head_name: None,
            onto: None,
            stopped: None,
            todo: Vec::new(),
            done: Vec::new(),
            heads: Vec::new(),
            autostash: None,
            patches: None,
            rewritten: Vec::new(),
            onto_commit: None,
            stopped_commit: None,
        }
    }
}

/// `git am` and the rebase apply backend share `rebase-apply/`.
fn apply_sequence(dir: &Path, cancel: &CancelToken) -> Result<Sequence, GitError> {
    let file = |name: &str| read_file(&dir.join(name), cancel);
    let number = |text: Option<String>| text.and_then(|t| t.trim().parse().ok());
    let patches = match (number(file("next")?), number(file("last")?)) {
        (Some(next), Some(last)) => Some((next, last)),
        _ => None,
    };
    cancel.check()?;
    let kind = if dir.join("applying").exists() {
        SequenceKind::Am
    } else {
        SequenceKind::Rebase { interactive: false }
    };
    Ok(Sequence {
        head_name: file("head-name")?.and_then(head_name),
        onto: file("onto")?.and_then(object_name),
        autostash: file("autostash")?.and_then(object_name),
        patches,
        ..Sequence::new(kind)
    })
}

fn head_name(text: String) -> Option<String> {
    let name = first_line(text);
    (name != "detached HEAD").then_some(name)
}

/// Only pass hexadecimal object names from state files to Git.
/// An untrusted state file could supply a Git option instead of an object ID.
fn object_name(text: String) -> Option<String> {
    let name = first_line(text);
    (!name.is_empty() && name.bytes().all(|b| b.is_ascii_hexdigit())).then_some(name)
}

fn first_line(text: String) -> String {
    text.lines().next().unwrap_or_default().trim().to_owned()
}

fn read_file(path: &Path, cancel: &CancelToken) -> Result<Option<String>, GitError> {
    cancel.check()?;
    match fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(err) if err.kind() == io::ErrorKind::NotFound || err.kind() == io::ErrorKind::NotADirectory => {
            Ok(None)
        }
        Err(err) => Err(GitError::io(path, &err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todo_lists_parse_with_their_commits() {
        let todo = parse_todo(
            "pick 1a2b3c First\n# a comment\n\nf -C 4d5e6f Fixup\nexec make test\nmerge -C 7a8b9c topic # Merge topic\nlabel onto\n",
        );
        assert_eq!(todo.len(), 5);
        assert_eq!(
            (todo[0].command(), todo[0].oid.as_deref(), todo[0].rest.as_str()),
            ("pick", Some("1a2b3c"), "First")
        );
        assert_eq!(
            (todo[1].command(), todo[1].oid.as_deref()),
            ("fixup", Some("4d5e6f"))
        );
        assert_eq!(
            (todo[2].command(), todo[2].oid.as_deref(), todo[2].rest.as_str()),
            ("exec", None, "make test")
        );
        assert_eq!(todo[3].oid.as_deref(), Some("7a8b9c"));
        assert_eq!(todo[4].rest, "onto");
    }

    #[test]
    fn rebase_targets_follow_gits_ref_syntax() {
        assert_eq!(todo_target("update-ref", "old"), None);
        assert_eq!(
            todo_target("update-ref", "refs/heads/a/b"),
            Some("refs/heads/a/b")
        );
        assert_eq!(todo_target("update-ref", "refs/tags/v1"), Some("refs/tags/v1"));
        for name in ["-", "HEAD", "topic/one"] {
            assert_eq!(todo_target("label", name), Some(name));
        }
        for name in ["#", "my label", "bad..name"] {
            assert_eq!(todo_target("label", name), None);
        }
    }

    #[test]
    fn state_files_tell_the_sequence() {
        let read = |dir: &Path| read(dir, &CancelToken::never());
        let dir = std::env::temp_dir().join(format!("ned-git-sequencer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("rebase-merge")).unwrap();
        assert_eq!(read(&dir.join("missing")).unwrap(), None);
        fs::write(dir.join("rebase-merge/head-name"), "refs/heads/feature\n").unwrap();
        fs::write(dir.join("rebase-merge/onto"), "abc\n").unwrap();
        fs::write(
            dir.join("rebase-merge/git-rebase-todo"),
            "pick 111 One\npick 222 Two\n",
        )
        .unwrap();
        fs::write(dir.join("rebase-merge/done"), "pick 000 Zero\n").unwrap();
        let rebase = read(&dir).unwrap().unwrap();
        assert_eq!(rebase.kind, SequenceKind::Rebase { interactive: true });
        assert_eq!(rebase.head_name.as_deref(), Some("refs/heads/feature"));
        assert_eq!((rebase.todo.len(), rebase.done.len()), (2, 1));
        assert_eq!(rebase.onto.as_deref(), Some("abc"));
        for name in ["onto", "stopped-sha", "autostash"] {
            fs::write(dir.join("rebase-merge").join(name), "--output=x\n").unwrap();
        }
        let rebase = read(&dir).unwrap().unwrap();
        assert_eq!(
            (rebase.onto, rebase.stopped, rebase.autostash),
            (None, None, None)
        );
        fs::remove_dir_all(dir.join("rebase-merge")).unwrap();
        fs::create_dir(dir.join("rebase-apply")).unwrap();
        fs::write(dir.join("rebase-apply/head-name"), "detached HEAD\n").unwrap();
        assert_eq!(read(&dir).unwrap().unwrap().head_name, None);
        fs::remove_dir_all(dir.join("rebase-apply")).unwrap();
        fs::write(dir.join("MERGE_HEAD"), "aaa\nbbb\n").unwrap();
        let merge = read(&dir).unwrap().unwrap();
        assert_eq!((merge.kind, merge.heads.len()), (SequenceKind::Merge, 2));
        fs::remove_file(dir.join("MERGE_HEAD")).unwrap();
        fs::write(dir.join("BISECT_LOG"), "").unwrap();
        assert_eq!(read(&dir).unwrap().map(|s| s.kind), Some(SequenceKind::Bisect));
        fs::remove_dir_all(&dir).unwrap();
    }
}
