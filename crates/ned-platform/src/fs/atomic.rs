// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Atomic writes for state, backups and archive members. Use `save_named` for user files
//! whose ownership, attributes and other links must survive a save.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub use super::named::{Astray, FileSnapshot, save_named};
use super::vfs::FileId;
use crate::dirs;

pub const MAX_LINK_HOPS: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Durability {
    Synced,
    Buffered,
}

static SYNCS_SKIPPED: AtomicBool = AtomicBool::new(false);

/// Skip syncs for the rest of the process. A single sync of a disposable scratch file
/// can outlast the headless harness's timeout.
pub fn skip_syncs() {
    SYNCS_SKIPPED.store(true, Ordering::Relaxed);
}

pub fn syncs_skipped() -> bool {
    SYNCS_SKIPPED.load(Ordering::Relaxed)
}

pub fn sync_to_disk(file: &File) -> io::Result<()> {
    if syncs_skipped() {
        return Ok(());
    }
    or_fsync(file, file.sync_all())
}

/// Returns the staged file's identity. Another writer may already have replaced it
/// at `target`. Existing files keep their mode.
/// If Windows moves the old file aside but cannot install the new one, the error names
/// the temporary file containing the new text.
pub fn replace(target: &Path, data: &[u8], new_file_mode: Option<u32>) -> io::Result<Option<FileId>> {
    replace_from(target, data, new_file_mode)
}

fn replace_from(
    target: &Path,
    data: impl io::Read,
    new_file_mode: Option<u32>,
) -> io::Result<Option<FileId>> {
    dirs::check_access(target)?;
    let real = resolve_target(target)?;
    dirs::check_access(&real)?;
    let dir = parent_of(&real)?;
    let mode = existing_mode(&real)?.or(new_file_mode);
    let tmp = temp_path(&dir, &real)?;
    let file = write_temp(&tmp, data, mode, Durability::Synced)?;
    let id = super::local::file_id(&file);
    drop(file);
    if id.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    let id = id?;
    install_temp(&tmp, &real, Durability::Synced)?;
    after_save(&real, sync_dir(&dir));
    Ok(id)
}

/// The file is already in place. A failed directory sync only affects whether its name survives a crash.
pub(super) fn after_save(path: &Path, synced: io::Result<()>) {
    if let Err(err) = synced {
        tracing::warn!(target: "ned_platform", "could not sync the folder of {}: {err}", path.display());
    }
}

/// A directory sync error leaves the new file at `path`. Keep the source in that case.
/// A backup's name must survive a crash before the caller can replace the original.
pub fn save_exclusive(path: &Path, data: impl io::Read, mode: Option<u32>) -> io::Result<()> {
    write_exclusive(path, data, mode, Durability::Synced)
}

pub(super) fn write_exclusive(
    path: &Path,
    data: impl io::Read,
    mode: Option<u32>,
    durability: Durability,
) -> io::Result<()> {
    dirs::check_access(path)?;
    let dir = parent_of(path)?;
    let tmp = temp_path(&dir, path)?;
    write_temp(&tmp, data, mode, durability)?;
    let published = super::ops::publish_exclusive(&tmp, path);
    if published.is_err() {
        let _ = fs::remove_file(tmp);
    }
    published?;
    if durability == Durability::Synced {
        sync_dir(&dir).map_err(|err| unsynced(path, &err))?;
    }
    Ok(())
}

/// Replaces the directory entry with a complete new file using the supplied mode and current umask.
/// A symlink at the destination is replaced. The previous file's permissions are ignored.
pub fn write_new(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    write_new_with_durability(path, data, mode, Durability::Buffered)
}

pub(crate) fn write_new_with_durability(
    path: &Path,
    data: &[u8],
    mode: u32,
    durability: Durability,
) -> io::Result<()> {
    dirs::check_access(path)?;
    let dir = parent_of(path)?;
    fs::create_dir_all(&dir)?;
    let tmp = temp_path(&dir, path)?;
    let mode = mode & 0o777 & !crate::umask();
    write_temp(&tmp, data, Some(mode), durability)?;
    install_temp(&tmp, path, durability)?;
    // Windows replacement preserves the destination's read-only attribute. The member owns it now.
    #[cfg(windows)]
    super::ops::set_permissions(path, mode)?;
    Ok(())
}

/// An unpublished sparse file. Dropping an unfinished extraction discards only its temporary name.
pub struct SparseFile {
    file: Option<File>,
    tmp: PathBuf,
    path: PathBuf,
    len: u64,
}

