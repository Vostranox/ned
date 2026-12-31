// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! glibc retains freed memory after large prompts close. Defer `malloc_trim` to `ned-reaper`
//! because it can hold arena locks for tens of milliseconds.
//! If the reaper is unavailable, [`ned_base::defer_drop`] runs the trim on the calling thread.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub const SUPPORTED: bool = cfg!(all(target_os = "linux", target_env = "gnu"));

static QUEUED: AtomicBool = AtomicBool::new(false);

static TRIMS: AtomicU64 = AtomicU64::new(0);

/// Returns `false` if trimming is unsupported or an already queued trim covers this request.
pub fn trim_after_drops() -> bool {
    if !SUPPORTED || QUEUED.swap(true, Ordering::SeqCst) {
        return false;
    }
    ned_base::defer_drop(QueuedTrim);
    true
}

pub fn trims() -> u64 {
    TRIMS.load(Ordering::SeqCst)
}

/// The reaper drops values in order, so this trim can reclaim memory from earlier drops.
struct QueuedTrim;

impl Drop for QueuedTrim {
    fn drop(&mut self) {
        // A request from now on queues another: what is freed meanwhile comes after this trim.
        QUEUED.store(false, Ordering::SeqCst);
        trim();
        TRIMS.fetch_add(1, Ordering::SeqCst);
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code, reason = "malloc_trim(3)")]
fn trim() {
    // SAFETY: `malloc_trim` takes no pointer; it walks glibc's own arenas, each under its lock.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim() {}

/// Physical memory in bytes.
pub fn physical() -> Option<u64> {
    physical_memory()
}

#[cfg(unix)]
#[allow(unsafe_code, reason = "sysconf(3)")]
fn physical_memory() -> Option<u64> {
    // SAFETY: `sysconf` takes no pointer and only reads the system's configuration.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    let (pages, size) = (u64::try_from(pages).ok()?, u64::try_from(size).ok()?);
    pages.checked_mul(size).filter(|&bytes| bytes > 0)
}

#[cfg(not(unix))]
fn physical_memory() -> Option<u64> {
    None
}

pub fn resident_bytes() -> Option<u64> {
    resident_bytes_of(std::process::id())
}

/// Resident size on macOS, working set on Windows and `VmRSS` on Linux.
pub fn resident_bytes_of(pid: u32) -> Option<u64> {
    resident::of(pid)
}

#[cfg(target_os = "linux")]
mod resident {
    pub fn of(pid: u32) -> Option<u64> {
        in_status(&std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?)
    }

    /// `VmRSS` reports KiB despite the `kB` label.
    pub fn in_status(status: &str) -> Option<u64> {
        let kib: u64 = status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))?
            .trim()
            .strip_suffix("kB")?
            .trim_end()
            .parse()
            .ok()?;
        Some(kib * 1024)
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "proc_pidinfo(3)")]
mod resident {
    pub fn of(pid: u32) -> Option<u64> {
        let pid = libc::c_int::try_from(pid).ok()?;
        let size = libc::c_int::try_from(size_of::<libc::proc_taskinfo>()).ok()?;
        let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
        // SAFETY: `info` is valid for writes of `size` bytes; the call writes at most that many and
        // returns how many it wrote.
        let written =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, info.as_mut_ptr().cast(), size) };
        // SAFETY: the call wrote the whole structure of plain integers, which was zeroed before anyway.
        (written == size).then(|| unsafe { info.assume_init() }.pti_resident_size)
    }
}

#[cfg(windows)]
#[allow(unsafe_code, reason = "OpenProcess and GetProcessMemoryInfo")]
mod resident {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    pub fn of(pid: u32) -> Option<u64> {
        // SAFETY: OpenProcess takes plain values and returns a new handle or null.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: the handle was just opened, and nothing else owns it.
        let process = unsafe { OwnedHandle::from_raw_handle(handle) };
        // SAFETY: the structure is plain data, valid zeroed.
        let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS>()).ok()?;
        counters.cb = size;
        // SAFETY: the handle is open with the query right; `counters` is valid for writes of `size` bytes.
        let ok = unsafe { K32GetProcessMemoryInfo(process.as_raw_handle(), &raw mut counters, size) };
        (ok != 0).then_some(counters.WorkingSetSize as u64)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod resident {
    pub fn of(_: u32) -> Option<u64> {
        None
    }
}
