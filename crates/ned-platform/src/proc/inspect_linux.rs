// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Read process state from `/proc` following herdr's `platform/linux.rs`.

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use super::{JOB_MEMBERS, Pid, ProcessInspector};

#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxInspector;

impl ProcessInspector for LinuxInspector {
    fn foreground_group(&self, leader: Pid) -> Option<Pid> {
        stat(leader)
            .and_then(|s| Pid::try_from(s.tpgid).ok())
            .filter(|group| *group > 0)
    }

    fn argv(&self, pid: Pid) -> Option<Vec<OsString>> {
        let raw = fs::read(proc_path(pid, "cmdline")).ok()?;
        let argv = split_cmdline(raw);
        (!argv.is_empty()).then_some(argv)
    }

    fn cwd(&self, pid: Pid) -> Option<PathBuf> {
        fs::read_link(proc_path(pid, "cwd")).ok()
    }

    fn exe(&self, pid: Pid) -> Option<PathBuf> {
        fs::read_link(proc_path(pid, "exe")).ok()
    }

    fn parent(&self, pid: Pid) -> Option<Pid> {
        stat(pid).map(|s| s.ppid).filter(|parent| *parent > 0)
    }

    fn start_token(&self, pid: Pid) -> Option<u64> {
        stat(pid).map(|s| s.start_time)
    }

    fn job_members(&self, root: Pid, pgid: Pid) -> Vec<Pid> {
        // Pipeline commands can be siblings. Start at the shell and descend only through this job.
        let mut members = Vec::new();
        let mut queue = vec![root];
        let mut next = 0;
        while next < queue.len() && members.len() < JOB_MEMBERS {
            let pid = queue[next];
            next += 1;
            let member = stat(pid).is_some_and(|s| s.pgrp == pgid);
            if member {
                members.push(pid);
            }
            if member || pid == root {
                for child in children_of(pid) {
                    if !queue.contains(&child) {
                        queue.push(child);
                    }
                }
            }
        }
        if let Some(at) = members.iter().position(|&pid| pid == pgid) {
            members[..=at].rotate_right(1);
        }
        members
    }

    fn environ_var(&self, pid: Pid, name: &str) -> Option<OsString> {
        let raw = fs::read(proc_path(pid, "environ")).ok()?;
        environ_value(&raw, name.as_bytes())
    }
}

/// Each thread has its own `children` file.
fn children_of(pid: Pid) -> Vec<Pid> {
    let Ok(tasks) = fs::read_dir(proc_path(pid, "task")) else {
        return Vec::new();
    };
    tasks
        .flatten()
        .take(JOB_MEMBERS)
        .flat_map(|task| pid_list(&task.path().join("children")))
        .collect()
}

fn pid_list(path: &Path) -> Vec<Pid> {
    fs::read_to_string(path)
        .map(|list| {
            list.split_ascii_whitespace()
                .filter_map(|pid| pid.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn environ_value(raw: &[u8], name: &[u8]) -> Option<OsString> {
    raw.split(|b| *b == 0)
        .find_map(|entry| entry.strip_prefix(name)?.strip_prefix(b"="))
        .map(|value| OsString::from_vec(value.to_vec()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stat {
    pub(crate) state: u8,
    pub(crate) ppid: Pid,
    pub(crate) pgrp: Pid,
    pub(crate) session: Pid,
    /// The foreground process group of the controlling terminal; -1 without one.
    pub(crate) tpgid: i64,
    /// When the process started, in clock ticks after boot: a new process with a reused pid has another.
    pub(crate) start_time: u64,
}

impl Stat {
    pub(crate) fn is_zombie(&self) -> bool {
        self.state == b'Z'
    }
}

pub(crate) fn stat(pid: Pid) -> Option<Stat> {
    let line = fs::read(proc_path(pid, "stat")).ok()?;
    parse_stat(&line)
}

/// Count from the last `)` because the command name can contain spaces and parentheses.
fn parse_stat(line: &[u8]) -> Option<Stat> {
    let close = line.iter().rposition(|b| *b == b')')?;
    let rest = std::str::from_utf8(line.get(close + 1..)?).ok()?;
    let mut fields = rest.split_ascii_whitespace();
    let state = *fields.next()?.as_bytes().first()?;
    let ppid = fields.next()?.parse().ok()?;
    let pgrp = fields.next()?.parse().ok()?;
    let session = fields.next()?.parse().ok()?;
    let _tty = fields.next()?;
    let tpgid = fields.next()?.parse().ok()?;
    // flags … cstime, priority, nice, num_threads, itrealvalue: 13 fields up to the start time.
    let start_time = fields.nth(13)?.parse().ok()?;
    Some(Stat {
        state,
        ppid,
        pgrp,
        session,
        tpgid,
        start_time,
    })
}

fn split_cmdline(mut raw: Vec<u8>) -> Vec<OsString> {
    if raw.last() == Some(&0) {
        raw.pop();
    }
    if raw.is_empty() {
        return Vec::new();
    }
    raw.split(|b| *b == 0)
        .map(|arg| OsString::from_vec(arg.to_vec()))
        .collect()
}

fn proc_path(pid: Pid, file: &str) -> PathBuf {
    Path::new("/proc").join(pid.to_string()).join(file)
}

/// Scans all of `/proc`, including zombies.
pub fn group_members(pgid: Pid) -> Vec<Pid> {
    processes()
        .filter(|(_, stat)| stat.pgrp == pgid)
        .map(|(pid, _)| pid)
        .collect()
}

pub fn session_groups(sid: Pid) -> Vec<Pid> {
    let mut groups = Vec::new();
    for (_, stat) in processes().filter(|(_, stat)| stat.session == sid) {
        if !groups.contains(&stat.pgrp) {
            groups.push(stat.pgrp);
        }
    }
    groups
}

fn processes() -> impl Iterator<Item = (Pid, Stat)> {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<Pid>().ok())
        .filter_map(|pid| Some((pid, stat(pid)?)))
}

pub(crate) fn children_of_thread(tid: Pid) -> Vec<Pid> {
    pid_list(
        &Path::new("/proc/self/task")
            .join(tid.to_string())
            .join("children"),
    )
}

pub(crate) fn children() -> Vec<Pid> {
    let Ok(tasks) = fs::read_dir("/proc/self/task") else {
        return Vec::new();
    };
    tasks
        .filter_map(|task| task.ok()?.file_name().to_str()?.parse::<Pid>().ok())
        .flat_map(children_of_thread)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &[u8] =
        b"4242 (a (weird) name) S 17 4242 4240 34817 4250 4194304 120 0 0 0 3 1 0 0 20 0 1 0 \
                          987654 17207296 1210 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 3 0 0 0 0 0";

    #[test]
    fn stat_lines_parse_from_the_last_parenthesis() {
        let stat = parse_stat(LINE).expect("a stat line");
        assert_eq!(
            stat,
            Stat {
                state: b'S',
                ppid: 17,
                pgrp: 4242,
                session: 4240,
                tpgid: 4250,
                start_time: 987_654,
            }
        );
        assert!(!stat.is_zombie());
        assert_eq!(parse_stat(b"12 (short"), None);
        assert_eq!(parse_stat(b"12 (x) Z 1 2 3"), None, "cut short");
    }
}
