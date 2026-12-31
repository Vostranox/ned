// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Cleanup may leave the test file in `~/.Trash` because reading it requires Full Disk Access.

#![cfg(all(target_os = "macos", feature = "sys"))]
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::fs;
use std::io;
use std::path::PathBuf;

/// Keep the file open so cleanup can distinguish it from a user's file with the same name.
struct TrashCopy(PathBuf, fs::File);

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
