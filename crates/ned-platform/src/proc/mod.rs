// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Process spawning, inspection and job control.

#[cfg(all(unix, feature = "test-hooks"))]
mod fds;
#[cfg(target_os = "linux")]
pub mod inspect_linux;
#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "libproc and sysctl(3) have no safe wrapper")]
pub mod inspect_macos;
#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "Toolhelp snapshots, OpenProcess and NtQueryInformationProcess have no safe wrapper"
)]
pub mod inspect_windows;
pub mod opener;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod posix_spawn;
pub mod procargs2;
pub mod reap;
pub mod registry;
pub mod share_drive;
pub mod signal;
pub mod spawn;
pub mod spawner;
#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "CreateProcessW, Job Objects, ConPTY and console events have no safe wrapper"
)]
pub(crate) mod windows;
#[cfg(any(windows, test))]
mod windows_tree;
#[cfg(feature = "test-hooks")]
pub mod wire;

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

/// Installs the editor as a cooperative interrupt sender on Windows. A sender exits before editor startup.
pub fn install_interrupt_sender() {
    #[cfg(windows)]
    windows::interrupt_sender(&["--git-interrupt"]);
}

pub use reap::zombie_children;

/// On macOS launchd adopts orphans. Group signals still reach those that stay in the job's group.
pub const ADOPTS_ORPHANS: bool = cfg!(target_os = "linux");
pub use registry::is_registered;
pub use signal::{Group, GroupSignal, Termination, TerminationSignal, die_of};
pub use spawn::{
    CLIENT_WAITS_ENV, CONTROL_C_EXIT, Child, ChildIo, JOB_KILLED_EXIT, PipeSetup, ProcessExit,
    RESTART_VARIABLES, RESTART_WAITER_ENV, Session, SpawnCommand, Stderr, adopt_restart_role, depends_on_cwd,
    find_program, replace_process,
};
pub use spawner::{SpawnIo, Spawner};

