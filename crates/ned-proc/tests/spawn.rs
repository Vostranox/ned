// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Call [`audited`] first in every test so the spawner inherits the syscall audit.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ned_platform::audit::{Audit, AuditError, Violation, current_tid};
use ned_platform::proc::Spawner;
use ned_proc::{ExitInfo, ExitStatus, JobError, JobSpec, KillPolicy, OutputBatch, OutputSink, Session};
use support::{Record, jobs, members_of, missing_program, pty_shell, runtime, shell, wait_until};

const SIGINT: i32 = 2;
const SIGKILL: i32 = 9;

/// Linux's `clone` flags of a `posix_spawn` (glibc's `clone(CLONE_VM | CLONE_VFORK)`).
const CLONE_VM: u64 = 0x100;
const CLONE_VFORK: u64 = 0x4000;

const CREATING: &[&str] = &["clone", "clone3", "fork", "vfork", "execve", "execveat"];

struct Audited {
    /// `None` where the audit is unsupported.
    violations: Option<Vec<Violation>>,
    caller: i32,
    spawner: i32,
    workers: Vec<i32>,
}

fn audited() -> &'static Audited {
    static AUDITED: OnceLock<Audited> = OnceLock::new();
    AUDITED.get_or_init(|| {
        std::thread::spawn(audited_spawns)
            .join()
            .expect("the audited spawns ran")
    })
}

static COUNTED: [AtomicI32; 8] = [const { AtomicI32::new(0) }; 8];

fn count(tid: i32) {
    let _ = COUNTED.iter().any(|slot| {
        slot.compare_exchange(0, tid, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    });
}

fn counted(tid: i32) -> bool {
    COUNTED.iter().any(|slot| slot.load(Ordering::SeqCst) == tid)
}

fn audited_spawns() -> Audited {
    let caller = current_tid();
    count(caller);
    let audit = match Audit::install(Arc::new(counted)) {
        Ok(audit) => Some(audit),
        Err(AuditError::Unsupported) => None,
        Err(err) => panic!("the audit installs: {err}"),
    };
    let workers: Arc<parking_lot::Mutex<Vec<i32>>> = Arc::default();
    let seen = Arc::clone(&workers);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .on_thread_start(move || {
            let tid = current_tid();
            count(tid);
            seen.lock().push(tid);
        })
        .enable_all()
        .build()
        .expect("a runtime");
    let jobs = jobs(&rt);
    let spawner = i32::try_from(Spawner::global().expect("started").thread_id()).expect("a tid");
    count(spawner);
    for spec in [
        shell("exit 0"),
        JobSpec {
            session: Session::New,
            ..shell("exit 0")
        },
        pty_shell("exit 0"),
    ] {
        let handle = jobs.spawn(spec, Record::default().sink());
        rt.block_on(handle.started()).expect("the job starts");
        assert_eq!(rt.block_on(handle.exited()).status, ExitStatus::Code(0));
    }
    let violations = audit.map(|audit| audit.violations());
    let workers = workers.lock().clone();
    Audited {
        violations,
        caller,
        spawner,
        workers,
    }
}

fn clone_flags(violation: &Violation) -> Option<u64> {
    let hex = violation.detail.strip_prefix("flags 0x")?;
    u64::from_str_radix(hex, 16).ok()
}

#[test]
fn nothing_forks_on_the_calling_thread_or_a_services_worker() {
    let audited = audited();
    let Some(violations) = &audited.violations else {
        eprintln!("the syscall audit is unsupported here; skipped");
        return;
    };
    let elsewhere: Vec<&Violation> = violations
        .iter()
        .filter(|v| CREATING.contains(&v.syscall))
        .filter(|v| v.tid == audited.caller || audited.workers.contains(&v.tid))
        .collect();
    assert!(elsewhere.is_empty(), "forks off the spawner: {elsewhere:#?}");
}

#[test]
fn every_job_starts_with_posix_spawn_on_the_spawner() {
    let audited = audited();
    let Some(violations) = &audited.violations else {
        eprintln!("the syscall audit is unsupported here; skipped");
        return;
    };
    let clones: Vec<u64> = violations
        .iter()
        .filter(|v| v.tid == audited.spawner && v.syscall == "clone")
        .filter_map(clone_flags)
        .collect();
    assert_eq!(clones.len(), 3, "one new process per job: {violations:#?}");
    let vforked = |flags: u64| flags & (CLONE_VM | CLONE_VFORK) == CLONE_VM | CLONE_VFORK;
    let jobs = ["the pipe job", "the pipe job in a session", "the PTY job"];
    for (job, flags) in jobs.iter().zip(&clones) {
        assert!(vforked(*flags), "{job} was spawned with posix_spawn: {flags:#x}");
    }
}

fn spawner() -> &'static Spawner {
    Spawner::global().expect("the spawner runs")
}

