// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![cfg(all(unix, feature = "sys"))]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use ned_platform::dirs::{self, DirsError};
use ned_platform::fs::atomic::{resolve_target, save_named};
use ned_platform::fs::{How, SaveRequest};

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("fs-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("the scratch directory is created");
    dir
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).expect("the file exists").permissions().mode() & 0o7777
}

fn temporaries(dir: &Path) -> Vec<(PathBuf, u64)> {
    fs::read_dir(dir)
        .expect("the directory lists")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .map(|e| (e.path(), e.metadata().map_or(0, |m| m.len())))
        .collect()
}

#[test]
fn saving_through_a_symlink_keeps_the_link_and_the_mode() {
    let dir = scratch("symlink");
    let real = dir.join("dotfiles").join("settings.toml");
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    fs::write(&real, "a = 1\n").unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
    let link = dir.join("settings.toml");
    symlink("dotfiles/settings.toml", &link).unwrap();

    let saved = save_named(&link, b"a = 2\n", &SaveRequest::default()).unwrap();

    assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("dotfiles/settings.toml"));
    assert_eq!(fs::read_to_string(&real).unwrap(), "a = 2\n");
    assert_eq!(fs::read_to_string(&link).unwrap(), "a = 2\n");
    assert_eq!(mode_of(&real), 0o640);
    assert_eq!(saved.stat.mode, 0o640);
    assert_eq!(saved.stat.len, 6);
    assert!(temporaries(real.parent().unwrap()).is_empty());
    assert!(temporaries(&dir).is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn chains_of_relative_links_resolve_against_each_links_directory() {
    let dir = scratch("chain");
    fs::create_dir_all(dir.join("a/b")).unwrap();
    fs::write(dir.join("real.txt"), "x").unwrap();
    symlink("../../real.txt", dir.join("a/b/second")).unwrap();
    symlink("a/b/second", dir.join("first")).unwrap();
    let resolved = resolve_target(&dir.join("first")).unwrap();
    assert_eq!(
        fs::canonicalize(&resolved).unwrap(),
        fs::canonicalize(dir.join("real.txt")).unwrap()
    );

    save_named(&dir.join("first"), b"through two links", &SaveRequest::default()).unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("real.txt")).unwrap(),
        "through two links"
    );
    assert!(
        fs::symlink_metadata(dir.join("first"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_plain_save_renames_a_complete_file_over_the_one_name() {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;
    let dir = scratch("plain");
    let file = dir.join("notes.txt");
    let other = dir.join("other.txt");
    fs::write(&file, "old text, longer than the new one\n").unwrap();
    fs::write(&other, "other\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
    let mut held = fs::File::open(&file).unwrap();
    let before = held.metadata().unwrap();
    let untouched = fs::metadata(&other).unwrap();

    let saved = save_named(&file, b"new\n", &SaveRequest::default()).unwrap();

    let after = fs::metadata(&file).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"new\n");
    assert_ne!(after.ino(), before.ino(), "a new inode took the name");
    assert_eq!(
        (after.uid(), after.gid(), after.mode(), after.nlink()),
        (before.uid(), before.gid(), before.mode(), 1)
    );
    let mut old = String::new();
    held.read_to_string(&mut old).unwrap();
    assert_eq!(
        old, "old text, longer than the new one\n",
        "the old inode is untouched"
    );
    assert_eq!(held.metadata().unwrap().nlink(), 0, "and has no name left");
    let id = saved.stat.id.unwrap();
    assert_eq!((id.dev, id.ino), (after.dev(), after.ino()));
    assert_eq!(
        (saved.stat.len, saved.stat.mode, saved.stat.mtime),
        (4, 0o640, after.modified().ok())
    );
    assert_eq!(saved.hash, xxhash_rust::xxh3::xxh3_128(b"new\n"));
    assert_eq!(saved.how, How::Replace);
    assert_eq!(saved.referent, fs::canonicalize(&file).ok());
    let mut names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["notes.txt", "other.txt"]);
    let now = fs::metadata(&other).unwrap();
    assert_eq!(
        (now.ino(), now.ctime_nsec()),
        (untouched.ino(), untouched.ctime_nsec())
    );
    fs::remove_dir_all(&dir).unwrap();
}

const PROTECTED: [&str; 3] = [
    ".config/ned-dev/init.lua",
    ".local/state/ned/x.json",
    ".claude/settings.json",
];

#[test]
fn the_armed_guard_refuses_the_users_own_directories() {
    dirs::arm_test_guard();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for path in PROTECTED {
            let refused = dirs::check_access(&home.join(path));
            assert!(
                matches!(refused, Err(DirsError::Forbidden(_))),
                "{path}: {refused:?}"
            );
        }
    }
    // Attempt writes only in a scratch home in case the guard fails.
    let home = scratch("guard");
    dirs::protect_home(&home);
    let request = SaveRequest {
        create_parents: true,
        ..SaveRequest::default()
    };
    for path in PROTECTED {
        let target = home.join(path);
        let err = save_named(&target, b"x", &request).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{path}");
        assert!(fs::symlink_metadata(&target).is_err(), "{path} was not written");
        let link = home.join("link");
        symlink(&target, &link).unwrap();
        let err = save_named(&link, b"x", &request).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{path}");
        fs::remove_file(link).unwrap();
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0, "{path}");
    }
    fs::remove_dir_all(&home).unwrap();
}