impl SparseFile {
    #[cfg(unix)]
    pub(super) fn create(path: PathBuf, mode: u32) -> io::Result<Self> {
        dirs::check_access(&path)?;
        let tmp = temp_path(&parent_of(&path)?, &path)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let file = open_with_mode(&mut options, &tmp, Some(mode & 0o777 & !crate::umask()))?;
        Ok(Self {
            file: Some(file),
            tmp,
            path,
            len: 0,
        })
    }

    /// Skip all-zero blocks so a sparse file stays sparse.
    pub fn append(&mut self, block: &[u8]) -> io::Result<()> {
        use std::io::{Seek, SeekFrom};
        if block.iter().any(|&byte| byte != 0) {
            let file = self.file.as_mut().ok_or(io::ErrorKind::InvalidInput)?;
            file.seek(SeekFrom::Start(self.len))?;
            file.write_all(block)?;
        }
        self.len += block.len() as u64;
        Ok(())
    }

    /// Set the logical length including a trailing hole and publish the finished file.
    pub fn publish(mut self, overwrite: bool) -> io::Result<()> {
        let file = self.file.take().ok_or(io::ErrorKind::InvalidInput)?;
        file.set_len(self.len)?;
        drop(file);
        if overwrite {
            install_temp(&std::mem::take(&mut self.tmp), &self.path, Durability::Buffered)?;
            return Ok(());
        }
        super::ops::publish_exclusive(&self.tmp, &self.path)?;
        self.tmp.clear();
        Ok(())
    }
}

impl Drop for SparseFile {
    fn drop(&mut self) {
        if !self.tmp.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.tmp);
        }
    }
}

/// Installs the complete file. A failed Windows replacement can leave the only copy at `tmp`.
fn install_temp(tmp: &Path, path: &Path, durability: Durability) -> io::Result<()> {
    #[cfg(windows)]
    let result = super::windows::replace(tmp, path, durability).map(drop);
    #[cfg(not(windows))]
    let result = {
        let _ = durability;
        fs::rename(tmp, path)
    };
    if let Err(err) = &result
        && !keeps_tmp(err)
    {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// A dangling symlink resolves to its intended target. Chains longer than
/// [`MAX_LINK_HOPS`] fail with [`io::ErrorKind::InvalidInput`].
pub fn resolve_target(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..=MAX_LINK_HOPS {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = fs::read_link(&current)?;
                current = if link.is_absolute() {
                    link
                } else {
                    parent_of(&current)?.join(link)
                };
            }
            Ok(_) => return Ok(current),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(current),
            Err(err) => return Err(err),
        }
    }
    Err(too_many_links(path))
}

pub(super) fn too_many_links(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{}: more than {MAX_LINK_HOPS} symbolic links", path.display()),
    )
}

pub(crate) fn parent_of(path: &Path) -> io::Result<PathBuf> {
    match path.parent() {
        Some(dir) if dir.as_os_str().is_empty() => Ok(PathBuf::from(".")),
        Some(dir) => Ok(dir.to_path_buf()),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a file", path.display()),
        )),
    }
}

fn existing_mode(real: &Path) -> io::Result<Option<u32>> {
    let meta = super::if_present(fs::metadata(real))?;
    Ok(meta.as_ref().map(permission_bits))
}

/// Stage in the destination directory so the rename stays on one file system.
pub(crate) fn temp_path(dir: &Path, real: &Path) -> io::Result<PathBuf> {
    let name = real.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a file", real.display()),
        )
    })?;
    Ok(dir.join(temp_name(name)))
}