#[test]
fn a_job_cancelled_before_it_runs_never_starts() {
    audited();
    let rt = runtime();
    let jobs = jobs(&rt);
    let dir = std::env::temp_dir().join(format!("ned-test-cancelled-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    // Each job would leave a file: none may run, not even briefly before a kill.
    let handles: Vec<_> = (0..50)
        .map(|n| {
            let spec = shell(&format!("touch '{}/{n}'", dir.display()));
            spec.cancel.cancel();
            let record = Record::default();
            (jobs.spawn(spec, record.sink()), record)
        })
        .collect();
    for (handle, record) in &handles {
        assert_eq!(rt.block_on(handle.started()), Err(JobError::Cancelled));
        assert_eq!(rt.block_on(handle.exited()), ExitInfo::NOT_STARTED);
        assert_eq!(record.exits(), [ExitInfo::NOT_STARTED]);
    }
    std::thread::sleep(Duration::from_millis(200));
    let touched: Vec<_> = std::fs::read_dir(&dir)
        .expect("readable")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(touched.is_empty(), "cancelled jobs ran: {touched:?}");
}

#[test]
fn stopping_a_queued_job_withdraws_it_before_the_spawner_resumes() {
    audited();
    let rt = runtime();
    let jobs = jobs(&rt);
    let script = format!("sleep 30; : ned-test-under-way-{}", std::process::id());
    let record = Record::default();
    let paused = spawner().pause();
    let handle = jobs.spawn(shell(&script), record.sink());
    assert!(wait_until(Duration::from_secs(5), || paused.holds(&script)));
    handle.terminate();
    assert!(wait_until(Duration::from_secs(5), || handle.is_done()));
    drop(paused);
    assert_eq!(rt.block_on(handle.started()), Err(JobError::Cancelled));
    assert_eq!(record.exits(), [ExitInfo::NOT_STARTED]);
}

#[test]
fn a_job_cancelled_after_launch_runs_its_kill_policy() {
    audited();
    let rt = runtime();
    let jobs = jobs(&rt);
    let spec = JobSpec {
        kill: KillPolicy::compile(),
        ..shell("sleep 30; :")
    };
    let cancel = spec.cancel.clone();
    let record = Record::default();
    let handle = jobs.spawn(spec, record.sink());
    let pid = rt.block_on(handle.started()).expect("the job starts");
    cancel.cancel();
    let exit = rt.block_on(handle.exited());
    // On Windows Ctrl-Break can interrupt library loading before startup completes.
    assert_eq!(
        exit.status,
        ExitStatus::Signal(SIGINT),
        "the policy's first step ended it"
    );
    assert_eq!(record.exits(), [exit], "the sink heard the real end");
    assert!(
        wait_until(Duration::from_secs(2), || members_of(pid).is_empty()),
        "{:?}",
        members_of(pid)
    );
}

struct Panicking {
    in_batch: bool,
}

impl OutputSink for Panicking {
    fn batch(&mut self, _batch: OutputBatch) {
        assert!(!self.in_batch, "the sink breaks on output");
    }

    fn exited(&mut self, _info: &ExitInfo) {
        panic!("the sink breaks at the end");
    }
}

#[test]
fn a_sink_that_panics_does_not_keep_its_job_alive() {
    audited();
    let rt = runtime();
    let jobs = jobs(&rt);
    let limit = Duration::from_secs(5);
    let at_the_end = jobs.spawn(shell("exit 4"), Box::new(Panicking { in_batch: false }));
    let exit = rt
        .block_on(async { tokio::time::timeout(limit, at_the_end.exited()).await })
        .expect("the job ended");
    assert_eq!(exit.status, ExitStatus::Code(4));
    // A panic on output stops the job's I/O thread, which kills the job's group.
    let on_output = jobs.spawn(shell("echo hi; sleep 30"), Box::new(Panicking { in_batch: true }));
    let exit = rt
        .block_on(async { tokio::time::timeout(limit, on_output.exited()).await })
        .expect("the job ended");
    assert_eq!(exit.status, ExitStatus::Signal(SIGKILL));
    let never = jobs.spawn(
        JobSpec {
            program: missing_program(),
            ..shell("")
        },
        Box::new(Panicking { in_batch: false }),
    );
    assert!(
        matches!(rt.block_on(never.started()), Err(JobError::Spawn { .. })),
        "the spawn's error, not the sink's panic"
    );
    assert!(wait_until(Duration::from_secs(2), || jobs.list().is_empty()));
}
