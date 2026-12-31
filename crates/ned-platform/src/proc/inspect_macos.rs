// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Read process state through libproc and `sysctl` following herdr's `platform/macos.rs`.

use std::ffi::{CStr, OsString};
use std::mem::{MaybeUninit, size_of};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

use super::procargs2::{self, ProcArgs};
use super::{JOB_MEMBERS, Pid, ProcessInspector};

/// Larger listings are truncated.
const MAX_LISTED: usize = 16_384;

#[derive(Clone, Copy, Debug, Default)]
pub struct MacInspector;

impl ProcessInspector for MacInspector {
    fn foreground_group(&self, leader: Pid) -> Option<Pid> {
        bsd_info(leader)
            .map(|info| info.e_tpgid)
            .filter(|group| *group > 0)
    }

    fn argv(&self, pid: Pid) -> Option<Vec<OsString>> {
        let argv = proc_args(pid)?.argv;
        (!argv.is_empty()).then_some(argv)
    }

    fn cwd(&self, pid: Pid) -> Option<PathBuf> {
        cwd(pid)
    }

    fn exe(&self, pid: Pid) -> Option<PathBuf> {
        exe(pid)
    }

    fn parent(&self, pid: Pid) -> Option<Pid> {
        bsd_info(pid)
            .map(|info| info.pbi_ppid)
            .filter(|parent| *parent > 0)
    }

    fn start_token(&self, pid: Pid) -> Option<u64> {
        bsd_info(pid).map(|info| {
            info.pbi_start_tvsec
                .wrapping_mul(1_000_000)
                .wrapping_add(info.pbi_start_tvusec)
        })
    }

    fn job_members(&self, root: Pid, pgid: Pid) -> Vec<Pid> {
        // Start at the shell to include siblings in a pipeline.
        let mut members = Vec::new();
        let mut queue = vec![root];
        let mut next = 0;
        while next < queue.len() && members.len() < JOB_MEMBERS {
            let pid = queue[next];
            next += 1;
            let member = bsd_info(pid).is_some_and(|info| info.pbi_pgid == pgid);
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
        proc_args(pid)?.var(name)
    }
}

pub(crate) fn group_and_zombie(pid: Pid) -> Option<(Pid, bool)> {
    bsd_info(pid).map(|info| (info.pbi_pgid, info.pbi_status == libc::SZOMB))
}

pub(crate) fn group_members(pgid: Pid) -> Vec<Pid> {
    let Ok(group) = libc::pid_t::try_from(pgid) else {
        return Vec::new();
    };
    list(|buffer, size| {
        // SAFETY: `buffer` is valid for writes of `size` bytes, which the call never exceeds.
        unsafe { libc::proc_listpgrppids(group, buffer, size) }
    })
}

/// Zombies do not report a session.
pub(crate) fn session_groups(sid: Pid) -> Vec<Pid> {
    let all = list(|buffer, size| {
        // SAFETY: `buffer` is valid for writes of `size` bytes, which the call never exceeds.
        unsafe { libc::proc_listallpids(buffer, size) }
    });
    let mut groups = Vec::new();
    for pid in all {
        let Ok(raw) = libc::pid_t::try_from(pid) else {
            continue;
        };
        // SAFETY: getsid(2) and getpgid(2) only read the kernel's table; a pid that is gone fails with -1.
        let (session, group) = unsafe { (libc::getsid(raw), libc::getpgid(raw)) };
        if Pid::try_from(session).ok() == Some(sid)
            && let Ok(group) = Pid::try_from(group)
            && !groups.contains(&group)
        {
            groups.push(group);
        }
    }
    groups
}

/// The children of `pid` (`proc_listchildpids`), zombies included.
pub(crate) fn children_of(pid: Pid) -> Vec<Pid> {
    let Ok(parent) = libc::pid_t::try_from(pid) else {
        return Vec::new();
    };
    list(|buffer, size| {
        // SAFETY: `buffer` is valid for writes of `size` bytes, which the call never exceeds.
        unsafe { libc::proc_listchildpids(parent, buffer, size) }
    })
}

/// Some libproc calls return bytes, others PID counts. Use positive PIDs in the zeroed buffer.
fn list(call: impl FnOnce(*mut libc::c_void, libc::c_int) -> libc::c_int) -> Vec<Pid> {
    let mut pids: Vec<libc::pid_t> = vec![0; MAX_LISTED];
    let Ok(size) = libc::c_int::try_from(pids.len() * size_of::<libc::pid_t>()) else {
        return Vec::new();
    };
    if call(pids.as_mut_ptr().cast(), size) <= 0 {
        return Vec::new();
    }
    pids.into_iter()
        .filter_map(|pid| Pid::try_from(pid).ok())
        .filter(|pid| *pid > 0)
        .collect()
}

fn bsd_info(pid: Pid) -> Option<libc::proc_bsdinfo> {
    // SAFETY: PROC_PIDTBSDINFO fills proc_bsdinfo, an integer and byte array record.
    unsafe { pid_info(pid, libc::PROC_PIDTBSDINFO) }
}

/// # Safety
/// The flavour must name exactly the C record `T` and every bit pattern must be valid.
unsafe fn pid_info<T>(pid: Pid, flavor: libc::c_int) -> Option<T> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let size = libc::c_int::try_from(size_of::<T>()).ok()?;
    let mut info = MaybeUninit::<T>::zeroed();
    // SAFETY: `info` is valid for writes of `size` bytes; the call writes at most that many and returns how
    // many it wrote.
    let written = unsafe { libc::proc_pidinfo(pid, flavor, 0, info.as_mut_ptr().cast(), size) };
    // SAFETY: the call wrote the whole structure, plain integers and arrays of them, which were zeroed
    // before anyway.
    (written == size).then(|| unsafe { info.assume_init() })
}

