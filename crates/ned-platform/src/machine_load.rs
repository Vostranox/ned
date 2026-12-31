// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Machine activity for the absolute benchmark gate where Linux's `/proc` is unavailable.

use std::io;
use std::process::{Child, Command};

/// CPU time of all CPUs together, in 100 ns units on Windows or clock ticks on macOS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MachineTimes {
    pub busy: u64,
    pub total: u64,
    pub cpus: u64,
}

#[must_use]
pub fn machine_times() -> Option<MachineTimes> {
    imp::machine_times()
}

#[must_use]
pub fn on_battery() -> Option<bool> {
    imp::on_battery()
}

/// CPU accounting for this process and its bench children.
#[derive(Debug)]
pub struct Descendants(imp::Job);

impl Descendants {
    /// On Windows, join before spawning children so they inherit the accounting job.
    pub fn join() -> io::Result<Descendants> {
        imp::join().map(Descendants)
    }

    /// Uses [`machine_times`] units. On macOS children count only after they are reaped.
    #[must_use]
    pub fn cpu_time(&self) -> Option<u64> {
        imp::cpu_time(&self.0)
    }
}

/// A kill-on-close Windows job keeps a benchmark's descendants from affecting later runs.
/// On Unix xtask uses a process group instead.
#[derive(Debug)]
pub struct ProcessTree(Option<imp::Tree>);

impl ProcessTree {
    pub fn new() -> io::Result<ProcessTree> {
        imp::tree().map(ProcessTree)
    }

    /// Makes `cmd` start suspended where the tree has a job, so that nothing it starts runs before
    /// [`ProcessTree::adopt`] put it in the job. Overrides `cmd`'s creation flags on Windows.
    pub fn prepare(&self, cmd: &mut Command) {
        if let Some(tree) = &self.0 {
            imp::prepare(tree, cmd);
        }
    }

    /// Resume the suspended child after adoption. Failure kills the child.
    pub fn adopt(&self, child: &mut Child) -> io::Result<()> {
        match &self.0 {
            Some(tree) => imp::adopt(tree, child),
            None => Ok(()),
        }
    }

    pub fn kill(&mut self) {
        if let Some(tree) = self.0.take() {
            imp::kill(&tree);
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "GetSystemTimes, Job Objects and GetSystemPowerStatus have no safe wrapper"
)]
mod imp {
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use std::os::windows::process::CommandExt as _;
    use std::process::{Child, Command};
    use windows_sys::Win32::Foundation::FILETIME;

    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation, QueryInformationJobObject,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetSystemTimes};

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    use super::MachineTimes;

    pub type Job = OwnedHandle;
    pub type Tree = OwnedHandle;

    fn ticks(time: FILETIME) -> u64 {
        u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime)
    }

    pub fn machine_times() -> Option<MachineTimes> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut idle, mut kernel, mut user) = (zero, zero, zero);
        // SAFETY: the three pointers are to live FILETIMEs that GetSystemTimes only writes.
        let ok = unsafe { GetSystemTimes(&raw mut idle, &raw mut kernel, &raw mut user) };
        if ok == 0 {
            return None;
        }
        // Kernel time includes the idle time.
        let total = ticks(kernel) + ticks(user);
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get() as u64);
        Some(MachineTimes {
            busy: total.saturating_sub(ticks(idle)),
            total,
            cpus,
        })
    }

    pub fn on_battery() -> Option<bool> {
        // SAFETY: SYSTEM_POWER_STATUS is plain data, valid zeroed.
        let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
        // SAFETY: the pointer is to a live SYSTEM_POWER_STATUS that the call only writes.
        if unsafe { GetSystemPowerStatus(&raw mut status) } == 0 {
            return None;
        }
        // ACLineStatus: 0 offline, 1 online, 255 unknown.
        decode_ac(status.ACLineStatus)
    }
    fn decode_ac(status: u8) -> Option<bool> {
        match status {
            0 => Some(true),
            1 => Some(false),
            _ => None,
        }
    }

    pub fn join() -> io::Result<Job> {
        let job = new_job_object()?;
        // SAFETY: both handles are valid: the job's is owned above, the current process's a pseudo handle.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    pub fn cpu_time(job: &Job) -> Option<u64> {
        // SAFETY: the structure is plain data, valid zeroed.
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        let size = u32::try_from(std::mem::size_of_val(&info)).ok()?;
        // SAFETY: the job handle is valid while `job` lives; the buffer is `info`, of `size` bytes.
        let ok = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return None;
        }
        let user = u64::try_from(info.TotalUserTime).ok()?;
        let kernel = u64::try_from(info.TotalKernelTime).ok()?;
        Some(user + kernel)
    }

    fn size_of_u32<T>() -> u32 {
        u32::try_from(std::mem::size_of::<T>()).unwrap_or(u32::MAX)
    }

    /// A new, unnamed Job Object. The helper in `proc::windows` needs `sys` and sets kill-on-close,
    /// which the accounting job leaves off.
    fn new_job_object() -> io::Result<OwnedHandle> {
        // SAFETY: CreateJobObjectW without attributes or a name returns a new handle or null.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle was just created, and nothing else owns it.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    /// Find the suspended thread by pid because `std::process::Child` omits its handle.
    fn resume_main_thread(pid: u32) -> io::Result<()> {
        // SAFETY: a snapshot of every thread; the handle is checked before use.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the snapshot's handle was just created, and nothing else owns it.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry = THREADENTRY32 {
            dwSize: size_of_u32::<THREADENTRY32>(),
            ..THREADENTRY32::default()
        };
        // SAFETY: the snapshot is open and `entry` valid for writes, its size set.
        let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &raw mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: OpenThread returns a new handle or null.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if thread.is_null() {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: the handle was just opened, and nothing else owns it.
                let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
                // SAFETY: the handle has the suspend-resume right.
                if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            // SAFETY: as for Thread32First.
            more = unsafe { Thread32Next(snapshot.as_raw_handle(), &raw mut entry) } != 0;
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("process {pid} has no thread to resume"),
        ))
    }

    pub fn tree() -> io::Result<Option<Tree>> {
        let job = new_job_object()?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the job's handle is open, and `limits` is valid for reads of the size the call is told.
        let set = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_u32::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>(),
            )
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(job))
    }

    pub fn prepare(_: &Tree, cmd: &mut Command) {
        cmd.creation_flags(CREATE_SUSPENDED);
    }

    pub fn adopt(tree: &Tree, child: &mut Child) -> io::Result<()> {
        // SAFETY: both handles are open: the job's, and the suspended child's.
        let assigned = unsafe { AssignProcessToJobObject(tree.as_raw_handle(), child.as_raw_handle()) } != 0;
        let result = if assigned {
            resume_main_thread(child.id())
        } else {
            Err(io::Error::last_os_error())
        };
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    pub fn kill(tree: &Tree) {
        // SAFETY: the job's handle is open. Closing it kills the rest too (kill on close); terminating
        // first ends them before this returns.
        unsafe { TerminateJobObject(tree.as_raw_handle(), 1) };
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "Mach host statistics and POSIX process accounting")]
mod macos {
    use std::mem::MaybeUninit;
    use std::process::Command;
    use std::sync::OnceLock;

