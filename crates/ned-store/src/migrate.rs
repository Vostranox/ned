// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Migrate older versions in memory and back up the original once before rewriting.
//! Changes to a newer version stay in memory for the session.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::StoreError;
use crate::atomic::{STATE_FILE_MODE, suffixed};

/// Document readers report the reason with the file's path. Journal readers skip the record.
pub(crate) fn from_value<T: serde::de::DeserializeOwned>(
    v: serde_json::Value,
    from: u32,
) -> Result<T, StoreError> {
    serde_json::from_value(v)
        .map_err(|err| StoreError::corrupt(Path::new(""), format!("version {from}: {err}")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fit {
    Current,
    Older(u32),
    Newer(u32),
}

pub fn fit(found: u32, supported: u32) -> Fit {
    match found.cmp(&supported) {
        std::cmp::Ordering::Equal => Fit::Current,
        std::cmp::Ordering::Less => Fit::Older(found),
        std::cmp::Ordering::Greater => Fit::Newer(found),
    }
}

/// Returns the version to migrate from, or `None` for the current version.
pub fn check(
    path: &Path,
    format: &str,
    version: u32,
    expected: &str,
    supported: u32,
) -> Result<Option<u32>, StoreError> {
    if format != expected {
        return Err(StoreError::corrupt(
            path,
            format!("its format is `{format}`, not `{expected}`"),
        ));
    }
    match fit(version, supported) {
        Fit::Current => Ok(None),
        Fit::Older(from) => Ok(Some(from)),
        Fit::Newer(version) => Err(StoreError::NewerVersion {
            format: format.to_owned(),
            version,
        }),
    }
}

pub fn backup_path(path: &Path, version: u32) -> PathBuf {
    suffixed(path, &format!(".v{version}.bak"))
}

pub fn keep_backup(path: &Path, version: u32) -> Result<(), StoreError> {
    use ned_platform::fs::atomic;

    let backup = backup_path(path, version);
    // A previous attempt may have made the backup but failed to sync its name.
    let existing = || atomic::sync_parent(&backup).map_err(|err| StoreError::io(&backup, &err));
    if ned_platform::fs::if_present(fs::symlink_metadata(&backup))
        .map_err(|err| StoreError::io(&backup, &err))?
        .is_some()
    {
        return existing();
    }
    let Some(source) =
        ned_platform::fs::if_present(fs::File::open(path)).map_err(|err| StoreError::io(path, &err))?
    else {
        return Ok(());
    };
    match atomic::save_exclusive(&backup, source, Some(STATE_FILE_MODE)) {
        Ok(()) => Ok(()),
        // A collision with a stale temporary name alone is not a successful backup.
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            fs::symlink_metadata(&backup).map_err(|err| StoreError::io(&backup, &err))?;
            existing()
        }
        Err(err) => Err(StoreError::io(&backup, &err)),
    }
}
