// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::ffi::OsString;
use std::time::Duration;

use ned_platform::proc::{Pid, inspector, session_groups};
use ned_proc::{ChildContext, ExitInfo, ExitStatus, JobSpec, KillPolicy, OutputBatch, OutputSink};
use support::{Record, jobs, members_of, pty_shell, runtime, shell, wait_until};

fn foreground_command(leader: Pid) -> Pid {
    let mut foreground = None;
    let found = wait_until(Duration::from_secs(5), || {
        foreground = inspector().foreground_group(leader).filter(|g| *g != leader);
        foreground.is_some()
    });
    assert!(found, "no command in the foreground of {leader}'s terminal");
    foreground.expect("found")
}

#[test]
fn stopping_readers_of_a_tree_waits_for_them_and_preserves_other_jobs() {
    let rt = runtime();
    let jobs = jobs(&rt);
    let root = std::env::temp_dir();
    let mut reader = shell("read line");
    reader.owner = ned_proc::Owner::Feature("test.reader");
    reader.kill = KillPolicy::immediate();
    let held = jobs.spawn(reader.clone(), Record::default().sink());
    let keep = jobs.spawn(shell("read line"), Record::default().sink());
    rt.block_on(held.started()).expect("reader started");
    rt.block_on(keep.started()).expect("other job started");
    rt.block_on(jobs.stop_in(&root.join("unrelated"), &[reader.owner]));
    assert_eq!(jobs.list().len(), 2);
    rt.block_on(jobs.stop_in(&root, &[reader.owner]));
    assert_eq!(
        jobs.list().iter().map(|job| job.id).collect::<Vec<_>>(),
        [keep.id()]
    );
    keep.close_stdin();
    rt.block_on(keep.exited());
}

#[test]
fn kill_owned_by_reaches_only_that_owners_jobs() {
    let rt = runtime();
    let jobs = jobs(&rt);
    let owner = ned_proc::Owner::Feature("ned-test");
    let mine = jobs.spawn(
        JobSpec {
            owner,
            ..shell("sleep 30")
        },
        Record::default().sink(),
    );
    let other = jobs.spawn(shell("sleep 30"), Record::default().sink());
    rt.block_on(mine.started()).expect("starts");
    rt.block_on(other.started()).expect("starts");
    assert_eq!(jobs.list().len(), 2);
    jobs.kill_owned_by(&owner);
    rt.block_on(mine.exited());
    assert!(wait_until(Duration::from_secs(2), || jobs.list().len() == 1));
    assert_eq!(
        jobs.list()[0].pid,
        Some(rt.block_on(other.started()).expect("runs"))
    );
    jobs.kill_all();
    rt.block_on(other.exited());
    assert!(wait_until(Duration::from_secs(2), || jobs.list().is_empty()));
}

#[test]
fn interrupt_reaches_a_terminals_foreground_command_in_a_group_of_its_own() {
    if !ned_platform::test_tools::unix_only("job control: a Windows console has no process groups of its own")
    {
        return;
    }
    let rt = runtime();
    let jobs = jobs(&rt);
    // A shell with job control runs its command in a group of its own, the terminal's foreground group.
    let script = "set -m; trap 'echo shell-int' INT; \
                  (trap 'echo caught; exit 7' INT; echo ready; while :; do sleep 0.05; done); echo after=$?";
    let spec = JobSpec {
        kill: KillPolicy::compile(),
        ..pty_shell(script)
    };
    let record = Record::default();
    let handle = jobs.spawn(spec, record.sink());
    let pid = rt.block_on(handle.started()).expect("starts");
    assert!(
        record.wait_for("ready", Duration::from_secs(5)),
        "{}",
        record.output()
    );
    foreground_command(pid);
    handle.interrupt();
    assert!(
        record.wait_for("after=7", Duration::from_secs(5)),
        "the command caught the interrupt: {:?}",
        record.output()
    );
    assert!(record.output().contains("caught"), "{:?}", record.output());
    assert_eq!(rt.block_on(handle.exited()).status, ExitStatus::Code(0));
}

