// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Running external programs with errors that name the command line, and bounded runs that clean up
//! their process group.

use std::env;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use ned_platform::machine_load::ProcessTree;

pub fn describe(cmd: &Command) -> String {
    let mut line = cmd.get_program().to_string_lossy().into_owned();
    for arg in cmd.get_args() {
        line.push(' ');
        line.push_str(&arg.to_string_lossy());
    }
    line
}

pub fn status(cmd: &mut Command) -> Result<ExitStatus> {
    cmd.status()
        .with_context(|| format!("cannot run `{}`", describe(cmd)))
}

pub fn run(cmd: &mut Command) -> Result<()> {
    let status = status(cmd)?;
    if !status.success() {
        bail!("`{}` failed ({status})", describe(cmd));
    }
    Ok(())
}

pub fn output(cmd: &mut Command) -> Result<Output> {
    cmd.stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run `{}`", describe(cmd)))
}

pub fn stdout(cmd: &mut Command) -> Result<String> {
    let out = stdout_bytes(cmd)?;
    String::from_utf8(out).with_context(|| format!("`{}` printed invalid UTF-8", describe(cmd)))
}

pub fn stdout_bytes(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = output(cmd)?;
    if !out.status.success() {
        bail!(
            "`{}` failed ({}): {}",
            describe(cmd),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// The first regular file called `program` on `PATH`. Execute permissions are not checked.
pub fn which(program: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

#[derive(Debug)]
pub struct Bounded {
    /// The exit status, or `None` when the run hit its time limit and was killed.
    pub status: Option<ExitStatus>,
    /// Captured stdout followed by stderr.
    pub log: String,
    pub elapsed: Duration,
}

/// On Unix the kernel closes the watchdog pipe even if xtask dies without cleanup.
/// The run has its own group, so Ctrl-C can kill xtask without signalling the run.
/// The watchdog can only kill processes still in the group. PTY sessions may leave it.
/// On Windows the child starts suspended so it cannot spawn descendants before joining the job.
#[derive(Debug)]
pub struct ProcessGroup {
    watchdog: Option<Child>,
    tree: ProcessTree,
}

impl ProcessGroup {
    pub fn new() -> Result<ProcessGroup> {
        Ok(ProcessGroup {
            watchdog: group::watchdog()?,
            tree: ProcessTree::new().context("cannot make the run's Job Object")?,
        })
    }

    fn prepare(&self, cmd: &mut Command) -> Result<()> {
        self.tree.prepare(cmd);
        match &self.watchdog {
            Some(watchdog) => group::join(cmd, watchdog),
            None => Ok(()),
        }
    }

    fn adopt(&self, child: &mut Child) -> Result<()> {
        self.tree
            .adopt(child)
            .context("cannot put the run in its Job Object")
    }

    fn kill(&mut self) {
        if let Some(mut watchdog) = self.watchdog.take() {
            // End of file on its stdin makes the watchdog kill the group, itself included.
            drop(watchdog.stdin.take());
            let _ = watchdog.wait();
        }
        self.tree.kill();
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(unix)]
mod group {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    use anyhow::{Context, Result};

    /// Only pipe closure should end the group, even when signals reach the whole group.
    const WATCHDOG: &str = "trap '' HUP INT QUIT TERM; read -r line; kill -s KILL 0";

    pub fn watchdog() -> Result<Option<Child>> {
        let child = Command::new("sh")
            .args(["-c", WATCHDOG])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .context("cannot start the process-group watchdog (`sh`)")?;
        Ok(Some(child))
    }

    pub fn join(cmd: &mut Command, watchdog: &Child) -> Result<()> {
        let leader = i32::try_from(watchdog.id()).context("the watchdog's process id is out of range")?;
        cmd.process_group(leader);
        Ok(())
    }
}

#[cfg(not(unix))]
mod group {
    use std::process::{Child, Command};

    use anyhow::Result;

    pub fn watchdog() -> Result<Option<Child>> {
        Ok(None)
    }

    pub fn join(_: &mut Command, _: &Child) -> Result<()> {
        Ok(())
    }
}

/// Log to files so a full pipe cannot block the child. Kill remaining group members
/// even when the child exits before the timeout.
pub fn run_bounded(cmd: &mut Command, limit: Duration, log_dir: &Path) -> Result<Bounded> {
    run_bounded_in(ProcessGroup::new()?, cmd, limit, log_dir)
}

/// Create the group before arming instruction counters to exclude the watchdog.
pub fn run_bounded_in(
    mut group: ProcessGroup,
    cmd: &mut Command,
    limit: Duration,
    log_dir: &Path,
) -> Result<Bounded> {
    let (out_path, err_path) = (log_dir.join("stdout.log"), log_dir.join("stderr.log"));
    let create =
        |path: &Path| File::create(path).with_context(|| format!("cannot create {}", path.display()));
    cmd.stdin(Stdio::null())
        .stdout(create(&out_path)?)
        .stderr(create(&err_path)?);
    group.prepare(cmd)?;
    let started = Instant::now();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("cannot run `{}`", describe(cmd)))?;
    group.adopt(&mut child)?;
    let status = loop {
        if let Some(status) = child.try_wait().context("cannot wait for a child")? {
            break Some(status);
        }
        if started.elapsed() >= limit {
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let elapsed = started.elapsed();
    group.kill();
    if status.is_none() {
        // Without a process group this is the only kill. Otherwise the child may already be gone.
        let _ = child.kill();
        child.wait().context("cannot reap a killed child")?;
    }
    // An unreadable log must remain distinguishable from an empty one.
    let read = |path: &Path| {
        fs::read(path)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .with_context(|| format!("cannot read {}", path.display()))
    };
    Ok(Bounded {
        status,
        log: read(&out_path)? + &read(&err_path)?,
        elapsed,
    })
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    fn bounded(dir: &TestDir, script: &str, limit: Duration) -> (Bounded, String) {
        let pid_file = dir.path().join("background.pid");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "sh"]).arg(&pid_file);
        let run = run_bounded(&mut cmd, limit, dir.path()).unwrap();
        let pid = fs::read_to_string(&pid_file).unwrap().trim().to_owned();
        (run, pid)
    }

    fn ends(pid: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let state = Command::new("ps")
                .args(["-o", "stat=", "-p", pid])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&state.stdout);
            if state.trim().is_empty() || state.trim_start().starts_with('Z') {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn the_time_limit_ends_the_whole_group() {
        let dir = TestDir::new("bounded-limit");
        let script = "sleep 30 & echo $! > \"$1\"; echo started; echo oops >&2; sleep 30";
        let (run, background) = bounded(&dir, script, Duration::from_millis(300));
        assert!(run.status.is_none());
        assert!(run.elapsed < Duration::from_secs(10), "{:?}", run.elapsed);
        assert_eq!(run.log, "started\noops\n");
        assert!(ends(&background), "the background process {background} survived");
    }

    #[test]
    fn processes_a_finished_run_leaves_behind_are_ended() {
        let dir = TestDir::new("bounded-leftover");
        let (run, background) = bounded(&dir, "sleep 30 & echo $! > \"$1\"", Duration::from_secs(60));
        assert!(run.status.is_some_and(|s| s.success()));
        assert!(ends(&background), "the background process {background} survived");
    }
}
