// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::process::Command;
use std::time::Duration;

use ned_platform::proc::{ADOPTS_ORPHANS, inspector, zombie_children};
use ned_proc::{ExitStatus, KillPolicy};
use support::{Record, jobs, runtime, shell, wait_until};

#[test]
fn killing_a_job_reaps_its_worker_even_when_the_leader_dies_too() {
    if !ADOPTS_ORPHANS {
        return;
    }
    let rt = runtime();
    let jobs = jobs(&rt);
    let record = Record::default();
    let mut spec = shell("sleep 30 & echo $!; wait");
    spec.kill = KillPolicy::immediate();
    let handle = jobs.spawn(spec, record.sink());
    let leader = rt.block_on(handle.started()).expect("the shell starts");
    assert!(record.wait_for("\n", Duration::from_secs(5)));
    let worker: u32 = record.output().trim().parse().expect("the worker's pid");
    assert_eq!(inspector().parent(worker), Some(leader));
    handle.terminate();
    assert_eq!(rt.block_on(handle.exited()).status, ExitStatus::Signal(9));
    // The leader can finish before the kill policy confirms that the whole group is gone.
    assert!(wait_until(Duration::from_secs(3), || jobs.is_drained()));
    assert_eq!(inspector().parent(worker), None, "the worker was reaped");
}

#[test]
fn an_orphan_a_job_leaves_behind_is_reparented_and_reaped() {
    if !ned_platform::test_tools::unix_only(
        "Orphans reparented to ned and zombies are Unix's: a Windows process has no parent to inherit it.",
    ) {
        return;
    }
    let rt = runtime();
    let jobs = jobs(&rt);
    let record = Record::default();
    let handle = jobs.spawn(shell("(sleep 0.3 & echo $!); exit"), record.sink());
    assert_eq!(rt.block_on(handle.exited()).status, ExitStatus::Code(0));
    let orphan: u32 = record.output().trim().parse().expect("the orphan's pid");
    // ned on Linux, the subreaper; launchd on macOS.
    let adopter = if ADOPTS_ORPHANS { std::process::id() } else { 1 };
    assert_eq!(
        inspector().parent(orphan),
        Some(adopter),
        "the orphan's new parent"
    );
    assert!(
        wait_until(Duration::from_secs(3), || inspector().parent(orphan).is_none()),
        "the orphan exited and was reaped"
    );
    // Other tests' orphans may be between their exit and their reaping.
    assert!(
        wait_until(Duration::from_secs(3), || zombie_children().is_empty()),
        "{:?}",
        zombie_children()
    );
}

#[test]
fn a_child_a_thread_of_neds_started_keeps_its_exit_for_its_waiter() {
    if !ned_platform::test_tools::unix_only(
        "Orphans reparented to ned and zombies are Unix's: a Windows process has no parent to inherit it.",
    ) {
        return;
    }
    let rt = runtime();
    let jobs = jobs(&rt);
    // On Linux the child moves to the main thread when its spawning thread exits.
    // The orphan reaper must skip children in ned's own process group.
    let mut child = std::thread::spawn(|| {
        Command::new("/bin/sh")
            .args(["-c", "exit 3"])
            .spawn()
            .expect("sh starts")
    })
    .join()
    .expect("the thread ends");
    let pid = child.id();
    // On Linux the child's exit makes the reaper scan, and so does each job's.
    std::thread::sleep(Duration::from_millis(100));
    for _ in 0..3 {
        let job = jobs.spawn(shell("exit 0"), Record::default().sink());
        assert_eq!(rt.block_on(job.exited()).status, ExitStatus::Code(0));
    }
    assert!(
        !zombie_children().contains(&pid),
        "its waiter takes it, not the reaper"
    );
    let status = child.wait().expect("the exit status waited for its owner");
    assert_eq!(status.code(), Some(3));
}

/// The shell that starts an opener reads an empty entry of `PATH` as the document's folder.
#[test]
fn an_opener_missing_from_path_is_not_taken_from_the_documents_folder() {
    if !ned_platform::test_tools::unix_only("Windows starts an opener without a shell.") {
        return;
    }
    let rt = runtime();
    let dir = ned_platform::test_tools::Scratch::new("opener-folder").expect("the directory");
    let opener = dir.join("ned-test-opener");
    std::fs::write(&opener, "#!/bin/sh\ntouch opened\n").expect("the script");
    ned_platform::test_tools::set_mode(&opener, 0o755).expect("executable");
    let open = |path: String| {
        let env = ned_proc::EnvPolicy::new([("PATH".into(), path.into())]);
        let jobs = ned_proc::Jobs::start(rt.handle().clone(), std::sync::Arc::new(env));
        rt.block_on(jobs.expect("the spawner starts").open_detached(
            "ned-test-opener".as_ref(),
            &[],
            "notes.pdf".as_ref(),
            dir.to_path_buf(),
            ned_proc::Owner::Feature("test"),
        ))
    };
    for path in ["/usr/bin:/bin:", ":/usr/bin:/bin"] {
        let err = open(path.to_owned()).expect_err("it is not installed");
        assert!(matches!(err, ned_proc::JobError::Spawn { .. }), "{path}: {err}");
    }
    assert!(!dir.join("opened").exists());
    open(format!("/usr/bin:/bin:{}", dir.display())).expect("found on the PATH");
    assert!(
        wait_until(Duration::from_secs(5), || dir.join("opened").exists()),
        "the opener ran in the document's folder"
    );
}
