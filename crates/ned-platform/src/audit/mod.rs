// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Linux syscall audit for `test-hooks`. Seccomp catches blocking calls inside dependencies.
//! Keep the supervisor's descriptor open as long as any thread carries the filter,
//! or every audited syscall on those threads fails.

#[cfg(target_os = "linux")]
mod demangle;
#[cfg(target_os = "linux")]
mod seccomp;
#[cfg(target_os = "linux")]
mod stack;
#[cfg(target_os = "linux")]
mod supervisor;
#[cfg(target_os = "linux")]
mod symbols;

use std::fmt;
use std::sync::Arc;

/// A kernel thread id (`gettid`).
pub type Tid = i32;

/// Decide whether to count this syscall without allocating or taking locks.
/// The kernel holds the calling thread, which may own the allocator's locks.
pub type Attribution = Arc<dyn Fn(Tid) -> bool + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    pub syscall: &'static str,
    /// The path, `clone` flags, or an empty string for calls without recorded arguments.
    pub detail: String,
    pub thread: String,
    pub tid: Tid,
    /// Innermost frame first, empty if the thread could not be interrupted.
    pub backtrace: String,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}({}) on thread {} ({})",
            self.syscall, self.detail, self.thread, self.tid
        )?;
        if !self.backtrace.is_empty() {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error("the syscall audit needs Linux 5.5 or later")]
    Unsupported,
    #[error("cannot install the syscall audit: {0}")]
    Install(#[from] std::io::Error),
}

impl ned_base::Kinded for AuditError {
    fn kind(&self) -> ned_base::ErrorKind {
        match self {
            AuditError::Unsupported => ned_base::ErrorKind::Unsupported,
            AuditError::Install(err) => ned_base::ErrorKind::of_io(err),
        }
    }
}

pub fn current_tid() -> Tid {
    imp::current_tid()
}

#[derive(Clone)]
pub struct Audit {
    found: Arc<imp::Found>,
}

impl fmt::Debug for Audit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Audit").finish_non_exhaustive()
    }
}

impl Audit {
    /// Audits the calling thread and the threads it starts from now on.
    pub fn install(counts: Attribution) -> Result<Audit, AuditError> {
        imp::install(counts).map(|found| Audit { found })
    }

    /// Stops recording before symbolizing, since symbolization may itself read files
    /// on the audited thread. Only the first 128 violations are kept.
    pub fn violations(&self) -> Vec<Violation> {
        self.found.violations()
    }

    /// How many violations the audit counted after its record buffer filled.
    pub fn omitted(&self) -> usize {
        self.found.omitted()
    }
}

#[cfg(target_os = "linux")]
mod imp {
    pub(super) use super::stack::current_tid;
    pub(super) use super::supervisor::{Found, install};
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::sync::Arc;

    use super::{Attribution, AuditError, Tid, Violation};

    #[derive(Default)]
    pub(super) struct Found;

    impl Found {
        pub(super) fn violations(&self) -> Vec<Violation> {
            Vec::new()
        }

        pub(super) fn omitted(&self) -> usize {
            0
        }
    }

    pub(super) fn current_tid() -> Tid {
        0
    }

    pub(super) fn install(_counts: Attribution) -> Result<Arc<Found>, AuditError> {
        Err(AuditError::Unsupported)
    }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "the tests fork and make raw syscalls to be audited")]
mod tests {
    use std::fs::{self, File};
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    use super::*;

    const LIMIT: Duration = Duration::from_secs(20);

