// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep this test isolated. The hanging WSL stand-in replaces `wsl.exe` for the whole process.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use ned_platform::test_tools::FakeWsl;
use ned_proc::{ExitStatus, JobError, JobSpec};
use support::{Record, jobs, runtime, shell, wait_until};

const LIMIT: Duration = Duration::from_secs(20);

#[test]
fn a_hanging_wsl_keeps_only_the_job_that_needs_it_and_a_kill_ends_the_wait() {
    let hung = FakeWsl::hanging("wsl-job").expect("a stand-in");
    let rt = runtime();
    let jobs = jobs(&rt);
    let waiting = jobs.spawn(
        JobSpec {
            program: "cmd.exe".into(),
            args: ["/D", "/S", "/C", "\"wsl make\""].map(OsString::from).into(),
            cwd: PathBuf::from(r"\\wsl.localhost\ned-test-none\work"),
            ..shell("")
        },
        Record::default().sink(),
    );
    assert!(wait_until(LIMIT, || hung.is_running()), "wsl.exe runs");
    let other = jobs.spawn(shell("exit 0"), Record::default().sink());
    let exit = rt.block_on(async { tokio::time::timeout(LIMIT, other.exited()).await });
    assert_eq!(exit.expect("other jobs start").status, ExitStatus::Code(0));
    waiting.terminate();
    let started = rt.block_on(async { tokio::time::timeout(LIMIT, waiting.started()).await });
    assert!(matches!(
        started.expect("the kill ends the wait"),
        Err(JobError::Cancelled)
    ));
    assert!(wait_until(LIMIT, || !hung.is_running()), "wsl.exe ends");
    assert_eq!(hung.runs(), 1);
}