pub(super) fn temp_name(name: &OsStr) -> OsString {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut tmp = OsString::from(".");
    // A legal name need not leave room for the suffix. Keep short names byte for byte.
    tmp.push(if name.len() <= 64 {
        name
    } else {
        OsStr::new("save")
    });
    tmp.push(format!(
        ".tmp.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    tmp
}

pub(super) fn create_new(path: &Path, mode: Option<u32>) -> io::Result<File> {
    dirs::check_access(path)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    open_with_mode(&mut options, path, mode)
}

pub(super) fn write_temp(
    path: &Path,
    mut data: impl io::Read,
    mode: Option<u32>,
    durability: Durability,
) -> io::Result<File> {
    let mut file = create_new(path, mode)?;
    let result = io::copy(&mut data, &mut file).and_then(|_| {
        // The umask may have narrowed the original permissions.
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        if durability == Durability::Synced {
            sync_to_disk(&file)
        } else {
            Ok(())
        }
    });
    if let Err(err) = result {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(file)
}

#[cfg(unix)]
fn open_with_mode(options: &mut OpenOptions, path: &Path, mode: Option<u32>) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(mode) = mode {
        options.mode(mode);
    }
    options.open(path)
}

/// Owner-only modes need a protected DACL. Otherwise inherit the directory's entries.
#[cfg(windows)]
fn open_with_mode(options: &mut OpenOptions, path: &Path, mode: Option<u32>) -> io::Result<File> {
    match mode {
        Some(mode) if mode & 0o077 == 0 => crate::ipc::windows::create_new_private(path),
        _ => options.open(path),
    }
}

#[cfg(not(any(unix, windows)))]
fn open_with_mode(options: &mut OpenOptions, path: &Path, _mode: Option<u32>) -> io::Result<File> {
    options.open(path)
}

#[cfg(unix)]
fn permission_bits(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

/// Use non-private modes for existing files so `ReplaceFileW` preserves their DACL.
#[cfg(not(unix))]
fn permission_bits(meta: &fs::Metadata) -> u32 {
    if meta.permissions().readonly() {
        0o444
    } else {
        0o666
    }
}

#[cfg(windows)]
fn keeps_tmp(err: &io::Error) -> bool {
    super::windows::keeps_fresh(err)
}

#[cfg(not(windows))]
fn keeps_tmp(_err: &io::Error) -> bool {
    false
}

/// Some volumes reject `F_FULLFSYNC` but accept ordinary fsync.
#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "std has no ordinary fsync on macOS")]
pub(super) fn or_fsync(file: &File, synced: io::Result<()>) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    match synced {
        Err(err) if no_such_sync(&err) => loop {
            // SAFETY: the descriptor belongs to the open file.
            match super::ops::done(unsafe { libc::fsync(file.as_raw_fd()) }) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        },
        synced => synced,
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn or_fsync(_file: &File, synced: io::Result<()>) -> io::Result<()> {
    synced
}

#[cfg(target_os = "macos")]
fn no_such_sync(err: &io::Error) -> bool {
    const REFUSALS: [i32; 4] = [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOTTY];
    err.raw_os_error().is_some_and(|code| REFUSALS.contains(&code))
}

/// Makes the name of a published file durable before its source can be removed or replaced.
pub fn sync_parent(path: &Path) -> io::Result<()> {
    dirs::check_access(path)?;
    sync_dir(&parent_of(path)?).map_err(|err| unsynced(path, &err))
}

pub(super) fn unsynced(path: &Path, err: &io::Error) -> io::Error {
    io::Error::new(
        err.kind(),
        format!(
            "Wrote {} but could not sync its folder ({err}). Kept the source.",
            path.display()
        ),
    )
}

#[cfg(unix)]
pub(super) fn sync_dir(dir: &Path) -> io::Result<()> {
    sync_to_disk(&File::open(dir)?)
}

/// Windows cannot fsync a directory. A durable save requests write-through on rename.
#[cfg(not(unix))]
pub(super) fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::SaveRequest;

    #[test]
    fn permission_denied_after_creation_discards_only_the_stage() {
        struct Denied;
        impl io::Read for Denied {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        }
        let dir = scratch("late-denial");
        let path = dir.join("stage");
        fs::write(&path, b"kept").unwrap();
        let err = replace_from(&path, Denied, None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&path).unwrap(), b"kept");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-atomic-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn a_save_killed_mid_write_leaves_the_old_file() {
        use std::io::Read as _;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        const TARGET: &str = "NED_FS_TEST_CHILD_TARGET";
        const PART: &[u8] = b"partial text";
        if let Some(target) = std::env::var_os(TARGET) {
            // The second read cannot return while the parent holds the other end open.
            let input = PART.chain(io::stdin());
            replace_from(Path::new(&target), input, None).unwrap();
            panic!("the writer should still be waiting for the rest of the text");
        }

        let dir = scratch("kill");
        let target = dir.join("precious.txt");
        fs::write(&target, "old contents\n").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fs::atomic::tests::a_save_killed_mid_write_leaves_the_old_file",
            ])
            .env(TARGET, &target)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let stage = loop {
            let stage = fs::read_dir(&dir).unwrap().flatten().find(|entry| {
                entry.file_name().to_string_lossy().contains(".tmp.")
                    && entry.metadata().is_ok_and(|m| m.len() == PART.len() as u64)
            });
            if stage.is_some() || child.try_wait().unwrap().is_some() || Instant::now() >= deadline {
                break stage;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        child.kill().unwrap();
        let status = child.wait().unwrap();
        drop(input);
        assert!(!status.success());
        let stage = stage.expect("the first chunk reached the temporary file");
        assert_eq!(fs::read(stage.path()).unwrap(), PART);
        assert_eq!(fs::read(&target).unwrap(), b"old contents\n");
        replace(&target, b"new contents\n", None).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new contents\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_interrupted_backup_leaves_no_final_name_and_a_retry_never_replaces_it() {
        use std::io::Read;
        struct Failed;
        impl Read for Failed {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("copy interrupted"))
            }
        }
        let dir = scratch("exclusive");
        let path = dir.join("state.v1.bak");
        assert!(save_exclusive(&path, b"prefix".as_slice().chain(Failed), Some(0o600)).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        save_exclusive(&path, b"complete".as_slice(), Some(0o600)).unwrap();
        assert_eq!(
            save_exclusive(&path, b"later".as_slice(), Some(0o600))
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path).unwrap(), b"complete");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_replacement_reports_the_staged_identity_even_if_the_path_changes_again() {
        let dir = scratch("staged-id");
        let path = dir.join("state");
        let id = replace(&path, b"first", None).unwrap();
        let first = File::open(&path).unwrap();
        let next = replace(&path, b"second", None).unwrap();
        assert_eq!(next, crate::fs::local::path_id(&path).unwrap());
        assert_eq!(id, super::super::local::file_id(&first).unwrap());
        if id.is_some() {
            assert_ne!(id, next);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// devfs refuses `F_FULLFSYNC` and takes an ordinary fsync, as some network shares do.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_volume_that_refuses_a_full_sync_gets_an_ordinary_one() {
        let dev = File::open("/dev").unwrap();
        assert_eq!(dev.sync_all().unwrap_err().raw_os_error(), Some(libc::ENOTSUP));
        sync_to_disk(&dev).unwrap();
        for code in [libc::EIO, libc::ENOSPC, libc::EBADF] {
            let failed = Err(io::Error::from_raw_os_error(code));
            assert_eq!(or_fsync(&dev, failed).unwrap_err().raw_os_error(), Some(code));
        }
    }

    #[test]
    fn a_name_as_long_as_the_file_system_takes_can_be_saved() {
        let dir = scratch("long-names");
        // Both names fill the 255-byte limit. Each `あ` takes three bytes in UTF-8.
        for name in ["n".repeat(255), "\u{3042}".repeat(85)] {
            let path = dir.join(&name);
            save_exclusive(&path, b"new".as_slice(), None).unwrap();
            save_named(&path, b"saved", &SaveRequest::default()).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"saved");
            write_new(&path, b"extracted", 0o644).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"extracted");
            fs::remove_file(&path).unwrap();
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    /// The system's own calls stop at 260 characters where std's go on.
    #[cfg(windows)]
    #[test]
    fn a_path_of_any_length_can_be_saved() {
        let dir = scratch("long-paths");
        let short = dir.as_os_str().len() + 1;
        for length in (240..=262).chain([400]) {
            let mut deep = dir.clone();
            while length - deep.as_os_str().len() > 200 {
                deep.push("d".repeat(100));
            }
            fs::create_dir_all(&deep).unwrap();
            assert!(length > short);
            let file = deep.join("f".repeat(length - deep.as_os_str().len() - 1));
            assert_eq!(file.as_os_str().len(), length);
            let file = crate::path::into_shown(file);
            for mode in [None, Some(0o600)] {
                save_exclusive(&file, b"new".as_slice(), mode)
                    .unwrap_or_else(|err| panic!("a new file of {length}: {err}"));
                save_named(&file, b"saved", &SaveRequest::default())
                    .unwrap_or_else(|err| panic!("a file of {length}: {err}"));
                assert_eq!(fs::read(&file).unwrap(), b"saved");
                super::super::ops::set_permissions(&file, 0o444).unwrap();
                save_named(&file, b"locked", &SaveRequest::default())
                    .unwrap_or_else(|err| panic!("a read-only file of {length}: {err}"));
                assert_eq!(fs::read(&file).unwrap(), b"locked");
                super::super::ops::set_permissions(&file, 0o644).unwrap();
                fs::remove_file(&file).unwrap();
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
