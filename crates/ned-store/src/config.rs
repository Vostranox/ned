// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fs;
use std::path::Path;

use crate::StoreError;
use crate::atomic::ensure_dir;
use crate::lock::lock_file;

/// The user's Lua configuration files in load order, before the generated keyboard macros.
pub const LUA_FILES: [&str; 2] = ["init.lua", "local.lua"];

/// Keep the lock in the state directory so it survives file replacement.
/// Acquire it on the I/O pool and hold the handle until the write finishes.
pub fn lock_macros(path: &Path, state: &Path) -> Result<fs::File, StoreError> {
    let target = ned_platform::fs::atomic::resolve_target(path).map_err(|err| StoreError::io(path, &err))?;
    lock(&target, state, "macros")
}

/// All profiles sharing a checkout must take the same lock, even through symlinks.
/// Run on the I/O pool and keep the handle through the build and receipt write.
pub fn lock_checkouts(dir: &Path) -> Result<fs::File, StoreError> {
    ned_platform::fs::ops::create_dir_all(dir).map_err(|err| StoreError::io(dir, &err))?;
    lock_file(&dir.join(".ned.lock"))
}

/// Use the shared lock directory because the lockfile's parent may forbid new files.
pub fn lock_package_file(path: &Path, locks: &Path) -> Result<fs::File, StoreError> {
    let target = ned_platform::fs::atomic::resolve_target(path).map_err(|err| StoreError::io(path, &err))?;
    if let Some(dir) = target.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        ned_platform::fs::ops::create_dir_all(dir).map_err(|err| StoreError::io(dir, &err))?;
    }
    lock(&target, locks, "packages")
}

fn lock(target: &Path, state: &Path, label: &str) -> Result<fs::File, StoreError> {
    let name = lock_name(target, label)?;
    ensure_dir(state)?;
    lock_file(&state.join(name))
}

/// State and runtime can be two names for one directory. Take each lock once, in caller order.
pub(crate) fn lock_settings(target: &Path, dirs: &[impl AsRef<Path>]) -> Result<Vec<fs::File>, StoreError> {
    if let [dir] = dirs {
        return Ok(vec![lock(target, dir.as_ref(), "settings")?]);
    }
    let name = lock_name(target, "settings")?;
    let mut unique = Vec::with_capacity(dirs.len());
    for dir in dirs {
        let dir = dir.as_ref();
        ensure_dir(dir)?;
        let id = ned_platform::fs::local::path_id(dir).map_err(|err| StoreError::io(dir, &err))?;
        if id.is_some() && unique.iter().any(|(_, other)| *other == id) {
            continue;
        }
        unique.push((dir, id));
    }
    unique
        .into_iter()
        .map(|(dir, _)| lock_file(&dir.join(&name)))
        .collect()
}

fn lock_name(target: &Path, label: &str) -> Result<String, StoreError> {
    let canonical = fs::canonicalize(target)
        .or_else(|err| {
            // A first save can only resolve the parent. The final symlink was already followed.
            if err.kind() == std::io::ErrorKind::NotFound
                && let Some(name) = target.file_name()
            {
                let dir = target
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                return Ok(fs::canonicalize(dir)?.join(name));
            }
            Err(err)
        })
        .map_err(|err| StoreError::io(target, &err))?;
    let hash = xxhash_rust::xxh3::xxh3_64(canonical.as_os_str().as_encoded_bytes());
    Ok(format!("{label}-{hash:016x}.lock"))
}

#[cfg(test)]
mod tests {
    use ned_platform::fs::ops;
    use ned_platform::test_tools::Scratch;

    use super::*;

    #[test]
    fn package_writers_share_a_lock_outside_the_configuration() {
        use ned_platform::dirs::Dirs;
        let root = Scratch::new("package-writers").unwrap();
        let a = Dirs::under(&root, "a").unwrap();
        let b = Dirs::under(&root, "b").unwrap();
        let path = a.config().join("ned-lock.toml");
        let writer = lock_package_file(&path, a.shared_locks()).unwrap();
        assert_eq!(fs::read_dir(a.config()).unwrap().count(), 0);
        let file = fs::read_dir(b.shared_locks())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let other = ops::open_append(&file, 0o600).unwrap();
        assert!(!ops::try_lock(&other).unwrap());
        fs::write(&path, "format = 1").unwrap();
        drop(writer);
        let _writer = lock_package_file(&path, b.shared_locks()).unwrap();
        assert!(!ops::try_lock(&other).unwrap());
        assert_eq!(fs::read_dir(a.config()).unwrap().count(), 1);
    }

    #[test]
    fn macro_writers_lock_the_same_path_across_creation_and_replacement() {
        let root = Scratch::new("macro-writers").unwrap();
        let state = root.join("state");
        let config = root.join("config");
        fs::create_dir(&config).unwrap();
        let path = config.join("macros.lua");
        let writer = lock_macros(&path, &state).unwrap();
        assert_eq!(fs::read_dir(&config).unwrap().count(), 0);
        let file = fs::read_dir(&state).unwrap().next().unwrap().unwrap().path();
        let another = ops::open_append(&file, 0o600).unwrap();
        assert!(!ops::try_lock(&another).unwrap());
        crate::atomic::write_state(&path, b"first").unwrap();
        drop(writer);
        let writer = lock_macros(&path, &state).unwrap();
        crate::atomic::write_state(&path, b"second").unwrap();
        assert!(!ops::try_lock(&another).unwrap());
        drop(writer);
        assert!(ops::try_lock(&another).unwrap());
        let _other = lock_macros(&root.join("macros.lua"), &state).unwrap();
        assert_eq!(fs::read_dir(&state).unwrap().count(), 2);
    }
}
