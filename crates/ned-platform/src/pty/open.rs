// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The `ned-spawn` thread opens a pseudo-terminal and starts a job on it.
//! On Unix the job leads its own session and process group (pid = pgid = sid).
//! On Darwin the session itself holds the controlling terminal open until it ends.

use std::io;

use super::PtySize;
use crate::proc::spawn::{Child, Resolved, SpawnCommand};

/// On Windows this controls job membership and hang-up behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PtyUse {
    Command,
    Terminal,
    Shell,
}

pub(crate) fn spawn_pty(
    cmd: &SpawnCommand,
    resolved: &Resolved,
    size: PtySize,
    used: PtyUse,
) -> io::Result<Child> {
    imp::spawn_pty(cmd, resolved, size, used)
}

#[cfg(unix)]
#[allow(unsafe_code, reason = "fcntl(2) F_DUPFD_CLOEXEC")]
mod imp {
    use std::error::Error;
    use std::io;
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};

    use portable_pty::native_pty_system;

    use super::start::start;
    use super::{PtySize, PtyUse};
    use crate::proc::registry::Registered;
    use crate::proc::spawn::imp::{Io, Waiter};
    use crate::proc::spawn::{Child, ChildIo, Resolved, SpawnCommand};

    pub(super) fn spawn_pty(
        cmd: &SpawnCommand,
        resolved: &Resolved,
        size: PtySize,
        _used: PtyUse,
    ) -> io::Result<Child> {
        let pair = native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: size.rows,
                cols: size.cols,
                pixel_width: size.pixel_width,
                pixel_height: size.pixel_height,
            })
            .map_err(io_error)?;
        let master = pair
            .master
            .as_raw_fd()
            .ok_or_else(|| io::Error::other("the terminal has no master descriptor"))
            .and_then(duplicate_cloexec)?;
        let pid = start(cmd, resolved, &pair)?;
        let registered = Registered::insert(pid);
        // A slave kept open here would delay EOF on the master after the job exits.
        drop(pair);
        Ok(Child::new(
            Waiter::new(pid),
            ChildIo(Io::Pty { master }),
            registered,
        ))
    }

    pub(super) fn io_error(err: impl Into<Box<dyn Error + Send + Sync>>) -> io::Error {
        match err.into().downcast::<io::Error>() {
            Ok(err) => *err,
            Err(other) => io::Error::other(other),
        }
    }

    fn duplicate_cloexec(fd: RawFd) -> io::Result<OwnedFd> {
        // SAFETY: F_DUPFD_CLOEXEC returns a new descriptor (or -1) and touches no memory of ours.
        let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if duplicate < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the descriptor was just created, and nothing else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(duplicate) })
    }
}

/// On Linux, open the slave after `setsid` without `O_NOCTTY` to acquire the controlling terminal.
/// `posix_spawn` avoids copying ned's page tables on fork.
#[cfg(target_os = "linux")]
mod start {
    use std::io;

    use portable_pty::PtyPair;

    use crate::proc::Pid;
    use crate::proc::posix_spawn::{PosixSpawn, c_string};
    use crate::proc::spawn::{Resolved, Session, SpawnCommand};

    pub(super) fn start(cmd: &SpawnCommand, resolved: &Resolved, pair: &PtyPair) -> io::Result<Pid> {
        let slave = pair
            .master
            .tty_name()
            .ok_or_else(|| io::Error::other("the terminal has no name"))?;
        let mut spawn = PosixSpawn::new(resolved, cmd, Session::New)?;
        spawn.open(0, &c_string(slave.as_os_str())?, libc::O_RDWR)?;
        spawn.dup2(0, 1)?;
        spawn.dup2(0, 2)?;
        spawn.spawn()
    }
}

/// Darwin runs spawn file actions before `POSIX_SPAWN_SETSID`, too early to acquire a
/// controlling terminal. Use `pre_exec` to fork and take the terminal after `setsid`.
#[cfg(all(unix, not(target_os = "linux")))]
#[allow(
    unsafe_code,
    reason = "signal(2), sigprocmask(2), setsid(2) and ioctl(2) TIOCSCTTY in pre_exec"
)]
mod start {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    use portable_pty::PtyPair;

    use crate::proc::Pid;
    use crate::proc::spawn::{Resolved, SpawnCommand};

    pub(super) fn start(cmd: &SpawnCommand, resolved: &Resolved, pair: &PtyPair) -> io::Result<Pid> {
        let name = pair
            .master
            .tty_name()
            .ok_or_else(|| io::Error::other("the terminal has no name"))?;
        // `O_NOCTTY` keeps the parent from acquiring the child's terminal.
        let slave: File = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(&name)?;
        let mut command = Command::new(&resolved.program);
        command
            .arg0(&cmd.program)
            .args(&cmd.args)
            .current_dir(&resolved.cwd)
            .env_clear()
            .envs(cmd.env.iter().map(|(name, value)| (name, value)))
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave);
        // SAFETY: the closure runs in the child between fork and exec and calls only signal(2),
        // sigemptyset(3), sigprocmask(2), setsid(2) and ioctl(2), all async-signal-safe; it allocates nothing.
        unsafe {
            command.pre_exec(|| {
                // The standard signals (macOS has 31); SIGKILL and SIGSTOP fail harmlessly.
                for signal in 1..32 {
                    libc::signal(signal, libc::SIG_DFL);
                }
                let mut empty = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
                libc::sigemptyset(empty.as_mut_ptr());
                libc::sigprocmask(libc::SIG_SETMASK, empty.as_ptr(), std::ptr::null_mut());
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                #[allow(clippy::cast_lossless, reason = "TIOCSCTTY's type differs between systems")]
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        // Release the parent's slave descriptors so they don't delay EOF.
        drop(command);
        // The standard library's handle neither kills nor reaps when dropped: the waiter reaps by pid.
        Ok(child.id())
    }
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::os::windows::io::{AsRawHandle, OwnedHandle};

    use super::{PtySize, PtyUse};
    use crate::proc::registry::Registered;
    use crate::proc::spawn::imp::{Io, Waiter};
    use crate::proc::spawn::{Child, ChildIo, Resolved, SpawnCommand};
    use crate::proc::windows::{self as win, Console, PseudoConsole, Stdio};

    pub(super) fn spawn_pty(
        cmd: &SpawnCommand,
        resolved: &Resolved,
        size: PtySize,
        used: PtyUse,
    ) -> io::Result<Child> {
        let (console_input, input) = std::io::pipe()?;
        let (output, console_output) = std::io::pipe()?;
        let console = PseudoConsole::new(
            size,
            console_input.as_raw_handle(),
            console_output.as_raw_handle(),
            used != PtyUse::Command,
        )?;
        let job = win::start(
            cmd,
            resolved,
            &Stdio::Pseudo(console.raw()),
            match used {
                PtyUse::Command => Console::Pseudo,
                PtyUse::Terminal => Console::Terminal,
                PtyUse::Shell => Console::Shell,
            },
            Default::default(),
        )?;
        // Only ConPTY should keep these ends open so its exit closes the pipes.
        drop((console_input, console_output));
        let registered = Registered::insert(job.pid());
        let io = Io::Pty {
            console,
            input: OwnedHandle::from(input),
            output: OwnedHandle::from(output),
        };
        Ok(Child::new(Waiter::new(job), ChildIo(io), registered))
    }
}
