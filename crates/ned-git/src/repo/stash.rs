// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Stash pushes can fail during cleanup after publishing the stash. Git's stash drop takes a
//! reflog position with no expected object ID. With the files backend we can check both under
//! Git's own locks, even for packed refs. Other ref backends must keep the stash.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use gix::lock::{File, acquire::Fail};
use ned_base::{CancelToken, CpuPool, ErrorKind, Prio};
use ned_proc::{ExitInfo, ExitStatus, OutputStream};
use tokio::sync::oneshot;

use super::class::Classes;
use crate::cli::{GitOutput, Input, Invocation, Runner, Watcher, failure_message};
use crate::error::GitError;
use crate::ops::{WriteOp, paths_fit};
use crate::parse::log::StashEntry;

pub(super) fn is_push(inv: &Invocation) -> bool {
    matches!(inv.args(), [stash, push, ..] if stash == "stash" && push == "push")
}

/// Even with NUL-separated stdin, Git passes the paths as arguments to a child after saving.
/// Only the local command line limit is known here.
pub(super) fn check_paths(op: &WriteOp, runner: &Runner) -> Result<(), GitError> {
    let paths = op.touched();
    if paths.is_empty() || !is_push(op.invocation()) || crate::remote::is_remote(runner.cwd()) {
        return Ok(());
    }
    let fits = match ned_platform::proc::posix_arg_max() {
        Some(limit) => cleanup_fits(op, runner, limit),
        None => paths_fit(paths.iter()),
    };
    if fits {
        return Ok(());
    }
    let message = if ned_platform::RUNNING_ON_WINDOWS {
        "This selection is too large to stash safely on Windows. Select fewer files."
    } else {
        "This selection is too large to stash safely. Select fewer files."
    };
    Err(GitError::Io {
        kind: ErrorKind::InvalidArgument,
        message: message.into(),
    })
}

fn cleanup_fits(op: &WriteOp, runner: &Runner, limit: usize) -> bool {
    let paths = op.touched();
    let bytes: usize = paths
        .iter()
        .map(|p| p.as_bytes().len() + 1 + size_of::<usize>())
        .sum();
    if bytes > limit / 2 {
        return false;
    }
    let inv = op.invocation();
    // Allow for Git's pathspec prefixes and extra environment variables when expanding stdin.
    // Paths passed directly in argv already count toward the command size.
    let extra = if matches!(inv.stdin(), Input::Bytes(_)) {
        bytes
    } else {
        0
    };
    let reserve = 8192 + runner.cwd().as_os_str().len() + paths.len() * b":(literal,prefix:0)".len();
    runner.posix_exec_bytes(inv) + extra + reserve <= limit
}

/// Worktrees share refs/stash. Even a new tip cannot tell us whose push saved it.
pub(super) const CHECK_STASH: &str = "Git may have saved a stash. Check its contents and the working tree before retrying or discarding changes.";

/// A lock error can be retried only if this attempt left the stash tip unchanged.
pub(super) async fn push(
    runner: &Runner,
    inv: &Invocation,
    cancel: &CancelToken,
    watcher: Option<Watcher>,
) -> Result<GitOutput, GitError> {
    let before = runner.stash_tip(inv, cancel).await?;
    let out = runner.run_watching(inv, cancel.clone(), watcher).await?;
    if out.success() {
        return Ok(out);
    }
    match runner.stash_tip(inv, cancel).await {
        Ok(after) if after == before => Ok(out),
        Ok(_) | Err(_) => Err(uncertain_push(inv, out)),
    }
}

fn uncertain_push(inv: &Invocation, out: GitOutput) -> GitError {
    let reason = failure_message(&out.stdout, &out.stderr, out.exit.status);
    GitError::Failed {
        command: inv.command().into(),
        status: out.exit.status,
        message: format!("{CHECK_STASH} {reason}").into(),
        stdout: out.stdout,
        stderr: out.stderr,
    }
}

pub(super) fn position(selector: &str) -> Option<usize> {
    selector.strip_prefix("stash@{")?.strip_suffix('}')?.parse().ok()
}

