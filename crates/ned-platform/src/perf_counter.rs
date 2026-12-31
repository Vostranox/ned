// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! User-mode instruction counts of child processes or the calling thread through `perf_event_open`.
//! Children inherit disabled counters. `exec` enables the child's copy and exit adds its
//! count to the parent's counters, excluding the parent's own work.

#![allow(
    unsafe_code,
    reason = "perf_event_open(2) has no safe wrapper; the calls are confined here"
)]

use std::fs::File;
use std::io;

#[derive(Debug)]
pub struct ChildInstructions {
    counters: Vec<File>,
}

impl ChildInstructions {
    /// Spawn on the thread that armed the counters and wait before reading. Counts accumulate
    /// across children, so arm once per measured child.
    pub fn arm() -> io::Result<ChildInstructions> {
        Ok(ChildInstructions {
            counters: imp::open_counters(Target::Children)?,
        })
    }

    pub fn read(&self) -> io::Result<u64> {
        count(&self.counters)
    }
}

#[derive(Debug)]
pub struct ThreadInstructions {
    counters: Vec<File>,
    initial: u64,
}

impl ThreadInstructions {
    /// Starts counting on the calling thread, excluding its children.
    pub fn start() -> io::Result<Self> {
        let counters = imp::open_counters(Target::Thread)?;
        let initial = count(&counters)?;
        Ok(Self { counters, initial })
    }

    pub fn read(&self) -> io::Result<u64> {
        Ok(count(&self.counters)?.saturating_sub(self.initial))
    }
}

fn count(counters: &[File]) -> io::Result<u64> {
    counters
        .iter()
        .try_fold(0u64, |sum, fd| Ok(sum.saturating_add(imp::read_counter(fd)?)))
}

#[derive(Clone, Copy)]
enum Target {
    Children,
    Thread,
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Target;
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::os::fd::{FromRawFd, OwnedFd};

    /// `PERF_TYPE_HARDWARE` and `PERF_COUNT_HW_INSTRUCTIONS` (include/uapi/linux/perf_event.h).
    const PERF_TYPE_HARDWARE: u32 = 0;
    const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
    /// The attribute size of the first ABI version, which holds every field used here.
    const PERF_ATTR_SIZE_VER0: u32 = 64;
    const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 8;

    const DISABLED: u64 = 1 << 0;
    const INHERIT: u64 = 1 << 1;
    const EXCLUDE_KERNEL: u64 = 1 << 5;
    const EXCLUDE_HV: u64 = 1 << 6;
    const ENABLE_ON_EXEC: u64 = 1 << 12;

    /// Match the first 64 bytes of Linux's `struct perf_event_attr`.
    #[repr(C)]
    #[derive(Default)]
    struct PerfEventAttr {
        kind: u32,
        size: u32,
        config: u64,
        sample_period: u64,
        sample_type: u64,
        read_format: u64,
        flags: u64,
        wakeup_events: u32,
        bp_type: u32,
        config1: u64,
    }

    /// Each hybrid PMU counts only on its own core type.
    pub(super) fn open_counters(target: Target) -> io::Result<Vec<File>> {
        let pmus = hybrid_pmus();
        if pmus.is_empty() {
            return Ok(vec![open(PERF_COUNT_HW_INSTRUCTIONS, target)?]);
        }
        // The extended hardware type: the PMU's type id in the config's upper half selects the PMU.
        pmus.into_iter()
            .map(|pmu| open(PERF_COUNT_HW_INSTRUCTIONS | u64::from(pmu) << 32, target))
            .collect()
    }

    pub fn read_counter(mut counter: &File) -> io::Result<u64> {
        let mut value = [0u8; 8];
        counter.read_exact(&mut value)?;
        Ok(u64::from_ne_bytes(value))
    }

    fn hybrid_pmus() -> Vec<u32> {
        ["cpu_core", "cpu_atom"]
            .iter()
            .filter_map(|pmu| fs::read_to_string(format!("/sys/bus/event_source/devices/{pmu}/type")).ok())
            .filter_map(|id| id.trim().parse().ok())
            .collect()
    }

    fn open(config: u64, target: Target) -> io::Result<File> {
        let attr = PerfEventAttr {
            kind: PERF_TYPE_HARDWARE,
            size: PERF_ATTR_SIZE_VER0,
            config,
            flags: EXCLUDE_KERNEL
                | EXCLUDE_HV
                | match target {
                    Target::Children => DISABLED | INHERIT | ENABLE_ON_EXEC,
                    Target::Thread => 0,
                },
            ..PerfEventAttr::default()
        };
        // SAFETY: `attr` is a fully initialised attribute block of the size it declares and lives across
        // the call; pid 0 and cpu -1 select the calling thread on any CPU, -1 means no group leader.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_perf_event_open,
                &raw const attr,
                0,
                -1,
                -1,
                PERF_FLAG_FD_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = i32::try_from(fd).map_err(|_| io::Error::other("perf_event_open returned an invalid fd"))?;
        // SAFETY: the kernel just returned this descriptor; nothing else owns it.
        Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::Target;
    use std::fs::File;
    use std::io;

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "instruction counters need Linux perf_event_open",
        )
    }

    pub(super) fn open_counters(_: Target) -> io::Result<Vec<File>> {
        Err(unsupported())
    }

    pub fn read_counter(_: &File) -> io::Result<u64> {
        Err(unsupported())
    }
}
