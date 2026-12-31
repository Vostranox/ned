// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Use this test binary as the child because macOS hides the environment of system
//! binaries such as `/bin/sleep` from `KERN_PROCARGS2`.

#![cfg(all(unix, feature = "sys"))]
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ned_platform::proc::inspector;

/// Before `exec` the child shows this test's arguments.
const EXEC_LIMIT: Duration = Duration::from_secs(5);

const CHILD: &str = "NED_INSPECT_CHILD";

#[test]
fn a_child_that_sleeps_when_asked() {
    if std::env::var_os(CHILD).is_some() {
        std::thread::sleep(Duration::from_secs(30));
    }
}

#[test]
fn the_inspector_reads_a_live_childs_arguments_environment_and_directory() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("inspect-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("the scratch directory is created");
    let program = std::env::current_exe().expect("the test program's path");
    let args = ["--exact", "a_child_that_sleeps_when_asked", "--test-threads=1"];
    let mut command = Command::new(&program);
    ned_platform::test_tools::own_interrupt_group(&mut command);
    let mut child = command
        .args(args)
        .env(CHILD, "1")
        .env("NED_INSPECT_PROBE", "a b=c")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .expect("the child starts");
    let pid = child.id();
    let inspector = inspector();
    let expected: Vec<OsString> = std::iter::once(program.clone().into_os_string())
        .chain(args.iter().map(OsString::from))
        .collect();
    let deadline = Instant::now() + EXEC_LIMIT;
    while inspector.argv(pid).as_ref() != Some(&expected) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let real = |path: PathBuf| fs::canonicalize(path).ok();
    let argv = inspector.argv(pid);
    let probe = inspector.environ_var(pid, "NED_INSPECT_PROBE");
    let cwd = inspector.cwd(pid).and_then(real);
    let exe = inspector.exe(pid).and_then(real);
    let parent = inspector.parent(pid);
    let started = inspector.start_token(pid);
    let real_dir = real(dir.clone());
    let members = inspector.job_members(std::process::id(), pid);
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(members.first(), Some(&pid), "the live process group leader");
    assert_eq!(argv, Some(expected));
    assert_eq!(probe.as_deref(), Some("a b=c".as_ref()), "the environment");
    assert_eq!(
        cwd,
        Some(real_dir.expect("canonical directory")),
        "the working directory"
    );
    assert_eq!(
        exe,
        Some(real(program).expect("canonical executable")),
        "the executable"
    );
    assert_eq!(parent, Some(std::process::id()));
    assert!(started.is_some(), "a start token");
}
