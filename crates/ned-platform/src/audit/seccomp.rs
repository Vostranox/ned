// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Seccomp sends audited syscalls to the supervisor. `clone3` fails with `ENOSYS` so libc
//! falls back to `clone`, whose flags the filter can read to distinguish threads from processes.

#![allow(unsafe_code, reason = "prctl(2) and seccomp(2), which have no safe wrappers")]

use std::ffi::{c_int, c_long};
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};

use libc::{sock_filter, sock_fprog};

use super::supervisor::{Detail, path_at};

/// Installing the filter on the caller leaves other running threads unaffected.
pub(super) fn load_filter(arch: u32) -> io::Result<OwnedFd> {
    let mut program = filter(arch);
    let fprog = sock_fprog {
        len: u16::try_from(program.len()).map_err(io::Error::other)?,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: prctl(2) and seccomp(2) with the documented arguments; `fprog` points at `program`,
    // which outlives the call, and the kernel copies it.
    let fd = unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &raw const fprog,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = c_int::try_from(fd).map_err(io::Error::other)?;
    // SAFETY: seccomp(2) returned a fresh descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(target_arch = "x86_64")]
pub(super) const AUDIT_ARCH: Option<u32> = Some(0xc000_003e);
#[cfg(target_arch = "aarch64")]
pub(super) const AUDIT_ARCH: Option<u32> = Some(0xc000_00b7);
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(super) const AUDIT_ARCH: Option<u32> = None;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Shape {
    Path(usize),
    /// An empty path with `AT_EMPTY_PATH` names the descriptor instead.
    PathOrFd {
        path: usize,
        flags: usize,
    },
    /// The path is argument `n`; NULL names the descriptor instead (`utimensat`, `futimesat`).
    PathOrNull(usize),
    Plain,
    Clone,
}

impl Shape {
    /// `None` skips calls that use a descriptor in place of a path.
    pub(super) fn describe(self, args: &[u64; 6]) -> Option<Detail> {
        match self {
            Shape::Path(n) => Some(path_at(args[n])),
            Shape::PathOrFd { path, flags } => {
                let detail = path_at(args[path]);
                let by_descriptor = args[flags] & libc::AT_EMPTY_PATH as u64 != 0 && detail.is_empty_path();
                (!by_descriptor).then_some(detail)
            }
            Shape::PathOrNull(n) => (args[n] != 0).then(|| path_at(args[n])),
            Shape::Plain => Some(Detail::Nothing),
            Shape::Clone => Some(Detail::Flags(args[0])),
        }
    }
}

#[derive(Debug)]
pub(super) struct Call {
    nr: c_long,
    pub(super) name: &'static str,
    pub(super) shape: Shape,
}

impl Call {
    const fn new(nr: c_long, name: &'static str, shape: Shape) -> Call {
        Call { nr, name, shape }
    }

    pub(super) fn of(nr: c_int) -> Option<&'static Call> {
        calls().find(|call| call.nr == c_long::from(nr))
    }
}

fn calls() -> impl Iterator<Item = &'static Call> {
    COMMON_CALLS.iter().chain(LEGACY_CALLS)
}

static COMMON_CALLS: &[Call] = &[
    Call::new(libc::SYS_openat, "openat", Shape::Path(1)),
    Call::new(libc::SYS_openat2, "openat2", Shape::Path(1)),
    Call::new(
        libc::SYS_newfstatat,
        "newfstatat",
        Shape::PathOrFd { path: 1, flags: 3 },
    ),
    Call::new(libc::SYS_statx, "statx", Shape::PathOrFd { path: 1, flags: 2 }),
    Call::new(libc::SYS_statfs, "statfs", Shape::Path(0)),
    Call::new(libc::SYS_faccessat, "faccessat", Shape::Path(1)),
    Call::new(libc::SYS_faccessat2, "faccessat2", Shape::Path(1)),
    Call::new(libc::SYS_readlinkat, "readlinkat", Shape::Path(1)),
    Call::new(libc::SYS_renameat2, "renameat2", Shape::Path(1)),
    Call::new(libc::SYS_unlinkat, "unlinkat", Shape::Path(1)),
    Call::new(libc::SYS_mkdirat, "mkdirat", Shape::Path(1)),
    Call::new(libc::SYS_linkat, "linkat", Shape::Path(1)),
    Call::new(libc::SYS_symlinkat, "symlinkat", Shape::Path(2)),
    Call::new(libc::SYS_mknodat, "mknodat", Shape::Path(1)),
    Call::new(libc::SYS_fchmodat, "fchmodat", Shape::Path(1)),
    Call::new(
        libc::SYS_fchownat,
        "fchownat",
        Shape::PathOrFd { path: 1, flags: 4 },
    ),
    Call::new(libc::SYS_truncate, "truncate", Shape::Path(0)),
    Call::new(libc::SYS_utimensat, "utimensat", Shape::PathOrNull(1)),
    Call::new(libc::SYS_chdir, "chdir", Shape::Path(0)),
    Call::new(libc::SYS_chroot, "chroot", Shape::Path(0)),
    Call::new(libc::SYS_inotify_add_watch, "inotify_add_watch", Shape::Path(1)),
    Call::new(libc::SYS_setxattr, "setxattr", Shape::Path(0)),
    Call::new(libc::SYS_lsetxattr, "lsetxattr", Shape::Path(0)),
    Call::new(libc::SYS_getxattr, "getxattr", Shape::Path(0)),
    Call::new(libc::SYS_lgetxattr, "lgetxattr", Shape::Path(0)),
    Call::new(libc::SYS_listxattr, "listxattr", Shape::Path(0)),
    Call::new(libc::SYS_llistxattr, "llistxattr", Shape::Path(0)),
    Call::new(libc::SYS_removexattr, "removexattr", Shape::Path(0)),
    Call::new(libc::SYS_lremovexattr, "lremovexattr", Shape::Path(0)),
    Call::new(libc::SYS_connect, "connect", Shape::Plain),
    Call::new(libc::SYS_accept, "accept", Shape::Plain),
    Call::new(libc::SYS_accept4, "accept4", Shape::Plain),
    Call::new(libc::SYS_execve, "execve", Shape::Plain),
    Call::new(libc::SYS_execveat, "execveat", Shape::Plain),
    Call::new(libc::SYS_clone, "clone", Shape::Clone),
    Call::new(libc::SYS_fsync, "fsync", Shape::Plain),
    Call::new(libc::SYS_fdatasync, "fdatasync", Shape::Plain),
    Call::new(libc::SYS_flock, "flock", Shape::Plain),
];

