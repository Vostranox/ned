// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Opt-in tests of the real system trash. On Windows the scratch entries stay
//! in the Recycle Bin. On macOS, cleanup may require Full Disk Access.

#![cfg(all(any(windows, target_os = "macos"), feature = "sys"))]
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::fs;
use std::io;
use std::path::PathBuf;

/// Keep the file open so cleanup can distinguish it from a user's file with the same name.
#[cfg(target_os = "macos")]
struct TrashCopy(PathBuf, fs::File);

#[cfg(target_os = "macos")]
impl Drop for TrashCopy {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        let Ok(here) = self.0.symlink_metadata() else {
            return;
        };
        let Ok(original) = self.1.metadata() else { return };
        if (here.dev(), here.ino()) != (original.dev(), original.ino()) {
            return;
        }
        match fs::remove_file(&self.0) {
            Ok(()) => println!("found in the Trash and removed: {}", self.0.display()),
            Err(err) => println!("the Trash's copy stays ({}): {err}", self.0.display()),
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "moves a file to the user's Trash: run by hand on a Mac with NED_TRASH_CHECK_DIR"]
fn a_scratch_file_goes_to_the_users_trash() {
    let dir = PathBuf::from(std::env::var_os("NED_TRASH_CHECK_DIR").expect("NED_TRASH_CHECK_DIR"));
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    let name = format!("ned-trash-check-{}.txt", std::process::id());
    let file = dir.join(&name);
    use std::io::Write;
    let mut handle = fs::File::create_new(&file).expect("exclusive file");
    handle.write_all(b"a file for the Trash\n").expect("written");
    let entry = ned_platform::fs::local::entry_id(&file).expect("its identity");
    ned_platform::trash::trash(&file, &entry).expect("trashed");
    let _copy = TrashCopy(home.join(".Trash").join(&name), handle);
    assert!(!file.exists(), "the file left its directory");
    let err = ned_platform::trash::trash(&file, &entry).expect_err("gone");
    assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
}

#[cfg(windows)]
#[test]
#[ignore = "moves a file and folder to the Recycle Bin on the drive of NED_TRASH_CHECK_DIR"]
fn a_file_and_a_nonempty_folder_reach_the_recycle_bin() -> io::Result<()> {
    use std::io::Write;

    use ned_platform::fs::{REPLACED, local::entry_id};
    use ned_platform::ipc::{UserId, current_user};
    use ned_platform::trash::trash;

    let dir = PathBuf::from(std::env::var_os("NED_TRASH_CHECK_DIR").expect("NED_TRASH_CHECK_DIR"));
    let volume = fs::canonicalize(&dir)?;
    let root = volume.ancestors().last().expect("drive root");
    let Some(UserId::Sid(sid)) = current_user() else {
        return Err(io::Error::other("no user SID"));
    };
    let bin = root.join("$Recycle.Bin").join(sid.as_ref());
    let folder = dir.join(format!("ned trash 猫-{}", std::process::id()));
    fs::create_dir(&folder)?;
    let file = folder.join("one file.txt");
    fs::File::create_new(&file)?.write_all(b"one")?;
    fs::File::create_new(folder.join("inside.txt"))?.write_all(b"two")?;

    let stale = trash(&file, &entry_id(&folder)?).expect_err("wrong identity");
    assert_eq!(stale.to_string(), REPLACED);
    assert_eq!(fs::read(&file)?, b"one");

    for path in [&file, &folder] {
        let entry = entry_id(path)?;
        trash(path, &entry)?;
        assert!(!path.try_exists()?);
        let err = trash(path, &entry).expect_err("gone");
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");

        // A missing source alone would also pass after a permanent delete.
        let moved = fs::read_dir(&bin)?
            .filter_map(Result::ok)
            .map(|item| item.path())
            .find(|p| entry_id(p).is_ok_and(|id| id == entry))
            .expect("the original entry in the Recycle Bin");
        if path == &file {
            assert_eq!(fs::read(moved)?, b"one");
        } else {
            assert_eq!(fs::read(moved.join("inside.txt"))?, b"two");
        }
    }
    Ok(())
}
