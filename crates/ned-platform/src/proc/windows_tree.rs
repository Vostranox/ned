// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Find a Windows pseudoconsole's foreground job in a Toolhelp process snapshot.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use super::{JOB_MEMBERS, Pid};

#[derive(Clone, Debug)]
pub(super) struct Entry {
    pub(super) pid: Pid,
    pub(super) parent: Pid,
    pub(super) name: OsString,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Foreground {
    pub(crate) shell: Pid,
    /// The path from the shell's child to its newest live command, console helpers left out. Its first
    /// PID remains stable while an agent runs tools. Empty at a bare prompt.
    pub(crate) branch: Vec<Pid>,
}

/// Console servers and I/O relays, which can outlive a command. They are never the command the user
/// runs, but their children can be.
pub(super) fn console_helper(name: &OsStr) -> bool {
    [
        "conhost.exe",
        "OpenConsole.exe",
        "winpty-agent.exe",
        "cygwin-console-helper.exe",
        "wslhost.exe",
        "wslrelay.exe",
    ]
    .iter()
    .any(|helper| name.eq_ignore_ascii_case(helper))
}

/// Git's bin/bash.exe starts usr/bin/bash.exe, and the System32 WSL launcher can start packaged WSL.
/// That direct child is the terminal's own shell. A second interactive shell still counts as a command.
fn forwards_to(leader: &Entry, child: &Entry, exe: &impl Fn(Pid) -> Option<PathBuf>) -> bool {
    let name = &leader.name;
    if child.parent != leader.pid || !name.eq_ignore_ascii_case(&child.name) {
        return false;
    }
    let wsl = name.eq_ignore_ascii_case("wsl.exe");
    if !wsl && !name.eq_ignore_ascii_case("bash.exe") && !name.eq_ignore_ascii_case("sh.exe") {
        return false;
    }
    let (Some(launcher), Some(shell)) = (exe(leader.pid), exe(child.pid)) else {
        return false;
    };
    let Some(dir) = launcher.parent() else {
        return false;
    };
    if wsl {
        return dir
            .file_name()
            .is_some_and(|dir| dir.eq_ignore_ascii_case("System32"))
            && !launcher.as_os_str().eq_ignore_ascii_case(shell.as_os_str());
    }
    dir.file_name().is_some_and(|dir| dir.eq_ignore_ascii_case("bin"))
        && dir.parent().is_some_and(|git| {
            git.join("usr")
                .join("bin")
                .join(name)
                .as_os_str()
                .eq_ignore_ascii_case(shell.as_os_str())
        })
}

const MAX_NODES: usize = 4 * JOB_MEMBERS;

struct Node {
    pid: Pid,
    start: u64,
    /// Its parent's index in the walk.
    parent: usize,
    depth: usize,
    command: bool,
}

/// A child older than its apparent parent indicates PID reuse. Prefer deeper commands
/// when start times tie.
pub(super) fn foreground(
    root: Pid,
    snapshot: &[Entry],
    started: impl Fn(Pid) -> Option<u64>,
    exe: impl Fn(Pid) -> Option<PathBuf>,
) -> Option<Foreground> {
    let root_start = started(root)?;
    let leader = snapshot.iter().find(|entry| entry.pid == root);
    let mut shell = root;
    let mut tree = vec![Node {
        pid: root,
        start: root_start,
        parent: 0,
        depth: 0,
        command: false,
    }];
    let mut next = 0;
    while next < tree.len() && tree.len() < MAX_NODES {
        let (parent, parent_start, depth) = (tree[next].pid, tree[next].start, tree[next].depth);
        for child in snapshot.iter().filter(|entry| entry.parent == parent) {
            if tree.len() >= MAX_NODES {
                break;
            }
            if tree.iter().any(|node| node.pid == child.pid) {
                continue;
            }
            let Some(start) = started(child.pid).filter(|&t| t >= parent_start) else {
                continue;
            };
            let forwarded = next == 0 && leader.is_some_and(|leader| forwards_to(leader, child, &exe));
            if forwarded {
                shell = child.pid;
            }
            tree.push(Node {
                pid: child.pid,
                start,
                parent: next,
                depth: depth + 1,
                command: !forwarded && !console_helper(&child.name),
            });
        }
        next += 1;
    }
    let newest = tree
        .iter()
        .enumerate()
        .filter(|(_, node)| node.command)
        .max_by_key(|(_, node)| (node.start, node.depth, node.pid))
        .map(|(at, _)| at);
    let mut branch = Vec::new();
    let mut at = newest.unwrap_or(0);
    while at != 0 {
        let node = &tree[at];
        if node.command {
            branch.push(node.pid);
        }
        at = node.parent;
    }
    branch.reverse();
    Some(Foreground { shell, branch })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn entry(pid: Pid, parent: Pid, name: &str) -> Entry {
        Entry {
            pid,
            parent,
            name: OsString::from(name.rsplit('/').next().unwrap_or(name)),
        }
    }

    fn inspect(rows: &[(Pid, Pid, &str, Option<u64>)]) -> Foreground {
        let path = |name: &str| {
            let path = crate::test_tools::abs(name);
            Path::new(&path).components().collect::<PathBuf>()
        };
        let entries: Vec<_> = rows
            .iter()
            .map(|&(pid, parent, image, _)| entry(pid, parent, image))
            .collect();
        let row = |pid| rows.iter().find(|row| row.0 == pid);
        foreground(1, &entries, |pid| row(pid)?.3, |pid| Some(path(row(pid)?.2)))
            .expect("the terminal leader is alive")
    }

    #[test]
    fn a_tool_child_preserves_its_launcher_and_pid_reuse_breaks_the_chain() {
        let entries = [(20, 10), (25, 10), (30, 20), (40, 30), (50, 25), (60, 50)]
            .map(|(pid, parent)| entry(pid, parent, "tool.exe"));
        let started = |pid| {
            Some(match pid {
                25 => 22,
                50 => 15, // This child of an earlier process 25 predates its current parent.
                _ => u64::from(pid),
            })
        };
        let job = foreground(10, &entries, started, |_| None).map(|fg| fg.branch);
        assert_eq!(job, Some(vec![20, 30, 40]));
    }

    #[test]
    fn the_newest_live_command_wins_even_if_a_pid_has_been_reused() {
        let mut tree = vec![
            (1, 0, "bash.exe", Some(20)),
            (2, 1, "old.exe", Some(10)),
            (3, 2, "unrelated.exe", Some(100)),
            (4, 1, "exited.exe", None),
            (8, 1, "node.exe", Some(25)),
            (6, 8, "codex.exe", Some(25)),
        ];
        assert_eq!(inspect(&tree).branch, vec![8, 6], "deeper when start times tie");
        tree.push((7, 1, "ssh.exe", Some(30)));
        assert_eq!(inspect(&tree).branch, vec![7], "a newer job at the prompt");
    }
}