fn kept(why: impl std::fmt::Display) -> GitError {
    GitError::Io {
        kind: ErrorKind::Unsupported,
        message: format!("Cannot safely drop stash ({why}). Stash kept.").into(),
    }
}

pub(super) async fn drop_stash(
    cpu: &CpuPool,
    common: &Path,
    runner: &Runner,
    stash: StashEntry,
    cancel: CancelToken,
) -> Result<GitOutput, GitError> {
    if crate::remote::is_remote(common) {
        return Err(kept("remote repository"));
    }
    let index = position(&stash.selector).ok_or_else(|| kept("invalid stash position"))?;
    let common = common.to_owned();
    let started = std::time::Instant::now();
    // `parse::log::dropped_oid` reads the dropped commit from this line.
    let oid = stash.oid.clone();
    let stdout = format!("Dropped refs/{} ({oid})\n", stash.selector);
    let stop = cancel.clone();
    // Cancellation may prevent a drop, but the lane must await a mutation already in progress.
    let last = cpu
        .run(Prio::Io, CancelToken::detached(), move |_| {
            stop.check()?;
            remove(&common, index, &stash, &stop)
        })
        .await
        .map_err(|_| GitError::Cancelled)??;
    if let Some((log, expected)) = last {
        let mut out = delete_last(cpu, runner, &oid, log, expected, cancel).await?;
        out.stdout = stdout.into();
        return Ok(out);
    }
    Ok(GitOutput {
        exit: ExitInfo {
            status: ExitStatus::Code(0),
            duration: started.elapsed(),
            core_dumped: false,
        },
        stdout: stdout.into(),
        stderr: Default::default(),
        truncated: false,
        edit_cancelled: false,
    })
}

/// Another writer can push and then store the same tip again. Compare the entire
/// one-entry log while Git holds the ref lock, after the prepared hook succeeds.
async fn delete_last(
    cpu: &CpuPool,
    runner: &Runner,
    oid: &str,
    log: PathBuf,
    expected: Vec<u8>,
    cancel: CancelToken,
) -> Result<GitOutput, GitError> {
    let inv = Invocation::new(Classes::REFS, ["update-ref", "--no-deref", "--stdin"])
        .user_command()
        .input(Input::Open);
    let (tx, ready) = oneshot::channel();
    let mut prepared = Some(tx);
    let mut reply = Vec::new();
    let watcher: Watcher = Box::new(move |stream, bytes| {
        const OK: &[u8] = b"start: ok\nprepare: ok\n";
        if stream != OutputStream::Stdout || prepared.is_none() {
            return;
        }
        reply.extend(bytes.iter().copied().filter(|&b| b != b'\r'));
        if !OK.starts_with(&reply) {
            prepared = None;
        } else if reply == OK
            && let Some(tx) = prepared.take()
        {
            let _ = tx.send(());
        }
    });
    let started = runner.start_job(&inv, cancel.clone(), Some(watcher)).await?;
    let job = started.handle();
    let guard = job.terminate_on_drop();
    let decision = async {
        job.write(format!("start\ndelete refs/stash {oid}\nprepare\n").into())?;
        let prepared = tokio::select! {
            signal = ready => signal.is_ok(),
            _ = job.exited() => false,
        };
        if !prepared {
            return Err(kept("ref deletion was not prepared"));
        }
        let current = cpu
            .run(Prio::Io, cancel.clone(), move |_| read(&log))
            .await?
            .map_err(kept)?;
        if current != expected {
            return Err(kept("the stash list changed"));
        }
        cancel.check()?;
        job.write("commit\n".into())?;
        Ok(())
    }
    .await;
    // EOF aborts an explicit transaction unless Git received the commit.
    job.close_stdin();
    let out = started.finish().await;
    guard.disarm();
    let out = out?.checked("stash drop")?;
    decision?;
    if !out.stdout.trim_ascii_end().ends_with(b"commit: ok") {
        return Err(GitError::parse("update-ref", "missing commit acknowledgement"));
    }
    Ok(out)
}

