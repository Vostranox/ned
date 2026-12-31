// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![cfg(all(unix, feature = "sys"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use ned_base::{CpuPool, PoolConfig};
use ned_platform::fs::{LocalVfs, RemoveOpts, Vfs};

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("fs-ops-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("the scratch directory is created");
    dir
}

fn vfs() -> LocalVfs {
    LocalVfs::new(CpuPool::new(PoolConfig {
        cpu_permits: 1,
        io_workers: 2,
    }))
}

fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(f)
}

#[test]
fn extracting_a_member_replaces_its_contents_and_applies_its_mode() {
    use std::io::{Read, Seek, SeekFrom};

    let dir = scratch("archive-member");
    let path = dir.join("sub/member");
    let vfs = vfs();
    block_on(async {
        vfs.write_new(&path, "long member".as_bytes().into(), 0o4755)
            .await
            .unwrap();
        let mut reader = vfs.open_reader(&path).await.unwrap();
        fs::hard_link(&path, dir.join("old")).unwrap();
        vfs.write_new(&path, "new".as_bytes().into(), 0o644)
            .await
            .unwrap();
        reader.seek(SeekFrom::Start(5)).unwrap();
        let mut old = String::new();
        reader.read_to_string(&mut old).unwrap();
        assert_eq!(old, "member");
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(
            fs::metadata(&path).unwrap().mode() & 0o7777,
            0o644 & !ned_platform::umask()
        );
        assert_eq!(
            fs::metadata(dir.join("old")).unwrap().mode() & 0o7777,
            0o755 & !ned_platform::umask()
        );
        assert_eq!(vfs.entry_count(&dir, 1).await.unwrap(), 1);
        assert_eq!(vfs.entry_count(&dir, usize::MAX).await.unwrap(), 2);
    });
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rename_across_file_systems_copies_then_removes() {
    let here = scratch("cross");
    // The system's temporary directory may be on tmpfs while the target directory is on disk.
    let other = std::env::temp_dir().join(format!("ned-fs-ops-cross-{}", std::process::id()));
    let _ = fs::remove_dir_all(&other);
    fs::create_dir_all(&other).unwrap();
    if fs::metadata(&here).unwrap().dev() == fs::metadata(&other).unwrap().dev() {
        eprintln!(
            "skipped: {} and {} are on one file system, so the kernel renames",
            here.display(),
            other.display()
        );
        fs::remove_dir_all(&other).unwrap();
        fs::remove_dir_all(&here).unwrap();
        return;
    }
    let vfs = vfs();
    fs::create_dir_all(here.join("tree/sub")).unwrap();
    fs::write(here.join("tree/sub/f"), "moved").unwrap();
    symlink("sub/f", here.join("tree/link")).unwrap();
    fs::set_permissions(here.join("tree/sub/f"), fs::Permissions::from_mode(0o600)).unwrap();
    // A tree can contain read-only Git objects.
    fs::write(here.join("tree/sub/object"), "blob").unwrap();
    fs::set_permissions(here.join("tree/sub/object"), fs::Permissions::from_mode(0o444)).unwrap();
    block_on(vfs.rename(&here.join("tree"), &other.join("tree"))).unwrap();
    assert!(!here.join("tree").exists(), "the source is gone");
    assert_eq!(fs::read_to_string(other.join("tree/sub/f")).unwrap(), "moved");
    assert_eq!(
        fs::read_link(other.join("tree/link")).unwrap(),
        Path::new("sub/f")
    );
    assert_eq!(mode(&other.join("tree/sub/f")), 0o600);
    assert_eq!(mode(&other.join("tree/sub/object")), 0o444);

    fs::create_dir_all(here.join("again/x")).unwrap();
    let full = block_on(vfs.rename(&here.join("again"), &other.join("tree"))).unwrap_err();
    assert_eq!(full.kind(), io::ErrorKind::DirectoryNotEmpty);
    assert!(here.join("again/x").is_dir());
    fs::remove_dir_all(&other).unwrap();
    fs::remove_dir_all(&here).unwrap();
}

#[test]
fn remove_takes_files_links_and_trees_only_when_asked() {
    let dir = scratch("remove");
    let vfs = vfs();
    fs::write(dir.join("f"), "").unwrap();
    fs::create_dir_all(dir.join("full/inner")).unwrap();
    fs::write(dir.join("full/inner/x"), "").unwrap();
    fs::create_dir(dir.join("empty")).unwrap();
    symlink("full", dir.join("link")).unwrap();
    block_on(async {
        vfs.remove(&dir.join("f"), RemoveOpts::default()).await.unwrap();
        assert!(!dir.join("f").exists());
        vfs.remove(&dir.join("empty"), RemoveOpts::default())
            .await
            .unwrap();
        let full = vfs
            .remove(&dir.join("full"), RemoveOpts::default())
            .await
            .unwrap_err();
        assert_eq!(full.kind(), io::ErrorKind::DirectoryNotEmpty);
        vfs.remove(&dir.join("link"), RemoveOpts { recursive: true })
            .await
            .unwrap();
        assert!(
            dir.join("full/inner/x").exists(),
            "a link is removed, never followed"
        );
        vfs.remove(&dir.join("full"), RemoveOpts { recursive: true })
            .await
            .unwrap();
        assert!(!dir.join("full").exists());
        let missing = vfs
            .remove(&dir.join("full"), RemoveOpts::default())
            .await
            .unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    });
    fs::remove_dir_all(&dir).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}
