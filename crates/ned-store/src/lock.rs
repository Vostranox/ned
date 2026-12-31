// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! On Windows, lock a byte beyond EOF because locking the data would block readers.
//! After a lock timeout, stores leave pending writes for a later attempt.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ned_base::ErrorKind;
use ned_platform::fs::ops;

use crate::StoreError;

pub const LOCK_WAIT: Duration = Duration::from_secs(5);

/// A short write may finish while the waiter yields.
const SPINS: u32 = 1_000;

/// Locks a stable sibling across a read and replacement. Closing the handle releases the lock.
pub(crate) fn lock_sibling(path: &Path) -> Result<File, StoreError> {
    lock_file(&sibling(path))
}

fn sibling(path: &Path) -> PathBuf {
    crate::atomic::suffixed(path, ".lock")
}

/// Exit cleanup cannot wait for a writer.
pub(crate) fn try_lock_sibling(path: &Path) -> Option<File> {
    let file = open_lock(&sibling(path)).ok()?;
    ops::try_lock(&file).ok()?.then_some(file)
}

fn open_lock(path: &Path) -> Result<File, StoreError> {
    ops::open_append(path, crate::atomic::STATE_FILE_MODE).map_err(|err| StoreError::io(path, &err))
}

pub(crate) fn lock_file(path: &Path) -> Result<File, StoreError> {
    let file = open_lock(path)?;
    lock_exclusive(&file, path)?;
    Ok(file)
}

#[derive(Debug)]
pub struct FileLock<'a> {
    file: &'a File,
}

impl<'a> FileLock<'a> {
    pub fn exclusive(file: &'a File, path: &Path) -> Result<Self, StoreError> {
        lock_exclusive(file, path)?;
        Ok(Self { file })
    }
}

/// Returns `Busy` after [`LOCK_WAIT`].
pub fn lock_exclusive(file: &File, path: &Path) -> Result<(), StoreError> {
    let start = Instant::now();
    let mut attempts = 0u32;
    loop {
        match ops::try_lock(file) {
            Ok(true) => return Ok(()),
            Err(err) => return Err(StoreError::io(path, &err)),
            Ok(false) if start.elapsed() >= LOCK_WAIT => {
                return Err(StoreError::Io {
                    path: path.to_path_buf(),
                    kind: ErrorKind::Busy,
                    message: format!("locked by another ned for {} s", LOCK_WAIT.as_secs()),
                });
            }
            Ok(false) => {
                attempts = attempts.saturating_add(1);
                if attempts < SPINS {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }
}

impl Drop for FileLock<'_> {
    fn drop(&mut self) {
        // Closing the file releases the lock anyway; an error here leaves nothing to do.
        let _ = ops::unlock(self.file);
    }
}