fn lock(path: &Path) -> Result<File, GitError> {
    File::acquire_to_update_resource(path, Fail::Immediately, None, 0).map_err(kept)
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    fs::read(path)
}

fn optional_ref(path: &Path) -> Result<Option<Vec<u8>>, GitError> {
    match read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(kept(err)),
    }
}

fn packed_stash(bytes: &[u8], width: usize) -> Result<Option<&[u8]>, GitError> {
    let mut found = None;
    let mut at = 0;
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let end = at + line.len();
        if let Some(oid) = line.trim_ascii_end().strip_suffix(b" refs/stash") {
            // A stash points directly to a commit.
            if found.is_some()
                || oid.len() != width
                || !oid.iter().all(u8::is_ascii_hexdigit)
                || bytes.get(end) == Some(&b'^')
            {
                return Err(kept("packed stash ref"));
            }
            found = Some(oid);
        }
        at = end;
    }
    Ok(found)
}

/// Reflog records are oldest first. Leave a sole record for Git's ref transaction.
fn remove(
    common: &Path,
    index: usize,
    stash: &StashEntry,
    cancel: &CancelToken,
) -> Result<Option<(PathBuf, Vec<u8>)>, GitError> {
    let reference = common.join("refs/stash");
    let log = common.join("logs/refs/stash");
    let mut tip = lock(&reference)?;
    let mut updated = lock(&log)?;
    let loose = optional_ref(&reference)?;
    let bytes = read(&log).map_err(kept)?;
    let entries: Vec<_> = bytes.split_inclusive(|b| *b == b'\n').collect();
    let expected = stash.oid.as_bytes();
    let n = expected.len();
    let bad = || kept("unrecognized stash reflog");
    if !matches!(n, 40 | 64) || !bytes.ends_with(b"\n") {
        return Err(bad());
    }
    let changed = || kept("the stash list changed");
    let at = entries
        .len()
        .checked_sub(index.saturating_add(1))
        .ok_or_else(changed)?;
    let mut ids: Vec<&[u8]> = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let record = gix::refs::file::log::LineRef::from_bytes(entry).map_err(kept)?;
        if record.previous_oid.len() != n || record.new_oid.len() != n {
            return Err(bad());
        }
        let oid: &[u8] = record.new_oid.as_ref();
        let subject: &[u8] = record.message.as_ref();
        // Only the chosen slot may match both the object and its reflog subject.
        let same = oid == expected && String::from_utf8_lossy(subject) == stash.message.as_str();
        if same != (i == at) {
            return Err(changed());
        }
        ids.push(oid);
    }
    if entries.len() == 1 {
        return Ok(Some((log, bytes)));
    }
    // A loose ref shadows an older packed value.
    let packed_path = common.join("packed-refs");
    let _packed_lock;
    let packed = if loose.is_none() {
        _packed_lock = lock(&packed_path)?;
        optional_ref(&packed_path)?.unwrap_or_default()
    } else {
        Vec::new()
    };
    let current = loose
        .as_deref()
        .map(<[u8]>::trim_ascii)
        .or(packed_stash(&packed, n)?)
        .ok_or_else(changed)?;
    if ids.last().copied() != Some(current) {
        return Err(changed());
    }
    for (i, entry) in entries.iter().enumerate() {
        if i == at {
            continue;
        }
        if i == at + 1 {
            // As in `reflog delete --rewrite`, the next entry must point to its new predecessor.
            let parent = if at == 0 { &[b'0'; 64][..n] } else { ids[at - 1] };
            updated.write_all(parent).map_err(kept)?;
            updated.write_all(&entry[n..]).map_err(kept)?;
        } else {
            updated.write_all(entry).map_err(kept)?;
        }
    }
    if index == 0 {
        tip.write_all(ids[at - 1]).map_err(kept)?;
        tip.write_all(b"\n").map_err(kept)?;
    }
    cancel.check()?;
    updated.commit().map_err(kept)?;
    if index == 0
        && let Err(err) = tip.commit()
    {
        // The failed commit still owns refs/stash.lock. Restore the reflog before releasing it.
        let mut restore = lock(&log)?;
        restore.write_all(&bytes).map_err(|e| GitError::io(&log, &e))?;
        restore.commit().map_err(GitError::repository)?;
        return Err(kept(err));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::parse::quoted_path::RepoPath;

    #[tokio::test]
    async fn cancelling_a_stash_drop_waits_for_the_worker_to_acknowledge_it() {
        let cpu = CpuPool::new(ned_base::PoolConfig {
            io_workers: 1,
            cpu_permits: 1,
        });
        let (release, wait) = std::sync::mpsc::channel();
        let held = cpu.run(Prio::Io, CancelToken::detached(), move |_| wait.recv());
        let cancel = CancelToken::detached();
        let runner = Runner::new(
            ned_proc::Jobs::null(),
            "git".into(),
            "unused".into(),
            Arc::default(),
        );
        let mut drop = std::pin::pin!(drop_stash(
            &cpu,
            Path::new("unused"),
            &runner,
            StashEntry {
                selector: "stash@{0}".into(),
                oid: "a".repeat(40),
                ..Default::default()
            },
            cancel.clone()
        ));
        assert!(futures_util::poll!(&mut drop).is_pending());
        cancel.cancel();
        assert!(
            futures_util::poll!(&mut drop).is_pending(),
            "the lane must still own the write"
        );
        release.send(()).unwrap();
        held.await.unwrap().unwrap();
        assert!(matches!(drop.await, Err(GitError::Cancelled)));
    }

    #[test]
    fn local_stash_cleanup_checks_the_hosts_argument_limit_before_saving() {
        let runner =
            |dir: &str| Runner::new(ned_proc::Jobs::null(), "git".into(), dir.into(), Arc::default());
        let local = &runner("repo");
        let files = vec![RepoPath::from_bytes(&[b'x'; 200]); 20_000];
        let large = WriteOp::stash_push(&["-u".into()], Some(&files));
        assert!(check_paths(&large, local).is_err());
        assert!(check_paths(&large, &runner("/ssh:dev:/repo")).is_ok());
        ned_platform::fs::ssh::register_method(ned_platform::remote::wsl::METHOD);
        assert!(check_paths(&large, &runner("/wsl:Debian:/repo")).is_ok());
        // Forty paths exceed the batch wrapper's budget. Two hundred also exceed the CreateProcessW limit.
        for count in [40, 200] {
            let medium = WriteOp::stash_push(&[], Some(&files[..count]));
            assert_eq!(
                check_paths(&medium, local).is_err(),
                ned_platform::RUNNING_ON_WINDOWS
            );
        }
        let small = WriteOp::stash_push(&[], Some(&files[..2]));
        assert!(check_paths(&small, local).is_ok());
        assert!(check_paths(&WriteOp::stash_push(&[], None), local).is_ok());
        assert!(check_paths(&WriteOp::stage_untracked(&files, false), local).is_ok());
    }

    #[test]
    fn an_uncertain_stash_keeps_gits_output() {
        let op = WriteOp::stash_push(&["-u".into()], Some(&[RepoPath::from("a")]));
        let out = GitOutput {
            exit: ExitInfo {
                status: ExitStatus::Code(1),
                ..ExitInfo::NOT_STARTED
            },
            stdout: "Arbeitsverzeichnis und Index gespeichert\n".into(),
            stderr: "error: cannot spawn git: Filename too long\n".into(),
            truncated: false,
            edit_cancelled: false,
        };
        let GitError::Failed {
            message,
            stdout,
            stderr,
            ..
        } = uncertain_push(op.invocation(), out.clone())
        else {
            panic!("a saved stash must not be retried")
        };
        assert!(message.contains(CHECK_STASH) && message.contains("Filename too long"));
        assert_eq!((stdout, stderr), (out.stdout, out.stderr));
    }
}