    fn audited(work: impl FnOnce() + Send + 'static) -> Vec<Violation> {
        let (found, audit) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let me = current_tid();
            let audit = Audit::install(Arc::new(move |tid| tid == me)).expect("the kernel audits");
            work();
            let _ = found.send(audit);
        });
        match audit.recv_timeout(LIMIT) {
            Ok(audit) => audit.violations(),
            Err(RecvTimeoutError::Timeout) => panic!("the audited work hung for {} s", LIMIT.as_secs()),
            Err(RecvTimeoutError::Disconnected) => {
                std::panic::resume_unwind(worker.join().expect_err("the audited work failed"))
            }
        }
    }

    fn names(found: &[Violation]) -> Vec<(&str, &str)> {
        found.iter().map(|v| (v.syscall, v.detail.as_str())).collect()
    }

    #[test]
    fn path_syscalls_of_the_audited_thread_are_found_with_their_stack() {
        let dir = std::env::temp_dir().join(format!("ned-audit-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let made = dir.clone();
        let found = audited(move || {
            let file = File::open("/proc/self/status").expect("readable");
            let _ = file.metadata();
            std::thread::spawn(|| File::open("/proc/self/stat").map(drop))
                .join()
                .expect("a thread may start")
                .expect("readable");
            file.sync_all().ok();
            fs::create_dir(&made).expect("a fresh directory");
            fs::set_permissions(&made, fs::Permissions::from_mode(0o700)).expect("its owner may");
            fs::remove_dir(&made).expect("it is empty");
        });
        let names = names(&found);
        let dir = dir.to_str().expect("a UTF-8 path");
        assert!(names.contains(&("openat", "/proc/self/status")), "{names:?}");
        assert!(names.iter().any(|(syscall, _)| *syscall == "fsync"), "{names:?}");
        let made: [&[&str]; 3] = [
            &["mkdir", "mkdirat"],
            &["chmod", "fchmodat", "fchmodat2"],
            &["rmdir", "unlinkat"],
        ];
        for made in made {
            assert!(
                names
                    .iter()
                    .any(|(syscall, path)| made.contains(syscall) && *path == dir),
                "one of {made:?} on {dir}: {names:?}"
            );
        }
        assert!(
            !names.iter().any(|(_, detail)| *detail == "/proc/self/stat"),
            "another thread's syscalls do not count: {names:?}"
        );
        assert!(
            !names
                .iter()
                .any(|(syscall, _)| ["statx", "newfstatat", "clone"].contains(syscall)),
            "a stat of a descriptor and a new thread pass: {names:?}"
        );
        let open = found.iter().find(|v| v.syscall == "openat").expect("found above");
        assert!(
            open.backtrace.contains("path_syscalls_of_the_audited_thread"),
            "the stack names the caller:\n{}",
            open.backtrace
        );
    }

    #[test]
    fn a_fork_is_found_with_its_stack_and_never_deadlocks() {
        let found = audited(|| {
            // SAFETY: the child calls only _exit(2), which is async-signal-safe, so forking a process with
            // threads is sound.
            let child = unsafe { libc::fork() };
            if child == 0 {
                // SAFETY: as above.
                unsafe { libc::_exit(0) };
            }
            assert!(child > 0, "fork failed: {}", io::Error::last_os_error());
            let mut status = 0;
            // SAFETY: waits for the child just forked; `status` is valid for writes.
            unsafe { libc::waitpid(child, &raw mut status, 0) };
        });
        let fork = found
            .iter()
            .find(|v| v.syscall == "clone" || v.syscall == "fork")
            .unwrap_or_else(|| panic!("the fork is found: {found:?}"));
        assert!(
            fork.backtrace.contains("a_fork_is_found_with_its_stack"),
            "the stack names the caller:\n{}",
            fork.backtrace
        );
    }

    #[test]
    fn symbolizing_a_backtrace_on_the_audited_thread_never_deadlocks() {
        audited(|| {
            let backtrace = std::backtrace::Backtrace::force_capture().to_string();
            assert!(!backtrace.is_empty());
        });
    }

    #[test]
    fn a_path_at_a_bad_address_is_reported_without_reading_it() {
        let found = audited(|| {
            // SAFETY: openat(2) with an unmapped path address only fails with EFAULT.
            let fd = unsafe { libc::syscall(libc::SYS_openat, libc::AT_FDCWD, 8_usize, libc::O_RDONLY) };
            assert_eq!(fd, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EFAULT));
        });
        assert!(names(&found).contains(&("openat", "<bad address>")), "{found:?}");
    }
}