fn cwd(pid: Pid) -> Option<PathBuf> {
    // SAFETY: this flavour fills proc_vnodepathinfo, containing only integers and paths.
    let info: libc::proc_vnodepathinfo = unsafe { pid_info(pid, libc::PROC_PIDVNODEPATHINFO)? };
    // `MAXPATHLEN` bytes, which libc spells as 32 rows of 32.
    let raw: Vec<u8> = info
        .pvi_cdir
        .vip_path
        .iter()
        .flatten()
        .map(|c| c.cast_unsigned())
        .collect();
    let path = CStr::from_bytes_until_nul(&raw).ok()?.to_bytes();
    (!path.is_empty()).then(|| PathBuf::from(OsString::from_vec(path.to_vec())))
}

fn exe(pid: Pid) -> Option<PathBuf> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut path = vec![0_u8; usize::try_from(libc::PROC_PIDPATHINFO_MAXSIZE).ok()?];
    let size = u32::try_from(path.len()).ok()?;
    // SAFETY: `path` is valid for writes of `size` bytes; the call returns the length it wrote, 0 on error.
    let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), size) };
    let len = usize::try_from(len).ok().filter(|len| *len > 0)?;
    path.truncate(len);
    Some(PathBuf::from(OsString::from_vec(path)))
}

/// `KERN_PROCARGS2` is limited to the user's own processes.
fn proc_args(pid: Pid) -> Option<ProcArgs> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut max: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>();
    let mut name = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: `name` names a 2-level MIB; `max` is valid for writes of `len` bytes.
    let status = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            2,
            (&raw mut max).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let max = usize::try_from(max).ok().filter(|_| status == 0)?;
    let mut raw = vec![0_u8; max];
    let mut len = raw.len();
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: `name` names a 3-level MIB; `raw` is valid for writes of `len` bytes, and the call sets `len`
    // to what it wrote.
    let status = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            raw.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    raw.truncate(len);
    procargs2::parse(&raw)
}