/// The generic syscall table has only the `*at` forms of many of these x86_64 calls.
#[cfg(target_arch = "x86_64")]
static LEGACY_CALLS: &[Call] = &[
    Call::new(libc::SYS_open, "open", Shape::Path(0)),
    Call::new(libc::SYS_creat, "creat", Shape::Path(0)),
    Call::new(libc::SYS_stat, "stat", Shape::Path(0)),
    Call::new(libc::SYS_lstat, "lstat", Shape::Path(0)),
    Call::new(libc::SYS_access, "access", Shape::Path(0)),
    Call::new(libc::SYS_readlink, "readlink", Shape::Path(0)),
    Call::new(libc::SYS_rename, "rename", Shape::Path(0)),
    Call::new(libc::SYS_renameat, "renameat", Shape::Path(1)),
    Call::new(libc::SYS_unlink, "unlink", Shape::Path(0)),
    Call::new(libc::SYS_mkdir, "mkdir", Shape::Path(0)),
    Call::new(libc::SYS_rmdir, "rmdir", Shape::Path(0)),
    Call::new(libc::SYS_link, "link", Shape::Path(0)),
    Call::new(libc::SYS_symlink, "symlink", Shape::Path(1)),
    Call::new(libc::SYS_mknod, "mknod", Shape::Path(0)),
    Call::new(libc::SYS_chmod, "chmod", Shape::Path(0)),
    Call::new(
        libc::SYS_fchmodat2,
        "fchmodat2",
        Shape::PathOrFd { path: 1, flags: 3 },
    ),
    Call::new(libc::SYS_chown, "chown", Shape::Path(0)),
    Call::new(libc::SYS_lchown, "lchown", Shape::Path(0)),
    Call::new(libc::SYS_utime, "utime", Shape::Path(0)),
    Call::new(libc::SYS_utimes, "utimes", Shape::Path(0)),
    Call::new(libc::SYS_futimesat, "futimesat", Shape::PathOrNull(1)),
    Call::new(libc::SYS_fork, "fork", Shape::Plain),
    Call::new(libc::SYS_vfork, "vfork", Shape::Plain),
];

#[cfg(not(target_arch = "x86_64"))]
static LEGACY_CALLS: &[Call] = &[];

/// The offsets of `struct seccomp_data`.
const NR: u32 = 0;
const ARCH: u32 = 4;
const ARG0_LOW: u32 = 16;

fn stmt(code: u32, k: u32) -> sock_filter {
    sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u32, k: u32, jt: u8, jf: u8) -> sock_filter {
    sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

/// Other architectures pass. On the selected architecture, `clone3` fails and `clone` reports only new processes.
fn filter(arch: u32) -> Vec<sock_filter> {
    use libc::{BPF_ABS, BPF_JEQ, BPF_JMP, BPF_JSET, BPF_K, BPF_LD, BPF_RET, BPF_W};
    let notify = libc::SECCOMP_RET_USER_NOTIF;
    let allow = libc::SECCOMP_RET_ALLOW;
    let enosys = libc::SECCOMP_RET_ERRNO | (libc::ENOSYS as u32 & libc::SECCOMP_RET_DATA);
    let mut program = vec![
        stmt(BPF_LD | BPF_W | BPF_ABS, ARCH),
        jump(BPF_JMP | BPF_JEQ | BPF_K, arch, 1, 0),
        stmt(BPF_RET | BPF_K, allow),
        stmt(BPF_LD | BPF_W | BPF_ABS, NR),
        jump(BPF_JMP | BPF_JEQ | BPF_K, libc::SYS_clone3 as u32, 0, 1),
        stmt(BPF_RET | BPF_K, enosys),
        jump(BPF_JMP | BPF_JEQ | BPF_K, libc::SYS_clone as u32, 0, 4),
        stmt(BPF_LD | BPF_W | BPF_ABS, ARG0_LOW),
        jump(BPF_JMP | BPF_JSET | BPF_K, libc::CLONE_THREAD as u32, 0, 1),
        stmt(BPF_RET | BPF_K, allow),
        stmt(BPF_RET | BPF_K, notify),
    ];
    for call in calls().filter(|call| call.shape != Shape::Clone) {
        program.push(jump(BPF_JMP | BPF_JEQ | BPF_K, call.nr as u32, 0, 1));
        program.push(stmt(BPF_RET | BPF_K, notify));
    }
    program.push(stmt(BPF_RET | BPF_K, allow));
    program
}
