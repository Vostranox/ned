// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Give each privileged copy a fresh 0600 file in a 0700 directory so other users
//! cannot read or swap the text during the administrator prompt.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::dirs::test_guard_armed;

pub const SYSTEM_OSASCRIPT: &str = "/usr/bin/osascript";

/// AppleScript's error number of a cancelled dialog (`userCanceledErr`).
const CANCELLED: &str = "(-128)";

const STAGED: &str = "staged";

const TRIES: u32 = 64;

static NEXT: AtomicU32 = AtomicU32::new(0);

#[derive(Debug)]
pub struct Staged {
    dir: PathBuf,
    file: PathBuf,
}

impl Staged {
    pub fn new() -> io::Result<Staged> {
        Staged::new_in(&std::env::temp_dir())
    }

    pub fn new_in(parent: &Path) -> io::Result<Staged> {
        let pid = std::process::id();
        let mut last = None;
        for _ in 0..TRIES {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!("ned-root-{pid}-{n}"));
            match private_dir(&dir) {
                Ok(()) => {
                    let staged = Staged {
                        file: dir.join(STAGED),
                        dir,
                    };
                    private_file(&staged.file)?;
                    return Ok(staged);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => last = Some(err),
                Err(err) => return Err(err),
            }
        }
        Err(last.unwrap_or_else(|| io::Error::other("no name for a staged file")))
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    pub fn fill(&self, bytes: &[u8]) -> io::Result<()> {
        let mut file = OpenOptions::new().write(true).truncate(true).open(&self.file)?;
        file.write_all(bytes)?;
        file.flush()
    }

    /// What a read as root left in the staged file, at most `limit` bytes, and whether it held more.
    pub fn read(&self, limit: usize) -> io::Result<(Vec<u8>, bool)> {
        let file = File::open(&self.file)?;
        let len = file.metadata()?.len();
        let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(limit).min(limit));
        file.take(limit as u64).read_to_end(&mut bytes)?;
        Ok((bytes, len > limit as u64))
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn private_dir(dir: &Path) -> io::Result<()> {
    let builder = &mut fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(builder, 0o700);
    builder.create(dir)
}

fn private_file(path: &Path) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).map(drop)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    Cancelled,
    Failed(String),
}

/// `osascript` ends diagnostics with a numeric error code in parentheses.
pub fn refusal(stderr: &str) -> Refusal {
    let last = stderr.trim().lines().last().unwrap_or("").trim();
    if last.ends_with(CANCELLED) {
        return Refusal::Cancelled;
    }
    let reason = last
        .split_once("execution error: ")
        .map_or(last, |(_, reason)| reason);
    let reason = match reason.rsplit_once(" (") {
        Some((text, code)) if code.strip_suffix(')').is_some_and(is_number) => text,
        _ => reason,
    };
    Refusal::Failed(if reason.is_empty() {
        "osascript failed".to_owned()
    } else {
        reason.to_owned()
    })
}

fn is_number(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Keep tests from opening a real administrator dialog, even through a symlink.
pub fn guard(program: &Path) -> io::Result<()> {
    if !test_guard_armed() {
        return Ok(());
    }
    let system = Path::new(SYSTEM_OSASCRIPT);
    let same = program == system
        || fs::canonicalize(program)
            .ok()
            .zip(fs::canonicalize(system).ok())
            .is_some_and(|(a, b)| a == b);
    if same {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the test guard keeps the administrator dialog: put a stand-in osascript first on PATH",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_staged_file_is_private_and_goes_with_its_directory() {
        let staged = Staged::new().expect("staged");
        let dir = staged.path().parent().unwrap().to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(staged.path()), 0o600);
        }
        staged.fill(b"0123456789").unwrap();
        assert_eq!(staged.read(64).unwrap(), (b"0123456789".to_vec(), false));
        assert_eq!(staged.read(4).unwrap(), (b"0123".to_vec(), true));
        staged.fill(b"ab").unwrap();
        assert_eq!(
            staged.read(2).unwrap(),
            (b"ab".to_vec(), false),
            "a fill replaces the whole"
        );
        let other = Staged::new().expect("a second one");
        assert_ne!(other.path(), staged.path());
        drop(staged);
        assert!(!dir.exists());
    }

    #[test]
    fn tests_never_run_the_systems_osascript() {
        let err = guard(Path::new(SYSTEM_OSASCRIPT)).expect_err("the system's");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        guard(Path::new("/tmp/stand-in/osascript")).expect("a stand-in");
    }
}