/// The host's byte limit for arguments and environment together. On Linux this depends on
/// the current stack limit. Windows has a separate limit on the quoted command line.
#[cfg_attr(unix, allow(unsafe_code, reason = "sysconf(3)"))]
pub fn posix_arg_max() -> Option<usize> {
    #[cfg(unix)]
    {
        // SAFETY: sysconf reads the system configuration and takes no pointers.
        usize::try_from(unsafe { libc::sysconf(libc::_SC_ARG_MAX) }).ok()
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Establishes crash cleanup before the editor starts any workers or child processes.
pub fn contain_editor() -> io::Result<()> {
    #[cfg(windows)]
    windows::contain_editor()?;
    Ok(())
}

pub type Pid = u32;

/// A process from a system snapshot, including processes that deny further inspection.
#[derive(Debug)]
pub struct ProcessEntry {
    pub pid: Pid,
    /// Windows records the parent PID at creation. It may already have been reused.
    pub parent: Pid,
    pub image: String,
    pub user: Option<String>,
    /// Creation time when readable, for verifying that the process still owns its PID.
    pub start: Option<u64>,
    pub cpu_time: Option<std::time::Duration>,
    pub command_line: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowsProcessAction {
    /// Ask its top-level windows to close.
    End,
    Kill,
}

impl WindowsProcessAction {
    pub fn send_to(self, pid: Pid, start: Option<u64>) -> io::Result<()> {
        #[cfg(windows)]
        {
            // Holding the verified process handle keeps Windows from recycling the PID during the action.
            let process = inspect_windows::open_for_query(pid)?;
            if start.is_none() || inspect_windows::created(&process) != start {
                return Err(io::Error::other(
                    "the selected process is gone or its identity cannot be verified",
                ));
            }
            match self {
                Self::End => {
                    let closed =
                        crate::desktop_windows::for_process(pid, crate::desktop_windows::post_close)?;
                    if closed == 0 {
                        return Err(io::Error::other(
                            "no top-level window to close. Use process.kill_hard to kill it",
                        ));
                    }
                    Ok(())
                }
                Self::Kill => windows::Process::open(pid)?.terminate(),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (pid, start);
            Err(io::ErrorKind::Unsupported.into())
        }
    }
}

/// The process to follow or signal for a member of a foreground job. A POSIX job owns
/// its process group. In a pseudoconsole, a shell-launched member has its own PID.
pub fn job_target(group: Pid, member: Pid) -> Pid {
    if cfg!(windows) { member } else { group }
}

/// Inspection can block. Keep it off the core and UI threads. `None` covers inaccessible
/// processes as well as processes that have exited.
pub trait ProcessInspector: Send + Sync {
    /// Visits a native process snapshot until `visit` returns false.
    fn visit_processes(&self, _visit: &mut dyn FnMut(ProcessEntry) -> bool) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// On Windows, use the newest command under the shell or the shell's own PID at a prompt.
    fn foreground_group(&self, leader: Pid) -> Option<Pid>;

    /// Include the launcher on a pseudoconsole because the newest descendant may be an agent's tool.
    fn foreground_job(&self, leader: Pid) -> Option<(Pid, Vec<Pid>)> {
        let group = self.foreground_group(leader)?;
        Some((group, self.job_members(leader, group)))
    }

    fn argv(&self, pid: Pid) -> Option<Vec<OsString>>;

    fn cwd(&self, pid: Pid) -> Option<PathBuf>;

    fn exe(&self, pid: Pid) -> Option<PathBuf>;

    fn parent(&self, pid: Pid) -> Option<Pid>;

    /// A token that changes when `pid` is reused (its start time).
    fn start_token(&self, pid: Pid) -> Option<u64>;

    /// Return the leader first when found. Start at `root` to include siblings in a pipeline.
    /// On Windows, fall back to `pgid` alone if there is no Job Object.
    fn job_members(&self, root: Pid, pgid: Pid) -> Vec<Pid> {
        let _ = root;
        vec![pgid]
    }

    /// Linux and macOS report the initial environment. macOS hides it for platform binaries
    /// even from their parent. Windows reads the process's environment block.
    fn environ_var(&self, pid: Pid, name: &str) -> Option<OsString> {
        let _ = (pid, name);
        None
    }
}

/// The most processes [`ProcessInspector::job_members`] returns. The walk can examine more candidates.
pub const JOB_MEMBERS: usize = 64;

#[derive(Clone, Copy, Debug, Default)]
pub struct NullInspector;

impl ProcessInspector for NullInspector {
    fn foreground_group(&self, _leader: Pid) -> Option<Pid> {
        None
    }

    fn argv(&self, _pid: Pid) -> Option<Vec<OsString>> {
        None
    }

    fn cwd(&self, _pid: Pid) -> Option<PathBuf> {
        None
    }

    fn exe(&self, _pid: Pid) -> Option<PathBuf> {
        None
    }

    fn parent(&self, _pid: Pid) -> Option<Pid> {
        None
    }

    fn start_token(&self, _pid: Pid) -> Option<u64> {
        None
    }
}

pub fn inspector() -> Arc<dyn ProcessInspector> {
    #[cfg(target_os = "linux")]
    {
        Arc::new(inspect_linux::LinuxInspector)
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(inspect_macos::MacInspector)
    }
    #[cfg(windows)]
    {
        Arc::new(inspect_windows::WindowsInspector)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Arc::new(NullInspector)
    }
}

/// A terminal's commands can have their own groups. Scan the session on a blocking worker.
/// Linux includes zombies. macOS omits them. An empty result can mean inspection failed.
pub fn session_groups(sid: Pid) -> Vec<Pid> {
    #[cfg(target_os = "linux")]
    {
        inspect_linux::session_groups(sid)
    }
    #[cfg(target_os = "macos")]
    {
        inspect_macos::session_groups(sid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = sid;
        Vec::new()
    }
}
