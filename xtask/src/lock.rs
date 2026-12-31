// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! File locks (advisory `flock` on Unix) shared by xtask processes that open the same lock file.
//! The kernel releases the lock when the last handle closes, so a killed process leaves no stale lock.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;

use anyhow::{Context, Result};

fn open(path: &Path) -> Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))
}

pub fn acquire(path: &Path, waiting: &str) -> Result<File> {
    let file = open(path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            println!("{waiting}");
            file.lock()
                .with_context(|| format!("cannot lock {}", path.display()))?;
        }
        Err(TryLockError::Error(err)) => {
            return Err(err).with_context(|| format!("cannot lock {}", path.display()));
        }
    }
    Ok(file)
}

pub fn try_acquire(path: &Path) -> Result<Option<File>> {
    let file = open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err).with_context(|| format!("cannot lock {}", path.display())),
    }
}

/// A child spawned by another test thread can inherit the lock until `exec`,
/// briefly keeping it alive after the owning thread drops it.
#[cfg(test)]
pub fn acquire_soon(path: &Path) -> File {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(file) = try_acquire(path).unwrap() {
            return file;
        }
        assert!(Instant::now() < deadline, "{} stays locked", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TestDir;

    #[test]
    fn a_held_lock_is_busy_until_dropped() {
        let dir = TestDir::new("lock");
        let path = dir.path().join("locks/a.lock");
        let held = acquire(&path, "unused").unwrap();
        assert!(try_acquire(&path).unwrap().is_none());
        drop(held);
        drop(acquire_soon(&path));
    }
}
