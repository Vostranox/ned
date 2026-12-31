// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Document saves and journal compactions stage replacements beside the resolved target.
//! If staging fails, the previous file stays intact.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ned_base::ErrorKind;
use ned_platform::fs::{FileId, atomic, ops};

use crate::{StoreError, unix_seconds};

/// Histories may contain secrets.
pub const STATE_FILE_MODE: u32 = 0o600;

pub const STATE_DIR_MODE: u32 = 0o700;

const ASIDE_TRIES: u32 = 1_000;

pub fn ensure_dir(dir: &Path) -> Result<(), StoreError> {
    ops::create_dir_all_mode(dir, STATE_DIR_MODE).map_err(|err| StoreError::io(dir, &err))
}

pub(crate) fn ensure_parent(path: &Path) -> Result<(), StoreError> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        ensure_dir(dir)?;
    }
    Ok(())
}

/// Existing files keep their mode. A failed directory sync after rename is logged.
pub fn write_state(path: &Path, data: &[u8]) -> Result<(), StoreError> {
    replace_state(path, data).map(drop)
}

pub(crate) fn replace_state(path: &Path, data: &[u8]) -> Result<Option<FileId>, StoreError> {
    ensure_parent(path)?;
    atomic::replace(path, data, Some(STATE_FILE_MODE)).map_err(|err| StoreError::io(path, &err))
}

pub fn rename_aside(path: &Path, label: &str) -> Result<PathBuf, StoreError> {
    keep_aside(path, label, |aside| fs::rename(path, aside))
}

pub(crate) fn keep_aside(
    path: &Path,
    label: &str,
    keep: impl Fn(&Path) -> io::Result<()>,
) -> Result<PathBuf, StoreError> {
    let stamp = unix_seconds(SystemTime::now());
    for n in 0..ASIDE_TRIES {
        let aside = if n == 0 {
            suffixed(path, &format!(".{label}-{stamp}"))
        } else {
            suffixed(path, &format!(".{label}-{stamp}-{n}"))
        };
        if ned_platform::fs::if_present(fs::symlink_metadata(&aside))
            .map_err(|err| StoreError::io(&aside, &err))?
            .is_some()
        {
            continue;
        }
        match keep(&aside) {
            Ok(()) => return Ok(aside),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(StoreError::io(&aside, &err)),
        }
    }
    Err(StoreError::Io {
        path: path.to_path_buf(),
        kind: ErrorKind::Busy,
        message: format!("{ASIDE_TRIES} names to keep it aside are taken"),
    })
}

pub(crate) fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_platform::fs::local::stat_of;

    #[test]
    fn state_files_are_private_and_unreadable_ones_move_aside() {
        let dir = std::env::temp_dir().join(format!("ned-store-atomic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("deep/state.json");
        write_state(&file, b"{}").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"{}");
        // Windows relies on the profile's inherited DACL.
        let private = |path: &std::path::Path| ned_platform::test_tools::private_to_owner(path).unwrap();
        if let Some(mode) = ned_platform::test_tools::mode(&file).unwrap() {
            assert_eq!(mode, STATE_FILE_MODE, "{mode:o}");
            let dir_mode = stat_of(&fs::metadata(dir.join("deep")).unwrap()).mode;
            assert_eq!(dir_mode, STATE_DIR_MODE, "{dir_mode:o}");
        } else {
            assert_eq!(private(&file), Some(true));
            assert_eq!(private(&dir.join("deep")), Some(true));
        }

        let first = rename_aside(&file, "corrupt").unwrap();
        write_state(&file, b"[]").unwrap();
        let second = rename_aside(&file, "corrupt").unwrap();
        assert_ne!(first, second);
        assert!(first.to_string_lossy().contains("state.json.corrupt-"));
        assert_eq!(fs::read(&second).unwrap(), b"[]");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_state_save_requires_room_for_an_atomic_replacement() {
        let dir = std::env::temp_dir().join(format!("ned-state-denied-{}", std::process::id()));
        let file = dir.join("state");
        write_state(&file, b"original").unwrap();
        if ned_platform::test_tools::mode(&dir).unwrap().is_some() {
            ops::set_permissions(&dir, 0o500).unwrap();
            let result = write_state(&file, b"changed");
            ops::set_permissions(&dir, STATE_DIR_MODE).unwrap();
            assert!(result.is_err());
            assert_eq!(fs::read(file).unwrap(), b"original");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_name_too_long_to_keep_aside_is_an_error_not_a_loop() {
        let dir = std::env::temp_dir().join(format!("ned-store-aside-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // 250 bytes fit a file name (255), not with `.corrupt-<unix time>` appended.
        let file = dir.join(format!("{}.json", "n".repeat(245)));
        fs::write(&file, "{").unwrap();
        let err = rename_aside(&file, "corrupt").unwrap_err();
        assert!(matches!(err, StoreError::Io { .. }), "{err}");
        assert!(file.exists(), "the file stays where it was");
        fs::remove_dir_all(&dir).unwrap();
    }
}
