// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Stopping a directory job from its listing or output after its invocation releases the input gate.

pub(crate) use ned_platform::fs::ssh::same_host;
use ned_platform::fs::ssh::{RemoteName, SshVfs, is_remote};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use ned_base::{BufferId, CancelToken};
use ned_core::command::dispatch::{CommandEnd, PostInvocationHook};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CmdError, Cx, Editor};

/// Weak references keep finished jobs from intercepting quits.
#[derive(Default)]
struct BufferJobs(Vec<Weak<CancelToken>>);

impl BufferJobs {
    fn attach(&mut self, job: &Rc<CancelToken>) {
        self.0.retain(|held| held.strong_count() > 0);
        self.0.push(Rc::downgrade(job));
    }

    fn stop_latest(&self) {
        if let Some(job) = self
            .0
            .iter()
            .rev()
            .filter_map(Weak::upgrade)
            .find(|job| !job.is_cancelled())
        {
            job.cancel();
        }
    }
}

/// Lets a quit in `buf` (`keyboard.quit_dwim`) cancel `job`, for as long as the caller keeps `job`.
pub(crate) fn stop_on_quit(ed: &mut Editor, buf: BufferId, job: &Rc<CancelToken>) {
    if let Some(buffer) = ed.buffers.get_mut(buf) {
        buffer.ext.get_or_default::<BufferJobs>().attach(job);
    }
}

struct QuitJob;

impl PostInvocationHook for QuitJob {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        let outcome = &ended.outcome;
        let ed = cx.editor();
        if matches!(outcome, Err(CmdError::Quit))
            && ed.reg.commands.id("keyboard.quit_dwim") == Some(inv.command)
            && let Some(buffer) = ed.buffers.get(inv.buffer)
            && let Some(jobs) = buffer.ext.get::<BufferJobs>()
        {
            jobs.stop_latest();
        }
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.post_invocation(Rc::new(QuitJob));
    Ok(())
}

pub(crate) fn home(hosts: Option<&SshVfs>, path: &Path) -> Option<PathBuf> {
    let remote = RemoteName::parse(path)?;
    Some(hosts?.probe(&remote)?.home.clone())
}

/// The host interprets relative names under its home, regardless of the job's working directory. A name that
/// would mean another file there is refused ([`RemoteName::operand`]).
pub(crate) fn operand(path: &Path, home: Option<&Path>) -> io::Result<OsString> {
    if !is_remote(path) {
        return Ok(path.into());
    }
    let remote = RemoteName::operand(path)?;
    if remote.path().as_os_str().is_empty() || ned_platform::path::is_posix_absolute(remote.path()) {
        return Ok(remote.host_path(Path::new("/")).into_os_string());
    }
    let home = home
        .filter(|p| ned_platform::path::is_posix_absolute(p))
        .ok_or(io::ErrorKind::NotConnected)?;
    Ok(remote.host_path(home).into_os_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_paths_and_destination_hosts_are_checked_separately() {
        use std::path::Path;
        let a = Path::new("/ssh:a:/dir/x.7z");
        assert!(same_host(a, Path::new("/ssh:a:/out")));
        assert!(!same_host(a, Path::new("/ssh:b:/out")));
        assert!(!same_host(a, Path::new("/out")));
        assert_eq!(operand(a, None).unwrap(), "/dir/x.7z");
        assert_eq!(operand(Path::new("/ssh:a:/out"), None).unwrap(), "/out");
        for path in ["/ssh:a:out", "/ssh:a:~/out"] {
            let path = Path::new(path);
            assert_eq!(
                operand(path, Some(Path::new("/home/me"))).unwrap(),
                "/home/me/out"
            );
            assert!(operand(path, None).is_err());
        }
    }

    /// On Windows ned cannot write a host's `notes\plan`. The name it lists instead is another file's.
    #[test]
    fn a_name_the_host_has_with_a_backslash_never_becomes_another_files() {
        let listed =
            Path::new("/ssh:a:/dir").join(ned_platform::remote::names::host_path_of_bytes(b"notes\\plan"));
        let operand = operand(&listed, None);
        if ned_platform::RUNNING_ON_WINDOWS {
            assert_eq!(operand.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        } else {
            assert_eq!(operand.unwrap(), "/dir/notes\\plan");
        }
    }
}