    use super::MachineTimes;

    #[derive(Debug)]
    pub struct Job;

    pub fn join() -> std::io::Result<Job> {
        Ok(Job)
    }

    pub fn cpu_time(_: &Job) -> Option<u64> {
        let mut times = MaybeUninit::<libc::tms>::uninit();
        // SAFETY: times writes all four counters on success.
        let times = unsafe {
            if libc::times(times.as_mut_ptr()) == libc::clock_t::MAX {
                return None;
            }
            times.assume_init()
        };
        Some(times.tms_utime + times.tms_stime + times.tms_cutime + times.tms_cstime)
    }

    pub fn machine_times() -> Option<MachineTimes> {
        static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
        // SAFETY: retain one send right for the lifetime of the process.
        #[allow(deprecated, reason = "libc exposes the Mach port used by host_statistics")]
        let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
        let mut info = libc::host_cpu_load_info { cpu_ticks: [0; 4] };
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        // SAFETY: info is the four-word buffer required for HOST_CPU_LOAD_INFO.
        let status = unsafe {
            libc::host_statistics(
                host,
                libc::HOST_CPU_LOAD_INFO,
                (&raw mut info).cast(),
                &raw mut count,
            )
        };
        if status != libc::KERN_SUCCESS || count != libc::HOST_CPU_LOAD_INFO_COUNT {
            return None;
        }
        let total = info.cpu_ticks.into_iter().map(u64::from).sum::<u64>();
        let idle = u64::from(info.cpu_ticks[libc::CPU_STATE_IDLE as usize]);
        // SAFETY: sysconf takes only a selector.
        let cpus = u64::try_from(unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }).ok()?;
        Some(MachineTimes {
            busy: total - idle,
            total,
            cpus,
        })
    }

    pub fn on_battery() -> Option<bool> {
        let output = Command::new("/usr/bin/pmset")
            .args(["-g", "batt"])
            .env("LC_ALL", "C")
            .output()
            .ok()?;
        let source = std::str::from_utf8(&output.stdout).ok()?.lines().next()?;
        output
            .status
            .success()
            .then(|| source.contains("'Battery Power'"))
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io;
    use std::process::{Child, Command};

    #[cfg(not(target_os = "macos"))]
    use super::MachineTimes;

    #[cfg(target_os = "macos")]
    pub use super::macos::{Job, cpu_time, join, machine_times, on_battery};

    #[cfg(not(target_os = "macos"))]
    #[derive(Debug)]
    pub enum Job {}

    #[derive(Debug)]
    pub enum Tree {}

    #[cfg(not(target_os = "macos"))]
    pub fn machine_times() -> Option<MachineTimes> {
        None
    }

    #[cfg(not(target_os = "macos"))]
    pub fn on_battery() -> Option<bool> {
        None
    }

    #[cfg(not(target_os = "macos"))]
    pub fn join() -> io::Result<Job> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "job accounting is Windows's",
        ))
    }

    #[cfg(not(target_os = "macos"))]
    pub fn cpu_time(job: &Job) -> Option<u64> {
        match *job {}
    }

    pub fn tree() -> io::Result<Option<Tree>> {
        Ok(None)
    }

    pub fn prepare(tree: &Tree, _: &mut Command) {
        match *tree {}
    }

    pub fn adopt(tree: &Tree, _: &mut Child) -> io::Result<()> {
        match *tree {}
    }

    pub fn kill(tree: &Tree) {
        match *tree {}
    }
}
