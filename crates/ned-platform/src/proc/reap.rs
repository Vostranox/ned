// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Linux gives adopted orphans to the subreaper's main thread. Also scan the spawner's children.
//! Never use `waitpid(-1)` or reap registered children or ned's own group. Other waiters
//! need those exit statuses, even at the cost of leaving an orphan zombie until exit.

use std::io;

use super::Pid;

pub(crate) fn become_subreaper() -> io::Result<()> {
    imp::become_subreaper()
}

/// Run between spawns on the spawner thread so registration cannot race reaping.
pub(crate) fn reap_orphans(spawner: Pid) {
    imp::reap_orphans(spawner);
}

/// Unregistered zombies outside ned's group across all threads. An empty list can also
/// mean the platform cannot report them.
pub fn zombie_children() -> Vec<Pid> {
    imp::zombie_children()
}

pub(crate) fn current_tid() -> Pid {
    imp::current_tid()
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "prctl(2), gettid(2), getpgrp(2) and waitpid(2)")]
mod imp {
    use std::io;

    use super::Pid;
    use crate::proc::inspect_linux::{children, children_of_thread, stat};
    use crate::proc::registry;

    pub(super) fn become_subreaper() -> io::Result<()> {
        // SAFETY: prctl(2) with PR_SET_CHILD_SUBREAPER takes an integer flag and touches no memory of ours.
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) fn reap_orphans(spawner: Pid) {
        let main = std::process::id();
        let own = own_group();
        for pid in children_of_thread(main)
            .into_iter()
            .chain(children_of_thread(spawner))
        {
            if is_orphan(pid, own) {
                reap(pid);
            }
        }
    }

    /// Direct children started with `std::process` can have a waiter but no registry entry.
    /// They normally stay in ned's group, while each job starts its own.
    fn is_orphan(pid: Pid, own: Pid) -> bool {
        !registry::is_registered(pid) && stat(pid).is_some_and(|s| s.is_zombie() && s.pgrp != own)
    }

    fn reap(pid: Pid) {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return;
        };
        let mut status = 0;
        // SAFETY: waitpid(2) on one child with WNOHANG never blocks; `status` is valid for writes. A pid that
        // is no longer our child fails with ECHILD, which is fine.
        unsafe { libc::waitpid(pid, &raw mut status, libc::WNOHANG) };
    }

    pub(super) fn zombie_children() -> Vec<Pid> {
        let own = own_group();
        children()
            .into_iter()
            .filter(|pid| is_orphan(*pid, own))
            .collect()
    }

    fn own_group() -> Pid {
        // SAFETY: getpgrp(2) has no preconditions and cannot fail.
        let group = unsafe { libc::getpgrp() };
        Pid::try_from(group).unwrap_or(0)
    }

    pub(super) fn current_tid() -> Pid {
        // SAFETY: gettid(2) has no preconditions and cannot fail.
        let tid = unsafe { libc::gettid() };
        Pid::try_from(tid).unwrap_or(0)
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::io;

    use super::Pid;

    pub(super) fn become_subreaper() -> io::Result<()> {
        Ok(())
    }

    pub(super) fn reap_orphans(_spawner: Pid) {}

    #[cfg(target_os = "macos")]
    #[allow(unsafe_code, reason = "getpid(2) and getpgrp(2)")]
    pub(super) fn zombie_children() -> Vec<Pid> {
        use crate::proc::inspect_macos::{children_of, group_and_zombie};
        use crate::proc::registry;

        // SAFETY: getpid(2) and getpgrp(2) have no preconditions and cannot fail.
        let (own, group) = unsafe { (libc::getpid(), libc::getpgrp()) };
        let (Ok(own), Ok(group)) = (Pid::try_from(own), Pid::try_from(group)) else {
            return Vec::new();
        };
        children_of(own)
            .into_iter()
            .filter(|pid| {
                !registry::is_registered(*pid)
                    && group_and_zombie(*pid).is_some_and(|(pgid, zombie)| zombie && pgid != group)
            })
            .collect()
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn zombie_children() -> Vec<Pid> {
        Vec::new()
    }

    pub(super) fn current_tid() -> Pid {
        0
    }
}