#[test]
fn a_kill_asked_while_the_output_drains_reaches_what_the_leader_left() {
    use std::sync::mpsc;

    struct HoldExit {
        draining: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    impl OutputSink for HoldExit {
        fn batch(&mut self, _: OutputBatch) {}

        fn exited(&mut self, _: &ExitInfo) {
            // Hold the job open after the supervisor has reaped the leader.
            let _ = self.draining.send(());
            let _ = self.release.recv();
        }
    }

    if !ned_platform::test_tools::unix_only("sessions: a Windows job ends with its Job Object") {
        return;
    }
    let rt = runtime();
    let jobs = jobs(&rt);
    let (draining, ready) = mpsc::channel();
    let (finish, release) = mpsc::channel();
    let sink = Box::new(HoldExit { draining, release });
    // Ignore the hang-up before forking so the worker survives even an immediate exit.
    let handle = jobs.spawn(pty_shell("trap '' HUP; sleep 30 & echo done"), sink);
    let pid = rt.block_on(handle.started()).expect("starts");
    ready
        .recv_timeout(Duration::from_secs(5))
        .expect("the leader ended");
    assert_eq!(jobs.list().len(), 1, "the output still drains");
    assert!(!session_groups(pid).is_empty(), "the worker runs");
    handle.terminate();
    assert!(!jobs.is_idle(), "a kill counts from its request on");
    assert!(
        wait_until(Duration::from_secs(3), || session_groups(pid).is_empty()),
        "nothing of the terminal's session is left: {:?}",
        session_groups(pid)
    );
    finish.send(()).expect("release the sink");
    assert_eq!(rt.block_on(handle.exited()).status, ExitStatus::Code(0));
    assert!(
        wait_until(Duration::from_secs(2), || jobs.is_idle()),
        "the escalation ended"
    );
}

fn terminal_shells(line: &str, cmd_line: &str) -> Vec<JobSpec> {
    let mut shells = vec![pty_shell(line)];
    if let Some(posix) = ned_platform::test_tools::posix_bin() {
        shells.push(JobSpec {
            program: posix.join(r"..\..\bin\bash.exe").into(),
            ..pty_shell(line)
        });
        let cmd_line = format!("\"{cmd_line}\"");
        shells.push(JobSpec {
            program: "cmd.exe".into(),
            args: ["/D", "/S", "/C", &cmd_line].map(OsString::from).into(),
            ..pty_shell("")
        });
    }
    for shell in &mut shells {
        shell.context = ChildContext::Term;
        shell.kill = KillPolicy::terminal();
    }
    shells
}

#[test]
fn the_shell_of_a_closed_terminal_starts_no_other_command() {
    let rt = runtime();
    let jobs = jobs(&rt);
    let name = format!("ned-kill-closed-{}", std::process::id());
    let next = std::env::temp_dir().join(&name);
    let _ = std::fs::remove_file(&next);
    let shown = next.to_string_lossy();
    let shells = terminal_shells(
        &format!(
            "sh -c 'echo ready; sleep 30'; echo never > '{}'",
            shown.replace('\\', "/")
        ),
        &format!(r#"cmd /c "echo ready& ping -n 30 127.0.0.1 >NUL" & echo never> {shown}"#),
    );
    for shell in shells {
        let program = shell.program.clone();
        let record = Record::default();
        let handle = jobs.spawn(shell, record.sink());
        let pid = rt.block_on(handle.started()).expect("starts");
        assert!(
            wait_until(Duration::from_secs(10), || record.output().contains("ready")),
            "{program:?} runs its first command: {}",
            record.output()
        );
        handle.terminate();
        rt.block_on(handle.exited());
        // On Windows a launcher's shell is outside the job, but its command line names the file too.
        let gone = wait_until(Duration::from_secs(10), || {
            let mut left = !members_of(pid).is_empty();
            let _ = inspector().visit_processes(&mut |process| {
                left |= process.command_line.is_some_and(|line| line.contains(&name));
                true
            });
            !left
        });
        assert!(gone, "{program:?} ended");
        assert!(!next.exists(), "{program:?} ran its next command");
    }
}

#[test]
fn dropping_a_run_future_runs_the_kill_policy() {
    let rt = runtime();
    let jobs = jobs(&rt);
    let run = jobs.run(shell("sleep 30"));
    assert!(wait_until(Duration::from_secs(5), || jobs
        .list()
        .first()
        .is_some_and(|j| j.pid.is_some())));
    let pid = jobs.list()[0].pid.expect("running");
    drop(run);
    assert!(
        wait_until(Duration::from_secs(2), || members_of(pid).is_empty()),
        "{:?}",
        members_of(pid)
    );
}
