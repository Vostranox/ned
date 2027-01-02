// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Blocking file operations for [`LocalVfs`](super::LocalVfs) and private stores.
//! Check paths against the test guard ([`dirs::check_access`]) before access.
//! On Unix, create private state files with mode 0600 in 0700 directories.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use ned_base::CancelToken;

use super::vfs::{Attributes, CopyOpts, EntryId, FileKind, RemoveOpts};
use crate::dirs;

/// Across file systems, publish the copy before removing the source.
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    move_entry(from, to, true, &CancelToken::never()).map(drop)
}

pub(crate) fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    move_entry(from, to, false, &CancelToken::never()).map(drop)
}

pub(crate) fn publish_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    checked(&[from, to])?;
    rename_exclusive(from, to)
}

/// A cross-device move can be cancelled only until the copy is published.
pub(super) fn move_entry(
    from: &Path,
    to: &Path,
    overwrite: bool,
    cancel: &CancelToken,
) -> io::Result<Option<EntryId>> {
    checked(&[from, to])?;
    check_cancel(cancel)?;
    let moved = if overwrite {
        fs::rename(from, to)
    } else {
        rename_new(from, to)
    };
    match moved {
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {}
        done => return done.map(|()| None),
    }
    if overwrite {
        move_across(from, to, cancel)
    } else {
        publish_across(from, to, cancel, rename_new)
    }
}

fn publish_across(
    from: &Path,
    to: &Path,
    cancel: &CancelToken,
    publish: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<Option<EntryId>> {
    // A read-only directory cannot be moved into the claim directory.
    #[cfg(unix)]
    if fs::symlink_metadata(from)?.is_dir() && !sys::writable(from)? {
        return Err(io::Error::from_raw_os_error(libc::EACCES));
    }
    let options = CopyOpts {
        overwrite: false,
        recursive: true,
        preserve: true,
    };
    let mut entries = Vec::new();
    let mut state = CopyState {
        moved: Some(&mut entries),
        ..CopyState::default()
    };
    // Identify the copy while it is still private. A later lookup of the
    // destination could already identify somebody else's replacement.
    let mut copied = None;
    staged_copy(from, to, options, cancel, &mut state, |staged, to| {
        copied = Some(super::local::entry_id(staged)?);
        publish(staged, to)
    })?;
    super::atomic::sync_parent(to)?;
    let dir = private_dir(&super::atomic::parent_of(from)?, "move")?;
    finish_move(from, to, &entries, &dir)?;
    Ok(copied)
}

/// Use `Other` so callers cannot silently skip a cancellation or retry a name collision.
pub(crate) fn left_behind(err: &io::Error, place: &Path, why: &io::Error) -> io::Error {
    io::Error::other(format!("{err}. Could not remove {}: {why}", place.display()))
}

/// Create a new staging directory on the parent's volume, never reusing an existing name.
pub fn private_dir(parent: &Path, purpose: &str) -> io::Result<PathBuf> {
    let dir = super::atomic::temp_path(parent, Path::new(purpose))?;
    create_private_dir(&dir)?;
    Ok(dir)
}

pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    checked(&[dir])?;
    let mut builder = fs::DirBuilder::new();
    dir_mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Move the source aside so verification and removal leave a recreated name alone.
fn finish_move(from: &Path, to: &Path, entries: &[(PathBuf, super::Stat)], dir: &Path) -> io::Result<()> {
    let claim = dir.join("entry");
    let result = fs::rename(from, &claim).and_then(|()| {
        let result = claimed_entries(from, &claim, entries)
            .and_then(|entries| verify_and_remove(from, &claim, to, &entries));
        if let Err(err) = &result
            && let Err(restore) = rename_exclusive(&claim, from)
        {
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "{err}. The original is at {} because restoring it failed: {restore}",
                    claim.display()
                ),
            ));
        }
        result
    });
    // Once the source is gone the destination may be the only copy. Report the move as complete.
    if let Err(left) = fs::remove_dir(dir) {
        tracing::warn!(target: "ned_platform", "could not remove {}: {left}", dir.display());
    }
    result
}

/// On FAT and exFAT, moving the root into the claim directory changes only its own file ID.
fn claimed_entries<'a>(
    from: &Path,
    claim: &Path,
    entries: &'a [(PathBuf, super::Stat)],
) -> io::Result<Cow<'a, [(PathBuf, super::Stat)]>> {
    match entries.first() {
        Some((root, _)) if root == from && ids_follow_entries(claim) => {
            let mut entries = entries.to_vec();
            entries[0].1.id = identity(claim)?;
            Ok(Cow::Owned(entries))
        }
        _ => Ok(Cow::Borrowed(entries)),
    }
}

fn relocated(path: &Path, root: &Path, new_root: &Path) -> io::Result<PathBuf> {
    let suffix = path.strip_prefix(root).map_err(io::Error::other)?;
    Ok(if suffix.as_os_str().is_empty() {
        new_root.to_owned()
    } else {
        new_root.join(suffix)
    })
}

/// Verify every entry and the total count before the first unlink.
/// Only unlink recorded names so a late addition cannot be swept up.
fn verify_and_remove(
    from: &Path,
    claim: &Path,
    to: &Path,
    entries: &[(PathBuf, super::Stat)],
) -> io::Result<()> {
    verify_claim(from, claim, to, entries)?;
    remove_claim(from, claim, to, entries)
}

fn source_changed() -> io::Error {
    io::Error::other("source changed during move")
}

fn verify_claim(from: &Path, claim: &Path, to: &Path, entries: &[(PathBuf, super::Stat)]) -> io::Result<()> {
    let mut count = 1;
    for (path, original) in entries {
        let source = relocated(path, from, claim)?;
        let copy = relocated(path, from, to)?;
        let meta = fs::symlink_metadata(&source)?;
        if move_stat(&source, &meta)? != *original {
            return Err(source_changed());
        }
        let published = fs::symlink_metadata(&copy)?;
        if published.file_type() != meta.file_type() || (meta.is_file() && published.len() != meta.len()) {
            return Err(io::Error::other("destination changed during move"));
        }
        if meta.is_dir() {
            for child in fs::read_dir(&source)? {
                if !attribute_companion(&source, &child?.file_name()) {
                    count += 1;
                }
            }
            #[cfg(target_os = "macos")]
            if !same_dir_attributes(&source, &copy)? {
                return Err(source_changed());
            }
        } else if meta.is_symlink() && fs::read_link(&source)? != fs::read_link(&copy)? {
            return Err(source_changed());
        }
    }
    if count == entries.len() {
        Ok(())
    } else {
        Err(source_changed())
    }
}

/// Recheck contents just before removal. A writer with an open descriptor can still change the file.
fn remove_claim(from: &Path, claim: &Path, to: &Path, entries: &[(PathBuf, super::Stat)]) -> io::Result<()> {
    let mut unlinked = Vec::new();
    for (path, original) in entries.iter().rev() {
        let source = relocated(path, from, claim)?;
        let copy = relocated(path, from, to)?;
        let meta = fs::symlink_metadata(&source)?;
        let expected = with_links_removed(original, &unlinked);
        if meta.is_dir() {
            if original.kind != FileKind::Dir || identity(&source)? != original.id {
                return Err(source_changed());
            }
            if !fs::symlink_metadata(&copy)?.is_dir() {
                return Err(io::Error::other("destination changed during move"));
            }
            #[cfg(target_os = "macos")]
            if !same_dir_attributes(&source, &copy)? {
                return Err(source_changed());
            }
        } else if meta.is_file() {
            remove_verified(&source, &expected, |file| {
                // A save can replace the published name while we compare the old handle.
                let published = super::local::entry_stat(&copy)?;
                if !file_matches(&copy, &published, |other| same_contents(file, other))? {
                    return Err(io::Error::other("source or destination changed during move"));
                }
                Ok(true)
            })?;
        } else if move_stat(&source, &meta)? != expected || fs::read_link(&source)? != fs::read_link(&copy)? {
            return Err(source_changed());
        }
        if !meta.is_file() {
            remove_checked(&source, RemoveOpts::default())?;
        }
        if !meta.is_dir() {
            unlinked.extend(original.id);
        }
    }
    Ok(())
}

pub(super) fn remove_verified(
    path: &Path,
    expected: &super::Stat,
    matches: impl FnOnce(&File) -> io::Result<bool>,
) -> io::Result<()> {
    if !file_matches(path, expected, matches)? {
        return Err(source_changed());
    }
    fs::remove_file(path)
}

/// A writer may still hold either file open. Check the descriptor on both sides
/// of the comparison and the non-following name before trusting the result.
fn file_matches(
    path: &Path,
    expected: &super::Stat,
    matches: impl FnOnce(&File) -> io::Result<bool>,
) -> io::Result<bool> {
    dirs::check_access(path)?;
    if expected.kind != FileKind::File || expected.id.is_none() {
        return Ok(false);
    }
    let file = super::local::open_regular(path)?;
    let opened = file.metadata()?;
    if super::local::file_id(&file)? != expected.id || !matches(&file)? {
        return Ok(false);
    }
    let compared = file.metadata()?;
    Ok(move_stat(path, &compared)? == *expected
        && change_time(&compared) == change_time(&opened)
        && identity(path)? == expected.id)
}

fn with_links_removed(original: &super::Stat, unlinked: &[super::FileId]) -> super::Stat {
    let mut expected = original.clone();
    let removed = unlinked.iter().filter(|id| Some(**id) == original.id).count();
    expected.nlink = expected
        .nlink
        .saturating_sub(u64::try_from(removed).unwrap_or(u64::MAX));
    expected
}

/// Unix ctime catches writes during comparison even if the writer restores mtime.
/// On Windows we have only the mtime from the stat comparison.
type ChangeTime = (i64, i64);

#[cfg(unix)]
fn change_time(meta: &fs::Metadata) -> ChangeTime {
    use std::os::unix::fs::MetadataExt as _;
    (meta.ctime(), meta.ctime_nsec())
}

#[cfg(not(unix))]
fn change_time(_meta: &fs::Metadata) -> ChangeTime {
    (0, 0)
}

/// Hash a file in bounded chunks on an I/O worker.
pub fn content_hash(mut reader: impl io::Read) -> io::Result<u128> {
    let mut hasher = super::FileHasher::new();
    let mut buf = vec![0; 64 << 10];
    loop {
        match reader.read(&mut buf)? {
            0 => return Ok(hasher.digest128()),
            n => hasher.update(&buf[..n]),
        }
    }
}

pub(super) fn same_contents(mut left: impl io::Read, mut right: impl io::Read) -> io::Result<bool> {
    let mut a = [0; 8192];
    let mut b = [0; 8192];
    loop {
        let n = left.read(&mut a)?;
        if n == 0 {
            return Ok(right.read(&mut b[..1])? == 0);
        }
        right.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            return Ok(false);
        }
    }
}

/// Defer Finder locks and restrictive root permissions until publication so the staged copy
/// can still be renamed or removed. Cleanup failure after publication must not undo success.
fn staged_copy(
    from: &Path,
    to: &Path,
    options: CopyOpts,
    cancel: &CancelToken,
    state: &mut CopyState<'_>,
    publish: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<u64> {
    let dir = private_dir(&super::atomic::parent_of(to)?, "copy")?;
    let staged = dir.join("entry");
    state.staged = true;
    let result = copy_checked(from, &staged, options, cancel, state).and_then(|bytes| {
        check_cancel(cancel)?;
        publish_with_mode(&staged, to, publish)?;
        #[cfg(target_os = "macos")]
        state.restore(&staged, to)?;
        Ok(bytes)
    });
    match (result, remove_stage(&dir)) {
        (Err(err), Err(left)) => Err(left_behind(&err, &dir, &left)),
        (Ok(bytes), Err(left)) => {
            tracing::warn!(target: "ned_platform", "could not remove {}: {left}", dir.display());
            Ok(bytes)
        }
        (result, Ok(())) => result,
    }
}

/// Publish a private entry only if the file system can reserve its name.
/// A checked ordinary rename could replace a file created after the check.
pub(super) fn publish_staged(from: &Path, to: &Path) -> io::Result<()> {
    checked(&[from, to])?;
    publish_with_mode(from, to, rename_exclusive)
}

fn publish_with_mode(
    from: &Path,
    to: &Path,
    publish: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    #[cfg(unix)]
    let read_only = opened_for_rename(from, &fs::symlink_metadata(from)?)?;
    publish(from, to)?;
    #[cfg(unix)]
    if let Some((folder, mode)) = read_only {
        folder.set_permissions(mode)?;
    }
    Ok(())
}

/// Moving a directory to a different parent requires write access to the directory itself.
#[cfg(unix)]
fn opened_for_rename(staged: &Path, meta: &fs::Metadata) -> io::Result<Option<(File, fs::Permissions)>> {
    use std::os::unix::fs::PermissionsExt as _;
    const OWNER: u32 = 0o700;
    let mode = meta.permissions();
    if !meta.is_dir() || mode.mode() & OWNER == OWNER {
        return Ok(None);
    }
    fs::set_permissions(staged, fs::Permissions::from_mode(mode.mode() | OWNER))?;
    Ok(Some((File::open(staged)?, mode)))
}

/// Keep only files, links and directories in a private extraction tree. Inspect
/// directory entries without following links, including in otherwise new trees.
pub fn remove_staged_specials(root: &Path, cancel: &CancelToken) -> io::Result<()> {
    checked(&[root])?;
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        check_cancel(cancel)?;
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir() || super::local::stat_of(&meta).is_link() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        #[cfg(unix)]
        let read_only = opened_for_rename(&dir, &meta)?;
        let mut removed = false;
        for entry in fs::read_dir(&dir)? {
            check_cancel(cancel)?;
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() && !kind.is_symlink() {
                pending.push(entry.path());
            } else if !kind.is_file() && !kind.is_symlink() {
                fs::remove_file(entry.path())?;
                removed = true;
            }
        }
        if removed {
            keep_dir_times(&dir, &meta)?;
        }
        #[cfg(unix)]
        if let Some((folder, mode)) = read_only {
            folder.set_permissions(mode)?;
        }
    }
    Ok(())
}

/// Copied directory modes can prevent even the owner from cleaning up a failed copy.
pub(super) fn remove_stage(dir: &Path) -> io::Result<()> {
    checked(&[dir])?;
    let removed = fs::remove_dir_all(dir);
    #[cfg(unix)]
    if removed
        .as_ref()
        .is_err_and(|err| err.kind() == io::ErrorKind::PermissionDenied)
    {
        open_folders(dir)?;
        return fs::remove_dir_all(dir);
    }
    removed
}

#[cfg(unix)]
fn open_folders(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            open_folders(&entry.path())?;
        }
    }
    Ok(())
}

fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return rename_or_link(from, to, |err| rename_after_link_error(from, to, err));
    #[cfg(not(unix))]
    rename_exclusive(from, to)
}

#[cfg(unix)]
fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    rename_or_link(from, to, Err)
}

#[cfg(unix)]
fn rename_or_link(
    from: &Path,
    to: &Path,
    link_failed: impl FnOnce(io::Error) -> io::Result<()>,
) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    rename_or_link_at(
        libc::AT_FDCWD,
        &CString::new(from.as_os_str().as_bytes())?,
        &CString::new(to.as_os_str().as_bytes())?,
        link_failed,
    )
}

/// A folder cannot be hard linked, and some drives have no hard links at all. Check the entry itself
/// just before renaming. Another writer can still take the name between the two calls.
#[cfg(unix)]
pub(crate) fn rename_after_link_error(from: &Path, to: &Path, err: io::Error) -> io::Result<()> {
    if !super::named::unix::cannot_publish(&err) && err.kind() != io::ErrorKind::IsADirectory {
        return Err(err);
    }
    if super::if_present(fs::symlink_metadata(to))?.is_some() {
        return Err(io::Error::from_raw_os_error(libc::EEXIST));
    }
    fs::rename(from, to)
}

/// Saves require an exclusive claim even where moves allow a checked rename.
#[cfg(unix)]
pub(super) fn rename_or_link_at(
    dir: std::os::fd::RawFd,
    from: &std::ffi::CStr,
    to: &std::ffi::CStr,
    link_failed: impl FnOnce(io::Error) -> io::Result<()>,
) -> io::Result<()> {
    exclusive_or_link(rename_at(dir, from, dir, to), dir, from, to, link_failed)
}

/// The system's exclusive rename, without a link or copy fallback.
#[cfg(unix)]
#[allow(
    unsafe_code,
    reason = "exclusive rename relative to open directories has no safe wrapper"
)]
pub(super) fn rename_at(
    src: std::os::fd::RawFd,
    from: &std::ffi::CStr,
    dst: std::os::fd::RawFd,
    to: &std::ffi::CStr,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: the descriptors are open directories or AT_FDCWD and the names are NUL-terminated.
        done(unsafe { libc::renameat2(src, from.as_ptr(), dst, to.as_ptr(), libc::RENAME_NOREPLACE) })
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: the descriptors are open directories or AT_FDCWD and the names are NUL-terminated.
        done(unsafe { libc::renameatx_np(src, from.as_ptr(), dst, to.as_ptr(), libc::RENAME_EXCL) })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (src, from, dst, to);
        Err(io::Error::from_raw_os_error(libc::ENOSYS))
    }
}

#[cfg(unix)]
pub(super) fn no_exclusive_rename(err: &io::Error) -> bool {
    err.raw_os_error()
        .is_some_and(|code| [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOSYS].contains(&code))
}

/// A hard link can still claim the name atomically when exclusive rename is unavailable.
/// Once the link succeeds, a failure to remove the old name must never start another move.
#[cfg(unix)]
#[allow(
    unsafe_code,
    reason = "linkat and unlinkat relative to a descriptor have no safe wrapper"
)]
fn exclusive_or_link(
    result: io::Result<()>,
    dir: std::os::fd::RawFd,
    from: &std::ffi::CStr,
    to: &std::ffi::CStr,
    link_failed: impl FnOnce(io::Error) -> io::Result<()>,
) -> io::Result<()> {
    match result {
        Err(err) if no_exclusive_rename(&err) => {
            // SAFETY: `dir` is an open directory or `AT_FDCWD`, and both names are NUL-terminated.
            if let Err(err) = done(unsafe { libc::linkat(dir, from.as_ptr(), dir, to.as_ptr(), 0) }) {
                return link_failed(err);
            }
            // SAFETY: as above.
            done(unsafe { libc::unlinkat(dir, from.as_ptr(), 0) })
        }
        result => result,
    }
}

#[cfg(unix)]
pub(super) fn done(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
use super::windows::rename_exclusive;

#[cfg(not(any(windows, unix)))]
fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)?;
    fs::remove_file(from)
}

#[cfg(unix)]
pub(super) use super::named::unix::direct;

#[cfg(windows)]
pub(super) mod direct {
    use std::fs::{self, File};
    use std::io;
    use std::path::{Component, Path};

    use crate::fs::vfs::changed_meanwhile;
    use crate::fs::{FileKind, Stat, local};

    fn directory(path: &Path, make: bool) -> io::Result<Vec<File>> {
        if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut held = Vec::new();
        let dirs: Vec<_> = path.ancestors().filter(|dir| dir.file_name().is_some()).collect();
        for dir in dirs.into_iter().rev() {
            let file = match super::hold_directory(dir) {
                Err(err) if make && err.kind() == io::ErrorKind::NotFound => {
                    if let Err(err) = fs::create_dir(dir)
                        && err.kind() != io::ErrorKind::AlreadyExists
                    {
                        return Err(err);
                    }
                    super::hold_directory(dir)?
                }
                result => result?,
            };
            let stat = local::stat_of(&file.metadata()?);
            if stat.kind != FileKind::Dir || stat.is_link() {
                return Err(changed_meanwhile());
            }
            held.push(file);
        }
        Ok(held)
    }

    fn parent(path: &Path, make: bool) -> io::Result<Vec<File>> {
        directory(path.parent().ok_or(io::ErrorKind::InvalidInput)?, make)
    }

    pub(in crate::fs) fn create(path: &Path, kind: FileKind) -> io::Result<()> {
        super::checked(&[path])?;
        match kind {
            FileKind::Dir => directory(path, true).map(drop),
            FileKind::File => {
                let _held = parent(path, true)?;
                File::create_new(path).map(drop)
            }
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }

    pub(in crate::fs) fn rename(from: &Path, to: &Path, known: &Stat) -> io::Result<()> {
        super::checked(&[from, to])?;
        let _src = parent(from, false)?;
        let _dst = parent(to, true)?;
        if !local::entry_stat(from)?.moves_as(known) {
            return Err(changed_meanwhile());
        }
        super::rename_exclusive(from, to)
    }

    pub(in crate::fs) fn remove(path: &Path, known: &Stat) -> io::Result<()> {
        super::checked(&[path])?;
        let _held = parent(path, false)?;
        if !local::entry_stat(path)?.is_unchanged(known) {
            return Err(changed_meanwhile());
        }
        super::remove_file(path)
    }
}

#[cfg(not(any(windows, unix)))]
pub(super) mod direct {
    use std::io;
    use std::path::Path;

    pub(in crate::fs) fn create(_: &Path, _: crate::fs::FileKind) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(in crate::fs) fn rename(_: &Path, _: &Path, _: &crate::fs::Stat) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(in crate::fs) fn remove(_: &Path, _: &crate::fs::Stat) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Recursive copies preserve symlinks. Other copies follow them. Overwriting merges directories
/// and rejects two source names that resolve to one destination entry.
/// Cancellation may leave completed entries and private, partially filled directories.
pub fn copy(from: &Path, to: &Path, o: CopyOpts, cancel: &CancelToken) -> io::Result<u64> {
    checked(&[from, to])?;
    // Native copies preserve streams and metadata but can truncate an existing file.
    #[cfg(not(target_os = "linux"))]
    if !o.overwrite {
        check_cancel(cancel)?;
        if o.recursive {
            let kind = fs::symlink_metadata(from)?.file_type();
            if kind.is_symlink() {
                return copy_symlink(&fs::read_link(from)?, to, kind).map(|()| 0);
            }
        }
        if same_file(from, to)? {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        refuse_existing(to, o)?;
        return staged_copy(from, to, o, cancel, &mut CopyState::default(), rename_new);
    }
    copy_checked(from, to, o, cancel, &mut CopyState::default())
}

/// Recursive removal never follows symlinks out of the tree.
pub fn remove(p: &Path, o: RemoveOpts) -> io::Result<()> {
    checked(&[p])?;
    remove_checked(p, o)
}

pub fn sharing_violation(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
        error
            .raw_os_error()
            .is_some_and(|e| matches!(e.cast_unsigned(), ERROR_LOCK_VIOLATION | ERROR_SHARING_VIOLATION))
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

pub fn in_use_message(path: &Path, cancel: &CancelToken) -> io::Result<String> {
    #[cfg(windows)]
    if let Some((file, owners)) = super::windows::delete_blocker(path, cancel) {
        return Ok(format!(
            "{} is in use by {}",
            crate::path::shown(&file),
            owners.join(", ")
        ));
    }
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(format!(
        "{} is in use; Windows could not identify the process",
        crate::path::shown(path)
    ))
}

pub fn remove_file(p: &Path) -> io::Result<()> {
    checked(&[p])?;
    let meta = fs::symlink_metadata(p)?;
    if !meta.is_file() && !meta.is_symlink() {
        return Err(io::Error::other("expected a regular file or symlink"));
    }
    remove_link_or_file(p, &meta)
}

pub fn remove_empty_dir(p: &Path) -> io::Result<()> {
    checked(&[p])?;
    if !fs::symlink_metadata(p)?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    fs::remove_dir(p)
}

pub(super) fn check_cancel(cancel: &CancelToken) -> io::Result<()> {
    cancel
        .check()
        .map_err(|e| io::Error::new(io::ErrorKind::Interrupted, e))
}

/// Directories are checked after opening. A file or link can still be replaced between the
/// identity check and unlink, and emptied directories are removed by name.
pub(super) fn remove_entry(p: &Path, entry: &EntryId, cancel: &CancelToken) -> io::Result<()> {
    checked(&[p])?;
    check_cancel(cancel)?;
    let meta = fs::symlink_metadata(p)?;
    entry.check(&super::local::entry_id(p)?)?;
    if entry.kind() == FileKind::Dir {
        remove_tree(p, Some(entry), cancel)
    } else {
        remove_link_or_file(p, &meta)
    }
}

// Mutations are relative to the open parent. Replacing a child with a link while the
// walk is running cannot redirect deletion outside the selected tree.
#[cfg(unix)]
fn remove_tree(path: &Path, entry: Option<&EntryId>, cancel: &CancelToken) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("missing directory name"))?;
    let name = std::ffi::CString::new(name.as_bytes())?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = File::open(parent)?;
    let mut child = PathBuf::new();
    remove_at(parent.as_raw_fd(), &name, entry, cancel, &mut child).map_err(|err| {
        // Keep EPERM intact for the macOS privacy diagnostic. For EACCES the
        // top-level name alone doesn't tell the user which directory to check.
        if err.raw_os_error() == Some(libc::EACCES) && !child.as_os_str().is_empty() {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Permission denied at {child:?}"),
            )
        } else {
            err
        }
    })
}

#[cfg(unix)]
#[allow(
    unsafe_code,
    reason = "descriptor-relative directory traversal with openat and unlinkat"
)]
fn remove_at(
    parent: std::os::fd::RawFd,
    name: &std::ffi::CStr,
    entry: Option<&EntryId>,
    cancel: &CancelToken,
    relative: &mut PathBuf,
) -> io::Result<()> {
    use std::ffi::{CStr, OsStr};
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::ptr::NonNull;

    struct Stream(NonNull<libc::DIR>);
    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: fdopendir transferred sole ownership of the directory stream.
            unsafe { libc::closedir(self.0.as_ptr()) };
        }
    }

    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: parent is live throughout this call and name is NUL-terminated.
    let raw = unsafe { libc::openat(parent, name.as_ptr(), flags) };
    if raw < 0 {
        let err = io::Error::last_os_error();
        // An empty child can be removed without reading it. Never bypass
        // the identity check on the selected directory itself.
        if err.raw_os_error() == Some(libc::EACCES) && !relative.as_os_str().is_empty() {
            check_cancel(cancel)?;
            // SAFETY: the open parent anchors name and AT_REMOVEDIR only removes an empty directory.
            if unsafe { libc::unlinkat(parent, name.as_ptr(), libc::AT_REMOVEDIR) } == 0 {
                return Ok(());
            }
        }
        return Err(err);
    }
    // SAFETY: openat returned a newly owned descriptor.
    let dir = unsafe { File::from_raw_fd(raw) };
    if let Some(entry) = entry {
        entry.check(&super::local::open_entry_id(&dir)?)?;
    }
    let fd = OwnedFd::from(dir);
    // SAFETY: fd names a directory and remains owned here if fdopendir fails.
    let stream = Stream(
        NonNull::new(unsafe { libc::fdopendir(fd.as_raw_fd()) }).ok_or_else(io::Error::last_os_error)?,
    );
    let fd = fd.into_raw_fd();
    loop {
        check_cancel(cancel)?;
        // SAFETY: the stream is live and only this loop reads it.
        let entry = unsafe { libc::readdir(stream.0.as_ptr()) };
        if entry.is_null() {
            break;
        }
        // SAFETY: d_name is NUL-terminated and valid until this stream is read again.
        let child = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if child == c"." || child == c".." {
            continue;
        }
        // SAFETY: fd and child are live. With zero flags unlinkat cannot follow a link or remove a directory.
        if unsafe { libc::unlinkat(fd, child.as_ptr(), 0) } < 0 {
            let err = io::Error::last_os_error();
            // The relative name is only for diagnostics. Keep it on error.
            relative.push(OsStr::from_bytes(child.to_bytes()));
            if !matches!(err.raw_os_error(), Some(libc::EISDIR | libc::EPERM)) {
                return Err(err);
            }
            // macOS reports EPERM for directories as well as protected files.
            if let Err(walk) = remove_at(fd, child, None, cancel, relative) {
                return Err(if walk.kind() == io::ErrorKind::NotADirectory {
                    err
                } else {
                    walk
                });
            }
            relative.pop();
        }
    }
    check_cancel(cancel)?;
    // SAFETY: the original parent and name are live. AT_REMOVEDIR also verifies that the
    // directory is actually empty when enumeration ended.
    if unsafe { libc::unlinkat(parent, name.as_ptr(), libc::AT_REMOVEDIR) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Hold a directory against rename and reparse-point changes while using its children's paths.
#[cfg(windows)]
fn hold_directory(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
    };
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

#[cfg(windows)]
fn remove_tree(path: &Path, entry: Option<&EntryId>, cancel: &CancelToken) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt as _;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let dir = hold_directory(path)?;
    if let Some(entry) = entry {
        entry.check(&super::local::open_entry_id(&dir)?)?;
    }
    if dir.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        for child in fs::read_dir(path)? {
            check_cancel(cancel)?;
            let child = child?.path();
            let meta = fs::symlink_metadata(&child)?;
            if meta.is_dir() {
                remove_tree(&child, None, cancel)?;
            } else {
                remove_link_or_file(&child, &meta)?;
            }
        }
    }
    drop(dir);
    check_cancel(cancel)?;
    fs::remove_dir(path)
}

#[cfg(not(any(unix, windows)))]
fn remove_tree(path: &Path, _entry: Option<&EntryId>, _cancel: &CancelToken) -> io::Result<()> {
    fs::remove_dir_all(path)
}

pub fn create_dir_all(p: &Path) -> io::Result<()> {
    checked(&[p])?;
    fs::create_dir_all(p)
}

/// On Windows only the owner write bit controls the read-only attribute.
pub fn set_permissions(p: &Path, mode: u32) -> io::Result<()> {
    checked(&[p])?;
    fs::set_permissions(p, permissions(p, mode)?)
}

pub const SYMLINK_HELP: &str = "Windows requires administrator rights or Developer Mode for symbolic links. \
    If Windows refuses a link to a local directory, ned offers to make a junction with an absolute target. \
    For a file on the same volume, a hard link (\\[dir.hardlink]) needs neither.";

#[derive(Debug, thiserror::Error)]
#[error(
    "Windows makes symbolic links only for administrators or with Developer Mode on \
     (Settings > System > For developers). A hard link to a file (\\[dir.hardlink]) needs neither."
)]
pub struct SymlinkPrivilege {
    can_make_junction: bool,
}

impl SymlinkPrivilege {
    /// Recognizes only refusals reported by the local symbolic-link operation.
    pub fn from_error(err: &io::Error) -> Option<&Self> {
        err.get_ref()?.downcast_ref()
    }

    pub fn junction_question(&self) -> Option<&'static str> {
        self.can_make_junction.then_some(
            "Make a junction instead (an absolute folder link on this machine that Windows allows \
             without special rights)?",
        )
    }
}

#[cfg(any(windows, test))]
fn symlink_error(err: io::Error, can_make_junction: impl FnOnce() -> bool) -> io::Error {
    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
    if err.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            SymlinkPrivilege {
                can_make_junction: can_make_junction(),
            },
        )
    } else {
        err
    }
}

pub fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    checked(&[link])?;
    make_symlink(target, link)
}

/// Stage first so declining a junction after a privilege refusal leaves the old entry in place.
pub(super) fn replace_link(link: &Path, create: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    checked(&[link])?;
    let parent = fs::canonicalize(super::atomic::parent_of(link)?)?;
    let link = parent.join(link.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let before = super::if_present(super::local::entry_stat(&link))?;
    let staged = super::atomic::temp_path(&parent, Path::new("link"))?;
    create(&staged)?;
    let install = || {
        let Some(before) = before else {
            return rename_new(&staged, &link);
        };
        check_overwrite(&link, &before)?;
        install_link(&staged, &link, &parent)
    };
    install().map_err(
        |err| match super::if_present(remove(&staged, RemoveOpts::default())) {
            Ok(_) => err,
            Err(left) => left_behind(&err, &staged, &left),
        },
    )
}

/// Windows can refuse a rename between a file and a directory link.
fn install_link(staged: &Path, link: &Path, parent: &Path) -> io::Result<()> {
    #[cfg(windows)]
    use std::os::windows::fs::FileTypeExt;

    let Err(rename_error) = fs::rename(staged, link) else {
        return Ok(());
    };
    let Ok(old) = fs::symlink_metadata(link) else {
        return Err(rename_error);
    };
    if old.is_dir() {
        if fs::read_dir(link)?.next().is_some() {
            return Err(io::ErrorKind::DirectoryNotEmpty.into());
        }
    } else {
        #[cfg(not(windows))]
        return Err(rename_error);
        #[cfg(windows)]
        if old.permissions().readonly()
            || !(old.file_type().is_symlink_dir()
                || fs::symlink_metadata(staged)?.file_type().is_symlink_dir())
        {
            return Err(rename_error);
        }
    }
    install_with_backup(staged, link, parent)
}

fn install_with_backup(staged: &Path, link: &Path, parent: &Path) -> io::Result<()> {
    #[cfg(windows)]
    use super::windows::move_to_free_name;
    #[cfg(not(windows))]
    use rename_exclusive as move_to_free_name;
    let backup = super::atomic::temp_path(parent, Path::new("previous-link-destination"))?;
    let source = fs::symlink_metadata(staged)?;
    move_to_free_name(link, &backup)?;
    let install = || {
        if source.is_dir() {
            refuse_rename_over(&source, &backup, &super::local::entry_stat(&backup)?)?;
        }
        move_to_free_name(staged, link)
    };
    if let Err(err) = install() {
        if let Err(restore) = move_to_free_name(&backup, link) {
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "{err}. The original is at {} because restoring it failed: {restore}",
                    backup.display()
                ),
            ));
        }
        return Err(err);
    }
    remove(&backup, RemoveOpts::default()).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "{}. Could not remove the original at {}: {err}",
                if source.is_dir() {
                    "Copied the directory"
                } else if source.is_symlink() {
                    "Created the link"
                } else {
                    "Copied the file"
                },
                backup.display()
            ),
        )
    })
}

pub fn hard_link(target: &Path, link: &Path) -> io::Result<()> {
    checked(&[target, link])?;
    fs::hard_link(target, link)
}

/// Checks effective access. On Windows, directories count as writable even when marked read-only.
pub fn writable(p: &Path) -> io::Result<bool> {
    checked(&[p])?;
    sys::writable(p)
}

/// Bytes available to an unprivileged user.
pub fn free_space(dir: &Path) -> io::Result<u64> {
    checked(&[dir])?;
    sys::free_space(dir)
}

/// Keep appending if another instance prevents rotation.
pub(crate) fn open_log(path: &Path) -> io::Result<File> {
    const LIMIT: u64 = 1 << 20;
    if let Some(dir) = path.parent() {
        create_dir_all_mode(dir, 0o700)?;
    }
    checked(&[path])?;
    if fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > LIMIT) {
        let mut old = path.as_os_str().to_owned();
        old.push(".old");
        let _ = rename(path, Path::new(&old));
    }
    open_append(path, 0o600)
}

pub fn open_append(path: &Path, mode: u32) -> io::Result<File> {
    checked(&[path])?;
    let mut options = OpenOptions::new();
    options.read(true).append(true).create(true);
    with_mode(&mut options, mode);
    options.open(path)
}

/// Windows FlushFileBuffers requires write access even to flush another handle's writes.
pub fn sync_file(path: &Path) -> io::Result<()> {
    checked(&[path])?;
    let file = OpenOptions::new().write(true).open(path)?;
    if super::atomic::syncs_skipped() {
        return Ok(());
    }
    super::atomic::or_fsync(&file, file.sync_data())
}

/// Returns `false` on contention. Windows locks one byte far past EOF because locking
/// the file contents would block readers on other handles.
pub fn try_lock(file: &File) -> io::Result<bool> {
    #[cfg(windows)]
    return super::windows::try_lock(file);
    #[cfg(not(windows))]
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(fs::TryLockError::WouldBlock) => Ok(false),
        Err(fs::TryLockError::Error(err)) => Err(err),
    }
}

pub fn unlock(file: &File) -> io::Result<()> {
    #[cfg(windows)]
    return super::windows::unlock(file);
    #[cfg(not(windows))]
    file.unlock()
}

/// Existing directories keep their permissions.
pub fn create_dir_all_mode(dir: &Path, mode: u32) -> io::Result<()> {
    checked(&[dir])?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    dir_mode(&mut builder, mode);
    builder.create(dir)
}

pub(crate) fn checked(paths: &[&Path]) -> io::Result<()> {
    for path in paths {
        dirs::check_access(path)?;
    }
    Ok(())
}

fn move_across(from: &Path, to: &Path, cancel: &CancelToken) -> io::Result<Option<EntryId>> {
    let source = fs::symlink_metadata(from)?;
    let Some(target) = super::if_present(super::local::entry_stat(to))? else {
        return publish_across(from, to, cancel, rename_new);
    };
    refuse_rename_over(&source, to, &target)?;
    publish_across(from, to, cancel, |entry, dest| {
        check_overwrite(dest, &target)?;
        // Volumes without FileRenameInfoEx cannot replace even an empty directory.
        #[cfg(windows)]
        if target.kind == FileKind::Dir {
            return install_with_backup(entry, dest, &super::atomic::parent_of(dest)?);
        }
        fs::rename(entry, dest)
    })
}

fn check_overwrite(to: &Path, expected: &super::Stat) -> io::Result<()> {
    super::local::entry_stat(to)?.check_overwrite(expected)
}

fn refuse_rename_over(source: &fs::Metadata, to: &Path, target: &super::Stat) -> io::Result<()> {
    let refusal = |kind: io::ErrorKind, what: &str| io::Error::new(kind, format!("{} {what}", to.display()));
    match (source.is_dir(), target.kind == FileKind::Dir) {
        (true, true) if fs::read_dir(to)?.next().is_some() => {
            Err(refusal(io::ErrorKind::DirectoryNotEmpty, "is not empty"))
        }
        (true, false) => Err(refusal(io::ErrorKind::NotADirectory, "is not a directory")),
        (false, true) => Err(refusal(io::ErrorKind::IsADirectory, "is a directory")),
        _ => Ok(()),
    }
}

#[derive(Default)]
struct CopyState<'a> {
    staged: bool,
    /// The source root and entries already copied into existing folders, by identity.
    written: HashSet<super::FileId>,
    moved: Option<&'a mut Vec<(PathBuf, super::Stat)>>,
    #[cfg(target_os = "macos")]
    files: Vec<(PathBuf, super::FileId, u32)>,
}

fn move_stat(path: &Path, meta: &fs::Metadata) -> io::Result<super::Stat> {
    let mut stat = super::local::stat_of(meta);
    // The move and verification must use the same link count as LocalVfs.
    #[cfg(windows)]
    super::local::fill_id(&mut stat, &super::windows::open_entry(path)?)?;
    #[cfg(not(windows))]
    if stat.id.is_none() {
        stat.id = identity(path)?;
    }
    stat.id.ok_or(io::ErrorKind::Unsupported)?;
    Ok(stat)
}

impl CopyState<'_> {
    fn record(&mut self, path: &Path, meta: &fs::Metadata) -> io::Result<()> {
        if let Some(entries) = &mut self.moved {
            entries.push((path.to_owned(), move_stat(path, meta)?));
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn restore(&self, staged: &Path, published: &Path) -> io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        for (path, id, flags) in &self.files {
            let path = relocated(path, staged, published)?;
            let file = File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)?;
            if super::local::file_id(&file)? != Some(*id) {
                return Err(io::Error::other(format!(
                    "{} changed during copy",
                    path.display()
                )));
            }
            set_flags(&file, *flags)?;
        }
        Ok(())
    }
}

fn copy_checked(
    from: &Path,
    to: &Path,
    o: CopyOpts,
    cancel: &CancelToken,
    state: &mut CopyState<'_>,
) -> io::Result<u64> {
    check_cancel(cancel)?;
    let meta = if o.recursive {
        fs::symlink_metadata(from)?
    } else {
        fs::metadata(from)?
    };
    if !meta.is_dir() {
        return copy_entry(from, to, &meta, o, cancel, state);
    }
    if !o.recursive {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            format!("{} is a directory", from.display()),
        ));
    }
    if lies_within(to, from)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cannot copy {} into itself", from.display()),
        ));
    }
    // Merging into an ancestor can lead back into the source tree. Never
    // overwrite one of the files still being copied, even through an alias.
    if o.overwrite {
        state.written.extend(identity(from)?);
    }
    copy_tree(from, to, &meta, o, cancel, state)
}

fn copy_entry(
    from: &Path,
    to: &Path,
    meta: &fs::Metadata,
    o: CopyOpts,
    cancel: &CancelToken,
    state: &mut CopyState<'_>,
) -> io::Result<u64> {
    check_cancel(cancel)?;
    state.record(from, meta)?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        let target = fs::read_link(from)?;
        if o.overwrite {
            if same_entry(from, to)? {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            replace_link(to, |at| copy_symlink(&target, at, kind))?;
        } else {
            copy_symlink(&target, to, kind)?;
        }
        return Ok(0);
    }
    if !kind.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is a special file", from.display()),
        ));
    }
    if same_file(from, to)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} and {} are the same file", from.display(), to.display()),
        ));
    }
    refuse_existing(to, o)?;
    if state.staged {
        return copy_new(from, to, meta, o.preserve, cancel, state);
    }
    copy_contents(from, to, meta, o, cancel)
}

/// Replace a destination symlink itself without writing through it.
fn copy_contents(
    from: &Path,
    to: &Path,
    meta: &fs::Metadata,
    o: CopyOpts,
    cancel: &CancelToken,
) -> io::Result<u64> {
    let mut state = CopyState::default();
    let old = if o.overwrite {
        super::if_present(super::local::entry_stat(to))?
    } else {
        None
    };
    let Some(old) = old else {
        // Linux can copy directly because cleanup can identify the file even if `to` changes.
        #[cfg(target_os = "linux")]
        return copy_new(from, to, meta, o.preserve, cancel, &mut state);
        #[cfg(windows)]
        return staged_copy(from, to, o, cancel, &mut state, super::windows::move_to_free_name);
        #[cfg(not(any(target_os = "linux", windows)))]
        return staged_copy(from, to, o, cancel, &mut state, rename_new);
    };
    refuse_rename_over(meta, to, &old)?;
    staged_copy(from, to, o, cancel, &mut state, |staged, to| {
        check_overwrite(to, &old)?;
        if cfg!(windows) {
            install_link(staged, to, &super::atomic::parent_of(to)?)
        } else {
            fs::rename(staged, to)
        }
    })
}

/// Use the open file for all changes because another writer may replace `to`.
#[cfg(target_os = "linux")]
fn copy_new(
    from: &Path,
    to: &Path,
    meta: &fs::Metadata,
    preserve: bool,
    cancel: &CancelToken,
    state: &mut CopyState<'_>,
) -> io::Result<u64> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut source = File::open(from)?;
    let mut dest = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(meta.permissions().mode())
        .open(to)?;
    let copied = fill(&mut source, &mut dest, cancel).and_then(|bytes| {
        dest.set_permissions(meta.permissions())?;
        if preserve {
            dest.set_times(times_of(meta)?)?;
        }
        // A parent sync alone cannot report delayed write errors on this file.
        if state.moved.is_some() {
            super::atomic::sync_to_disk(&dest)?;
        }
        Ok(bytes)
    });
    match copied {
        // Reporting success can release a queued deletion of the source.
        // Leave a concurrent writer's file alone, even if it is the same inode.
        Ok(bytes)
            if !state.staged
                && (dest.metadata()?.len() != bytes || identity(to)? != super::local::file_id(&dest)?) =>
        {
            Err(io::Error::other("destination changed during copy"))
        }
        // Staged copies are cleaned up as a whole by `staged_copy`.
        Err(err) if !state.staged => match remove_unfinished(to, dest, |from, to| fs::rename(from, to)) {
            Ok(()) => Err(err),
            Err(left) => Err(left_behind(&err, to, &left)),
        },
        copied => copied,
    }
}

/// Check identity again after the claim in case a replacement won the race. Close before
/// unlinking because NFS and some FUSE drives keep open files under a temporary name.
#[cfg(target_os = "linux")]
fn remove_unfinished(
    to: &Path,
    made: File,
    claim: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let ours = super::local::file_id(&made)?;
    if super::if_present(identity(to))? != Some(ours) {
        return Ok(());
    }
    let parent = super::atomic::parent_of(to)?;
    let dir = private_dir(&parent, "copy").or_else(|err| {
        // Free space for the claim directory if possible.
        if !matches!(
            err.kind(),
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
        ) {
            return Err(err);
        }
        made.set_len(0)?;
        private_dir(&parent, "copy")
    })?;
    let claimed = dir.join("entry");
    let removed = claim(to, &claimed).and_then(|()| {
        if identity(&claimed)? == ours {
            drop(made);
            fs::remove_file(&claimed)
        } else {
            rename_exclusive(&claimed, to)
        }
    });
    fs::remove_dir(&dir).map_err(|kept| {
        let why = removed.as_ref().err().unwrap_or(&kept);
        io::Error::other(format!("{} stays: {why}", dir.display()))
    })?;
    removed
}

/// Native copy preserves streams and attributes but cannot be cancelled mid-file.
#[cfg(not(target_os = "linux"))]
fn copy_new(
    from: &Path,
    to: &Path,
    meta: &fs::Metadata,
    preserve: bool,
    _cancel: &CancelToken,
    state: &mut CopyState<'_>,
) -> io::Result<u64> {
    let copy = fs::copy(from, to);
    // A failed native copy can still have left a locked clone. Clear
    // the lock before anything else needs to open or remove that file.
    #[cfg(target_os = "macos")]
    {
        let unlocked = unlock_clone(to);
        if copy.is_ok()
            && let Some((id, flags)) = unlocked?
            && preserve
        {
            state.files.push((to.to_owned(), id, flags));
            if state.moved.is_some() {
                super::atomic::sync_to_disk(&File::open(to)?)?;
            }
            return copy;
        }
    }
    let bytes = copy?;
    copied_times(to, meta, preserve)?;
    if state.moved.is_some() {
        #[cfg(not(windows))]
        super::atomic::sync_to_disk(&File::open(to)?)?;
        #[cfg(windows)]
        {
            // FlushFileBuffers needs a writable handle. The copy is still private.
            let mode = fs::metadata(to)?.permissions();
            if mode.readonly() {
                fs::set_permissions(to, permissions(to, 0o600)?)?;
            }
            sync_file(to)?;
            if mode.readonly() {
                fs::set_permissions(to, mode)?;
            }
        }
    }
    Ok(bytes)
}

#[cfg(not(target_os = "linux"))]
fn copied_times(to: &Path, meta: &fs::Metadata, preserve: bool) -> io::Result<()> {
    if preserve {
        keep_file_times(to, meta)
    } else {
        fresh_file_times(to)
    }
}

#[cfg(target_os = "linux")]
fn fill(source: &mut File, dest: &mut File, cancel: &CancelToken) -> io::Result<u64> {
    use std::io::Read;
    const CHUNK_BYTES: u64 = 1 << 20;
    let mut bytes = 0;
    loop {
        check_cancel(cancel)?;
        let n = io::copy(&mut source.by_ref().take(CHUNK_BYTES), dest)?;
        bytes += n;
        if n < CHUNK_BYTES {
            return Ok(bytes);
        }
    }
}

fn copy_tree(
    from: &Path,
    to: &Path,
    meta: &fs::Metadata,
    o: CopyOpts,
    cancel: &CancelToken,
    state: &mut CopyState<'_>,
) -> io::Result<u64> {
    state.record(from, meta)?;
    let created = match fs::symlink_metadata(to) {
        Ok(_) if !o.overwrite => return Err(already_exists(to)),
        Ok(existing) if !existing.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a directory", to.display()),
            ));
        }
        Ok(_) => false,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // Keep unfinished directories private even if cancelled.
            create_private_dir(to)?;
            true
        }
        Err(err) => return Err(err),
    };
    let children = CopyOpts {
        overwrite: o.overwrite && !created,
        ..o
    };
    let mut bytes = 0;
    for entry in fs::read_dir(from)? {
        if cancel.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("the copy of {} was cancelled", from.display()),
            ));
        }
        let entry = entry?;
        if attribute_companion(from, &entry.file_name()) {
            continue;
        }
        let source = entry.path();
        let target = to.join(entry.file_name());
        // Two spellings can name one entry here. Compare links themselves, even dangling ones.
        if children.overwrite
            && let Some(Some(id)) = super::if_present(identity(&target))?
            && state.written.contains(&id)
        {
            return Err(already_exists(&target));
        }
        let child = fs::symlink_metadata(&source)?;
        bytes += if child.is_dir() {
            copy_tree(&source, &target, &child, children, cancel, state)?
        } else {
            copy_entry(&source, &target, &child, children, cancel, state)?
        };
        if children.overwrite {
            let id = identity(&target)?.ok_or(io::ErrorKind::Unsupported)?;
            state.written.insert(id);
        }
    }
    // Merged directories keep their own extended attributes.
    #[cfg(target_os = "macos")]
    if created {
        copy_dir_attributes(from, to)?;
    }
    // Last, so a read-only source directory never keeps its copy from being filled.
    if created {
        fs::set_permissions(to, meta.permissions())?;
    }
    if o.preserve {
        keep_dir_times(to, meta)?;
    }
    if state.moved.is_some() {
        super::atomic::sync_dir(to)?;
    }
    Ok(bytes)
}

fn already_exists(to: &Path) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, format!("{} exists", to.display()))
}

fn refuse_existing(to: &Path, o: CopyOpts) -> io::Result<()> {
    if !o.overwrite && fs::symlink_metadata(to).is_ok() {
        return Err(already_exists(to));
    }
    Ok(())
}

/// FAT and exFAT derive file IDs from directory entry positions, so moving changes the ID.
pub(super) fn ids_follow_entries(path: &Path) -> bool {
    #[cfg(windows)]
    return super::windows::ids_follow_entries(path).unwrap_or(false);
    #[cfg(target_os = "macos")]
    return fat_volume(path);
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = path;
        false
    }
}

#[cfg(target_os = "macos")]
fn fat_volume(path: &Path) -> bool {
    volume_type(path).is_ok_and(|name| matches!(&name[..], b"msdos" | b"exfat"))
}

/// On FAT and exFAT, macOS moves the AppleDouble file `._X` with `X` unless `X` itself
/// starts with `._`. Check the magic number to avoid skipping ordinary files.
#[cfg(target_os = "macos")]
pub(super) fn attribute_companion(dir: &Path, name: &std::ffi::OsStr) -> bool {
    use std::io::Read as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    const APPLE_DOUBLE: [u8; 4] = [0x00, 0x05, 0x16, 0x07];
    let Some(sibling) = name
        .as_bytes()
        .strip_prefix(b"._")
        .filter(|sibling| !sibling.is_empty() && !sibling.starts_with(b"._"))
    else {
        return false;
    };
    if !fat_volume(dir) || fs::symlink_metadata(dir.join(std::ffi::OsStr::from_bytes(sibling))).is_err() {
        return false;
    }
    let mut magic = [0; 4];
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(name))
        .and_then(|mut file| {
            if !file.metadata()?.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            file.read_exact(&mut magic)
        })
        .is_ok_and(|()| magic == APPLE_DOUBLE)
}

#[cfg(target_os = "macos")]
fn attributes_beside(dir: &Path) -> bool {
    let Some(name) = dir.file_name() else {
        return false;
    };
    let mut companion = std::ffi::OsString::from("._");
    companion.push(name);
    super::atomic::parent_of(dir).is_ok_and(|parent| attribute_companion(&parent, &companion))
}

#[cfg(unix)]
fn open_dir(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "fcopyfile copies between two open descriptors")]
fn copy_dir_attributes(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    let (source, dest) = (open_dir(from)?, open_dir(to)?);
    // SAFETY: both descriptors are open for the whole call, and a null state is allowed.
    let result = unsafe {
        libc::fcopyfile(
            source.as_raw_fd(),
            dest.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_XATTR,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Check attributes stored in the AppleDouble file skipped by the tree walk.
#[cfg(target_os = "macos")]
fn same_dir_attributes(source: &Path, copy: &Path) -> io::Result<bool> {
    use super::xattr;
    if !attributes_beside(source) {
        return Ok(true);
    }
    let (source, copy) = (open_dir(source)?, open_dir(copy)?);
    for name in xattr::names(&source)? {
        if xattr::copied(&name) && xattr::value(&source, &name)? != xattr::value(&copy, &name)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn attribute_companion(_dir: &Path, _name: &std::ffi::OsStr) -> bool {
    false
}

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "statfs takes a NUL-terminated pathname and fills a C struct"
)]
fn volume_type(path: &Path) -> io::Result<Vec<u8>> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt as _;
    let name = CString::new(path.as_os_str().as_bytes())?;
    let mut info = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `name` is NUL-terminated and `info` is a writable statfs.
    if unsafe { libc::statfs(name.as_ptr(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statfs succeeded, so it filled `info`, whose type name is NUL-terminated.
    let info = unsafe { info.assume_init() };
    // SAFETY: `f_fstypename` is a NUL-terminated array inside `info`.
    Ok(unsafe { CStr::from_ptr(info.f_fstypename.as_ptr()) }
        .to_bytes()
        .to_vec())
}

#[cfg(windows)]
fn identity(path: &Path) -> io::Result<Option<super::FileId>> {
    super::local::file_id(&super::windows::open_entry(path)?)
}
#[cfg(not(windows))]
fn identity(path: &Path) -> io::Result<Option<super::FileId>> {
    Ok(super::local::stat_of(&fs::symlink_metadata(path)?).id)
}

/// Compare the links themselves, including through aliased parent directories.
fn same_entry(from: &Path, to: &Path) -> io::Result<bool> {
    let id = identity(from)?;
    Ok(id.is_some() && Some(id) == super::if_present(identity(to))?)
}

fn same_file(from: &Path, to: &Path) -> io::Result<bool> {
    let target = match super::local::path_id(to) {
        Ok(id) => id,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let source = super::local::path_id(from)?;
    Ok(source.is_some() && source == target)
}

fn lies_within(to: &Path, from: &Path) -> io::Result<bool> {
    let from = crate::path::canonical(from)?;
    // `to` need not exist yet: resolve its nearest existing ancestor and append the rest.
    let mut rest = Vec::new();
    let mut probe = to.to_path_buf();
    let resolved = loop {
        match crate::path::canonical(&probe) {
            Ok(resolved) => break resolved,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let Some(name) = probe.file_name().map(ToOwned::to_owned) else {
                    return Ok(false);
                };
                rest.push(name);
                if !probe.pop() || probe.as_os_str().is_empty() {
                    probe = PathBuf::from(".");
                }
            }
            Err(err) => return Err(err),
        }
    };
    let to = rest.iter().rev().fold(resolved, |path, name| path.join(name));
    Ok(to.starts_with(&from))
}

fn remove_checked(p: &Path, o: RemoveOpts) -> io::Result<()> {
    let meta = fs::symlink_metadata(p)?;
    match (meta.is_dir(), o.recursive) {
        (true, true) => fs::remove_dir_all(p),
        (true, false) => fs::remove_dir(p),
        (false, _) => remove_link_or_file(p, &meta),
    }
}

fn times_of(meta: &fs::Metadata) -> io::Result<FileTimes> {
    Ok(FileTimes::new()
        .set_accessed(meta.accessed()?)
        .set_modified(meta.modified()?))
}

/// The copy may already be read-only. `futimens` accepts an owner's read-only handle.
#[cfg(all(unix, not(target_os = "linux")))]
fn keep_file_times(to: &Path, meta: &fs::Metadata) -> io::Result<()> {
    let file = File::open(to)?;
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        if file.metadata()?.st_flags() & LOCKS != 0 {
            return Ok(());
        }
    }
    file.set_times(times_of(meta)?)
}

/// Only used inside the private staging directory. Clear a clone's lock even
/// when the process has no spare descriptor to open it.
#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "lchflags has no safe wrapper and does not follow a symlink"
)]
fn unlock_clone(path: &Path) -> io::Result<Option<(super::FileId, u32)>> {
    use std::os::macos::fs::MetadataExt;
    use std::os::unix::ffi::OsStrExt;
    let meta = fs::symlink_metadata(path)?;
    let flags = meta.st_flags();
    if flags & LOCKS == 0 {
        return Ok(None);
    }
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the path is NUL-terminated and live through the call.
    if unsafe { libc::lchflags(name.as_ptr(), flags & !LOCKS) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let id = super::local::stat_of(&meta)
        .id
        .ok_or(io::ErrorKind::Unsupported)?;
    Ok(Some((id, flags)))
}

/// Finder locks prevent timestamp changes.
#[cfg(target_os = "macos")]
const LOCKS: u32 = libc::UF_IMMUTABLE | libc::UF_APPEND;

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "fchflags(2) on the copy's own descriptor")]
fn set_flags(file: &File, flags: u32) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: file owns the descriptor for the whole call.
    if unsafe { libc::fchflags(file.as_raw_fd(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn fresh_file_times(to: &Path) -> io::Result<()> {
    use std::os::macos::fs::MetadataExt;
    let file = File::open(to)?;
    let flags = file.metadata()?.st_flags();
    if flags & LOCKS != 0 {
        set_flags(&file, flags & !LOCKS)?;
    }
    let now = std::time::SystemTime::now();
    file.set_times(FileTimes::new().set_accessed(now).set_modified(now))
}

pub const HAS_TOUCH: bool = !cfg!(windows);

/// Filling a directory changes its status time. Check its stable identity on
/// the open directory and use that same handle for both metadata updates.
pub fn finish_directory(
    path: &Path,
    entry: &EntryId,
    modified: Option<std::time::SystemTime>,
    mode: u32,
) -> io::Result<()> {
    checked(&[path])?;
    #[cfg(unix)]
    let file = open_dir(path)?;
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_WRITE_ATTRIBUTES,
        };
        OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?
    };
    #[cfg(not(any(unix, windows)))]
    let file = File::open(path)?;
    let now = super::local::open_entry_id(&file)?;
    if now.kind() != FileKind::Dir
        || entry.kind() != FileKind::Dir
        || entry.moved_identity() != now.moved_identity()
    {
        return Err(io::Error::other(super::REPLACED));
    }
    if let Some(time) = modified {
        file.set_modified(time)?;
    }
    if cfg!(unix) {
        file.set_permissions(permissions(path, mode)?)?;
    }
    Ok(())
}

/// On Windows, requesting only attribute access lets us set times on read-only files too.
pub fn set_file_time(path: &Path, time: std::time::SystemTime) -> io::Result<()> {
    checked(&[path])?;
    set_times(path, FileTimes::new().set_accessed(time).set_modified(time))
}

pub fn set_modified(path: &Path, time: std::time::SystemTime) -> io::Result<()> {
    checked(&[path])?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = OpenOptions::new();
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        opts.read(true)
            .open(path)
            .or_else(|_| opts.read(false).write(true).open(path))?
            .set_modified(time)
    }
    #[cfg(not(unix))]
    set_times(path, FileTimes::new().set_modified(time))
}

fn set_times(path: &Path, times: FileTimes) -> io::Result<()> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES};
        // FILE_WRITE_ATTRIBUTES, and FILE_FLAG_BACKUP_SEMANTICS for a directory.
        OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?
    };
    #[cfg(not(windows))]
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_times(times)
}

/// Keep `fs::copy` timestamps.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn fresh_file_times(_to: &Path) -> io::Result<()> {
    Ok(())
}

/// `SetFileTime` needs `FILE_WRITE_ATTRIBUTES`, which a read-only file still grants.
#[cfg(windows)]
fn keep_file_times(to: &Path, meta: &fs::Metadata) -> io::Result<()> {
    set_times(to, times_of(meta)?)
}

#[cfg(unix)]
fn keep_dir_times(to: &Path, meta: &fs::Metadata) -> io::Result<()> {
    File::open(to)?.set_times(times_of(meta)?)
}

#[cfg(not(unix))]
fn keep_dir_times(to: &Path, meta: &fs::Metadata) -> io::Result<()> {
    set_times(to, times_of(meta)?)
}

pub fn attributes() -> Attributes {
    if cfg!(unix) {
        Attributes::UNIX
    } else {
        Attributes::WINDOWS
    }
}

#[cfg(unix)]
fn permissions(_p: &Path, mode: u32) -> io::Result<fs::Permissions> {
    use std::os::unix::fs::PermissionsExt;
    Ok(fs::Permissions::from_mode(mode & 0o7777))
}

#[cfg(not(unix))]
fn permissions(p: &Path, mode: u32) -> io::Result<fs::Permissions> {
    let mut permissions = fs::metadata(p)?.permissions();
    permissions.set_readonly(mode & 0o200 == 0);
    Ok(permissions)
}

#[cfg(unix)]
fn make_symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// A relative target may be outside the staged tree. Its type belongs to the
/// original Windows link even when the target is currently absent.
fn copy_symlink(target: &Path, link: &Path, kind: fs::FileType) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        make_windows_symlink(target, link, Some(kind.is_symlink_dir()))
    }
    #[cfg(not(windows))]
    {
        let _ = kind;
        make_symlink(target, link)
    }
}

/// Windows requires backslashes in relative link targets. A dangling target defaults to a file link.
#[cfg(windows)]
fn make_symlink(target: &Path, link: &Path) -> io::Result<()> {
    make_windows_symlink(target, link, None)
}

#[cfg(windows)]
fn make_windows_symlink(target: &Path, link: &Path, directory: Option<bool>) -> io::Result<()> {
    let target = crate::path::native(target);
    let resolved = match link.parent() {
        Some(dir) => dir.join(&target),
        None => target.clone(),
    };
    let directory = directory.unwrap_or_else(|| resolved.is_dir());
    let made = if directory {
        std::os::windows::fs::symlink_dir(&target, link)
    } else {
        std::os::windows::fs::symlink_file(&target, link)
    };
    made.map_err(|err| {
        symlink_error(err, || {
            directory && super::windows::local_junction_paths(&resolved, link)
        })
    })
}

/// MountPointReparseBuffer for a local DOS path (UTF-16 units without a terminator). Offsets are
/// bytes from PathBuffer. Each length excludes its name's NUL, while ReparseDataLength includes both.
#[cfg(any(windows, test))]
pub(super) fn mount_point_buffer(path: &[u16]) -> io::Result<Vec<u8>> {
    const TAG: u32 = 0xa000_0003; // IO_REPARSE_TAG_MOUNT_POINT
    const LIMIT: usize = 16 * 1024; // MAXIMUM_REPARSE_DATA_BUFFER_SIZE
    let prefix = [0x5c, 0x3f, 0x3f, 0x5c]; // \??\ before the substitute name
    // Two eight-byte headers, the NT prefix, two copies of the path and two UTF-16 NULs.
    const NAME_UNITS: usize = (LIMIT - 28) / 2;
    if path.len() > NAME_UNITS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Junction target is too long",
        ));
    }
    // The print name is optional. Leave it empty if duplicating a long path would exceed the limit.
    let print = if path.len() * 2 <= NAME_UNITS { path } else { &[] };
    let print_len = (print.len() * 2) as u16;
    let substitute_len = 8 + (path.len() * 2) as u16;
    let data_len = 8 + substitute_len + 2 + print_len + 2;
    let mut data = Vec::with_capacity(8 + usize::from(data_len));
    data.extend(TAG.to_le_bytes());
    for field in [data_len, 0, 0, substitute_len, substitute_len + 2, print_len] {
        data.extend(field.to_le_bytes());
    }
    for unit in prefix
        .into_iter()
        .chain(path.iter().copied())
        .chain([0])
        .chain(print.iter().copied())
        .chain([0])
    {
        data.extend(unit.to_le_bytes());
    }
    Ok(data)
}

#[cfg(unix)]
#[allow(unsafe_code, reason = "faccessat(2) and statvfs(3)")]
mod sys {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn c_path(p: &Path) -> io::Result<CString> {
        CString::new(p.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the path holds a NUL byte"))
    }

    pub(super) fn writable(p: &Path) -> io::Result<bool> {
        let path = c_path(p)?;
        // SAFETY: `path` is a NUL-terminated string that outlives the call, which only reads it.
        let status = unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::W_OK, libc::AT_EACCESS) };
        if status == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EACCES | libc::EROFS | libc::EPERM | libc::ETXTBSY) => Ok(false),
            _ => Err(err),
        }
    }

    pub(super) fn free_space(dir: &Path) -> io::Result<u64> {
        let path = c_path(dir)?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: `path` is a NUL-terminated string that outlives the call and `stat` is valid for writes of
        // a `statvfs`; the call fills it whole when it returns 0, the only case in which it is read.
        let stat = unsafe {
            if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            stat.assume_init()
        };
        #[allow(
            clippy::useless_conversion,
            reason = "the field types differ between the C libraries"
        )]
        let (blocks, size) = (u64::from(stat.f_bavail), u64::from(stat.f_frsize));
        Ok(blocks.saturating_mul(size))
    }
}

#[cfg(not(unix))]
mod sys {
    use std::io;
    use std::path::Path;

    pub(super) fn writable(p: &Path) -> io::Result<bool> {
        let meta = std::fs::metadata(p)?;
        // Windows marks customized folders (Desktop, Documents) read-only and refuses nothing in them.
        Ok(meta.is_dir() || !meta.permissions().readonly())
    }

    pub(super) fn free_space(_dir: &Path) -> io::Result<u64> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this platform does not report free space",
        ))
    }
}

#[cfg(not(windows))]
fn remove_link_or_file(p: &Path, _meta: &fs::Metadata) -> io::Result<()> {
    fs::remove_file(p)
}

/// A directory symlink is removed as a directory on Windows.
#[cfg(windows)]
fn remove_link_or_file(p: &Path, meta: &fs::Metadata) -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    if meta.file_type().is_symlink_dir() {
        fs::remove_dir(p)
    } else {
        fs::remove_file(p)
    }
}

#[cfg(unix)]
fn with_mode(options: &mut OpenOptions, mode: u32) {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(mode);
}

#[cfg(not(unix))]
fn with_mode(_options: &mut OpenOptions, _mode: u32) {}

#[cfg(unix)]
fn dir_mode(builder: &mut fs::DirBuilder, mode: u32) {
    use std::os::unix::fs::DirBuilderExt;
    builder.mode(mode);
}

#[cfg(not(unix))]
fn dir_mode(_builder: &mut fs::DirBuilder, _mode: u32) {}

#[cfg(test)]
mod tests {
    use super::super::local::entry_id;
    use super::*;

    #[cfg(unix)]
    #[test]
    fn staging_a_symlink_preserves_a_concurrent_edit_at_its_destination() {
        let dir = crate::test_tools::Scratch::new("link-edited").unwrap();
        let link = dir.join("report");
        fs::write(&link, "original").unwrap();
        let result = replace_link(&link, |staged| {
            symlink(Path::new("incoming"), staged)?;
            fs::write(&link, "edited during staging")
        });
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&link).unwrap(), "edited during staging");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        replace_link(&link, |at| symlink(Path::new("incoming"), at)).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("incoming"));
    }

    #[cfg(unix)]
    #[test]
    fn link_overwrites_compare_entries_and_stage_before_replacing() {
        let dir = scratch("copy-link");
        let (a, b) = (dir.join("a"), dir.join("b"));
        let target = dir.join("file");
        fs::write(&target, "old").unwrap();
        for path in [&a, &b] {
            symlink(&target, path).unwrap();
        }
        let opts = CopyOpts {
            recursive: true,
            overwrite: true,
            preserve: false,
        };
        assert!(copy(&a, &a, opts, &CancelToken::never()).is_err());
        assert_eq!(fs::read_link(&a).unwrap(), target);
        copy(&a, &b, opts, &CancelToken::never()).unwrap();
        assert_eq!(fs::read_link(&b).unwrap(), target);
        let source = dir.join("new");
        fs::write(&source, "new").unwrap();
        move_across(&source, &b).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
        assert_eq!(fs::read_to_string(&b).unwrap(), "new");
        assert!(!fs::symlink_metadata(&b).unwrap().is_symlink());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_cancelled_copy_leaves_no_partial_file_and_keeps_the_one_it_would_replace() {
        let dir = std::env::temp_dir().join(format!("ned-copy-cancel-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("a scratch directory");
        let from = dir.join("from");
        fs::write(&from, vec![b'x'; 3 << 20]).expect("the source");
        let meta = fs::metadata(&from).expect("its metadata");
        let cancelled = CancelToken::detached();
        cancelled.cancel();
        let new = dir.join("new");
        let err = copy_contents(&from, &new, &meta, CopyOpts::default(), &cancelled).expect_err("cancelled");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(!new.exists(), "the new file is removed");
        let old = dir.join("old");
        fs::write(&old, "keep me").expect("the file in the way");
        let overwrite = CopyOpts {
            overwrite: true,
            ..CopyOpts::default()
        };
        copy_contents(&from, &old, &meta, overwrite, &cancelled).expect_err("cancelled");
        assert_eq!(fs::read_to_string(&old).expect("the old file"), "keep me");
        let mut names: Vec<_> = fs::read_dir(&dir)
            .expect("the directory")
            .map(|e| e.expect("an entry").file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["from", "old"], "no temporary file is left");
        let copied = copy_contents(&from, &old, &meta, overwrite, &CancelToken::never()).expect("the copy");
        assert_eq!(copied, 3 << 20);
        assert_eq!(fs::metadata(&old).expect("the copy").len(), 3 << 20);
        fs::remove_dir_all(&dir).expect("cleaned up");
    }

    #[test]
    fn only_a_privilege_refusal_for_a_directory_offers_a_junction() {
        for directory in [false, true] {
            let err = symlink_error(io::Error::from_raw_os_error(1314), || directory);
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(
                SymlinkPrivilege::from_error(&err)
                    .unwrap()
                    .junction_question()
                    .is_some(),
                directory
            );
        }
        let denied = symlink_error(io::Error::from_raw_os_error(5), || {
            panic!("not a privilege error")
        });
        assert_eq!(denied.raw_os_error(), Some(5));
        assert!(SymlinkPrivilege::from_error(&denied).is_none());
    }

    #[test]
    fn mount_point_offsets_and_lengths_count_utf16_bytes() {
        let path: Vec<_> = r"C:\📁".encode_utf16().collect();
        let buffer = mount_point_buffer(&path).unwrap();
        assert_eq!(
            &buffer[..16],
            &[3, 0, 0, 160, 40, 0, 0, 0, 0, 0, 18, 0, 20, 0, 10, 0]
        );
        let (units, remainder) = buffer[16..].as_chunks::<2>();
        assert!(remainder.is_empty(), "the names contain whole UTF-16 code units");
        let names: Vec<_> = units.iter().copied().map(u16::from_le_bytes).collect();
        assert_eq!(String::from_utf16(&names).unwrap(), "\\??\\C:\\📁\0C:\\📁\0");
        assert_eq!(mount_point_buffer(&vec![1; 4089]).unwrap().len(), 16_384);
        let longest = mount_point_buffer(&vec![1; 8178]).unwrap();
        assert_eq!(longest.len(), 16_384);
        assert_eq!(&longest[14..16], &[0, 0], "empty print name");
        assert!(mount_point_buffer(&vec![1; 8179]).is_err());
    }

    fn move_across(from: &Path, to: &Path) -> io::Result<()> {
        super::move_across(from, to, &CancelToken::never()).map(drop)
    }

    fn publish_across(
        from: &Path,
        to: &Path,
        publish: impl FnOnce(&Path, &Path) -> io::Result<()>,
    ) -> io::Result<()> {
        super::publish_across(from, to, &CancelToken::never(), publish).map(drop)
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-ops-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entries(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter(|entry| !attribute_companion(dir, &entry.as_ref().unwrap().file_name()))
            .count()
    }

    #[test]
    fn file_and_directory_removals_preserve_replacements_of_the_other_kind() {
        let dir = scratch("typed-removal");
        let path = dir.join("draft");
        fs::create_dir(&path).unwrap();
        assert!(remove_file(&path).is_err());
        assert!(path.is_dir());
        remove_empty_dir(&path).unwrap();
        fs::write(&path, b"only copy").unwrap();
        assert!(remove_empty_dir(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"only copy");
        remove_file(&path).unwrap();
        remove_empty_dir(&dir).unwrap();
    }

    #[test]
    fn exclusive_move_preserves_a_destination_that_appeared_after_planning() {
        let dir = scratch("exclusive-move");
        let (source, target) = (dir.join("source"), dir.join("target"));
        fs::write(&source, b"ours").unwrap();
        fs::write(&target, b"theirs").unwrap();
        assert_eq!(
            move_new(&source, &target).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&target).unwrap(), b"theirs");
        assert_eq!(fs::read(&source).unwrap(), b"ours");
        fs::remove_file(&target).unwrap();
        let result = publish_across(&source, &target, |staged, to| {
            fs::write(to, b"arrived")?;
            rename_new(staged, to)
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&source).unwrap(), b"ours");
        assert_eq!(fs::read(&target).unwrap(), b"arrived");
        fs::remove_file(&target).unwrap();
        move_new(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"ours");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_save_during_staging_keeps_the_new_destination_and_the_source() {
        let dir = crate::test_tools::Scratch::new("move-overwrite").unwrap();
        let (source, target) = (dir.join("source"), dir.join("target"));
        fs::write(&source, b"ours").unwrap();
        for replace in [false, true] {
            fs::write(&target, b"old").unwrap();
            let old = super::super::local::entry_stat(&target).unwrap();
            let result = publish_across(&source, &target, |entry, dest| {
                if replace {
                    fs::rename(dest, dir.join("aside"))?;
                }
                fs::write(dest, b"later edit")?;
                check_overwrite(dest, &old)?;
                fs::rename(entry, dest)
            });
            assert!(result.is_err());
            assert_eq!(fs::read(&source).unwrap(), b"ours");
            assert_eq!(fs::read(&target).unwrap(), b"later edit");
            assert_eq!(entries(&dir), if replace { 3 } else { 2 });
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_exclusive_move_where_the_flag_is_refused_checks_the_name_and_renames() {
        let dir = scratch("exclusive-refused");
        let (source, target) = (dir.join("source"), dir.join("target"));
        let c_name = |path: &Path| {
            use std::os::unix::ffi::OsStrExt as _;
            std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap()
        };
        let publish = |refusal| {
            exclusive_or_link(
                refusal,
                libc::AT_FDCWD,
                &c_name(&source),
                &c_name(&target),
                |err| rename_after_link_error(&source, &target, err),
            )
        };
        for code in [libc::EINVAL, libc::ENOTSUP, libc::ENOSYS] {
            let refused = || Err(io::Error::from_raw_os_error(code));
            fs::write(&source, b"ours").unwrap();
            fs::write(&target, b"theirs").unwrap();
            let err = publish(refused()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{code}");
            assert_eq!(fs::read(&target).unwrap(), b"theirs");
            assert_eq!(fs::read(&source).unwrap(), b"ours");
            fs::remove_file(&target).unwrap();
            publish(refused()).unwrap();
            assert_eq!(fs::read(&target).unwrap(), b"ours", "{code}");
            assert!(!source.exists());
            fs::remove_file(&target).unwrap();

            fs::create_dir(&source).unwrap();
            fs::write(source.join("child"), b"inside").unwrap();
            fs::create_dir(&target).unwrap();
            assert_eq!(
                publish(refused()).unwrap_err().kind(),
                io::ErrorKind::AlreadyExists
            );
            assert!(target.is_dir() && !target.join("child").exists());
            fs::remove_dir(&target).unwrap();
            // A directory cannot be hard linked. Exclusive publication must
            // leave it private when the kernel refuses the rename flag.
            assert!(
                exclusive_or_link(refused(), libc::AT_FDCWD, &c_name(&source), &c_name(&target), Err)
                    .is_err()
            );
            assert!(!target.exists());
            assert_eq!(fs::read(source.join("child")).unwrap(), b"inside");
            publish(refused()).unwrap();
            assert_eq!(fs::read(target.join("child")).unwrap(), b"inside");
            assert!(!source.exists());
            fs::remove_dir_all(&target).unwrap();
        }
        fs::write(&source, b"ours").unwrap();
        for code in [libc::EACCES, libc::EPERM] {
            let denied = publish(Err(io::Error::from_raw_os_error(code)));
            assert_eq!(denied.unwrap_err().raw_os_error(), Some(code));
        }
        assert!(!target.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    const ALL: CopyOpts = CopyOpts {
        overwrite: true,
        recursive: true,
        preserve: false,
    };

    #[test]
    fn a_file_another_handle_holds_and_locks_is_synced_and_a_missing_one_not_created() {
        use std::io::Write as _;
        let dir = scratch("sync");
        let path = dir.join("history.jsonl");
        let mut appender = open_append(&path, 0o600).unwrap();
        assert!(try_lock(&appender).unwrap());
        appender.write_all(b"{}\n").unwrap();
        let reader = File::open(&path).unwrap();
        sync_file(&path).expect("synced while another handle appends and holds the lock");
        appender.write_all(b"{}\n").unwrap();
        sync_file(&path).expect("synced again");
        assert_eq!(fs::read(&path).unwrap(), b"{}\n{}\n");
        drop((appender, reader));
        let missing = dir.join("missing.jsonl");
        assert_eq!(sync_file(&missing).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(!missing.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_directory_is_never_copied_into_itself() {
        let dir = scratch("into-itself");
        fs::create_dir_all(dir.join("a/b")).unwrap();
        let err = copy(&dir.join("a"), &dir.join("a/b/c"), ALL, &CancelToken::never()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(lies_within(&dir.join("a"), &dir.join("a")).unwrap());
        assert!(!lies_within(&dir.join("ab"), &dir.join("a")).unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_merge_into_an_ancestor_cannot_overwrite_the_source() {
        let dir = crate::test_tools::Scratch::new("merge-ancestor").unwrap();
        let source = dir.join("notes");
        fs::create_dir_all(source.join("notes")).unwrap();
        fs::write(source.join("draft"), b"only copy").unwrap();
        fs::write(source.join("notes/draft"), b"nested").unwrap();
        assert!(copy(&source, &dir, ALL, &CancelToken::never()).is_err());
        assert_eq!(fs::read(source.join("draft")).unwrap(), b"only copy");
        assert_eq!(fs::read(source.join("notes/draft")).unwrap(), b"nested");
    }

    #[test]
    fn a_file_is_never_copied_onto_itself() {
        let dir = scratch("onto-itself");
        let file = dir.join("f");
        fs::write(&file, "keep me").unwrap();
        fs::hard_link(&file, dir.join("g")).unwrap();
        for to in [file.clone(), dir.join("g")] {
            let err = copy(&file, &to, ALL, &CancelToken::never()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep me");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_merge_cannot_replace_an_entry_it_just_copied() {
        let dir = scratch("merge-names");
        let (first, second) = (dir.join("first"), dir.join("second"));
        // Separate source folders let both spellings exist on any test volume.
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        fs::write(first.join("Foo.txt"), "one").unwrap();
        fs::write(second.join("foo.txt"), "two").unwrap();
        let cancel = CancelToken::never();
        for existing in [false, true] {
            let to = dir.join("pkg");
            fs::create_dir(&to).unwrap();
            let (upper, lower) = (to.join("Foo.txt"), to.join("foo.txt"));
            if existing {
                fs::write(&upper, "old").unwrap();
            }
            let mut state = CopyState::default();
            copy_checked(&first, &to, ALL, &cancel, &mut state).unwrap();
            // Give the second spelling the same identity on a case-sensitive volume too.
            if !lower.exists() {
                fs::hard_link(&upper, &lower).unwrap();
            }
            let err = copy_checked(&second, &to, ALL, &cancel, &mut state).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&lower).unwrap(), b"one");
            copy(&second, &to, ALL, &cancel).unwrap();
            assert_eq!(
                fs::read(&lower).unwrap(),
                b"two",
                "a separate merge can replace it"
            );
            fs::remove_dir_all(to).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rewriting_a_compared_block_keeps_the_claim() {
        use std::io::Write as _;
        let dir = crate::test_tools::Scratch::new("move-during-hash").unwrap();
        let claim = dir.join("entry");
        fs::write(&claim, "before").unwrap();
        let mut writer = OpenOptions::new().write(true).open(&claim).unwrap();
        let expected = move_stat(&claim, &writer.metadata().unwrap()).unwrap();
        let result = remove_verified(&claim, &expected, |file| {
            let hash = content_hash(file)?;
            writer.write_all(b"after!")?;
            writer.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))?;
            drop(writer);
            Ok(hash == content_hash(&b"before"[..])?)
        });
        assert!(result.is_err());
        assert_eq!(fs::read(claim).unwrap(), b"after!");
    }

    #[test]
    fn changing_the_published_copy_during_comparison_keeps_the_claim() {
        let dir = crate::test_tools::Scratch::new("move-copy-changed").unwrap();
        let (claim, target) = (dir.join("claim"), dir.join("target"));
        fs::write(&claim, b"original").unwrap();
        let expected = super::super::local::entry_stat(&claim).unwrap();
        for replace in [false, true] {
            fs::copy(&claim, &target).unwrap();
            let published = super::super::local::entry_stat(&target).unwrap();
            let result = remove_verified(&claim, &expected, |file| {
                file_matches(&target, &published, |copy| {
                    assert!(same_contents(file, copy)?);
                    if replace {
                        fs::rename(&target, dir.join("aside"))?;
                    }
                    fs::write(&target, b"later")?;
                    Ok(true)
                })
            });
            assert!(result.is_err());
            assert_eq!(fs::read(&claim).unwrap(), b"original");
            assert_eq!(fs::read(&target).unwrap(), b"later");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_substituted_for_the_published_copy_cannot_pass_the_final_check() {
        let dir = crate::test_tools::Scratch::new("move-copy-link").unwrap();
        let (claim, target) = (dir.join("claim"), dir.join("target"));
        fs::write(&claim, b"original").unwrap();
        fs::copy(&claim, &target).unwrap();
        let entries = [(claim.clone(), super::super::local::entry_stat(&claim).unwrap())];
        verify_claim(&claim, &claim, &target, &entries).unwrap();
        fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink(&claim, &target).unwrap();
        assert!(remove_claim(&claim, &claim, &target, &entries).is_err());
        assert_eq!(fs::read(&claim).unwrap(), b"original");
    }

    #[test]
    fn a_truncated_destination_stops_a_move_before_the_first_unlink() {
        let dir = crate::test_tools::Scratch::new("move-copy-short").unwrap();
        let (claim, target) = (dir.join("claim"), dir.join("target"));
        for root in [&claim, &target] {
            fs::create_dir(root).unwrap();
            fs::write(root.join("a"), b"first").unwrap();
            fs::write(root.join("b"), b"second").unwrap();
        }
        let entries = [claim.clone(), claim.join("a"), claim.join("b")].map(|path| {
            let stat = super::super::local::entry_stat(&path).unwrap();
            (path, stat)
        });
        fs::write(target.join("a"), b"").unwrap();
        assert!(verify_and_remove(&claim, &claim, &target, &entries).is_err());
        assert_eq!(fs::read(claim.join("a")).unwrap(), b"first");
        assert_eq!(fs::read(claim.join("b")).unwrap(), b"second");
    }

    #[test]
    fn a_cross_volume_move_succeeds_even_if_the_claim_directory_cannot_be_removed() {
        let dir = scratch("move-cleanup");
        let (source, target) = (dir.join("source"), dir.join("target"));
        fs::write(&source, b"first").unwrap();
        fs::copy(&source, &target).unwrap();
        let entries = [(
            source.clone(),
            move_stat(&source, &fs::metadata(&source).unwrap()).unwrap(),
        )];
        let private = private_dir(&dir, "move").unwrap();
        fs::write(private.join("extra"), b"keep").unwrap();
        finish_move(&source, &target, &entries, &private).unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read(&target).unwrap(), b"first");
        assert_eq!(fs::read(private.join("extra")).unwrap(), b"keep");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_cross_volume_move_keeps_a_changed_source_and_the_published_copy() {
        let dir = scratch("move-changed");
        let (source, target) = (dir.join("source"), dir.join("target"));
        for replace in [true, false] {
            fs::write(&source, b"first").unwrap();
            let original_time = fs::metadata(&source).unwrap().modified().unwrap();
            let result = publish_across(&source, &target, |entry, dest| {
                rename_new(entry, dest)?;
                if replace {
                    fs::rename(&source, dir.join("old"))?;
                    fs::write(&source, b"first")?;
                } else {
                    fs::write(&source, b"later")?;
                }
                set_file_time(&source, original_time)
            });
            assert!(result.is_err());
            assert_eq!(
                fs::read(&source).unwrap(),
                if replace { b"first" } else { b"later" }
            );
            assert_eq!(fs::read(&target).unwrap(), b"first");
            fs::remove_file(&target).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_cross_volume_move_keeps_the_whole_tree_when_a_child_arrives() {
        let dir = scratch("move-child");
        let (source, target) = (dir.join("source"), dir.join("target"));
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::write(source.join("a"), b"a").unwrap();
        fs::create_dir(&target).unwrap();
        let result = publish_across(&source, &target, |entry, dest| {
            fs::write(source.join("sub/new"), b"b")?;
            install_with_backup(entry, dest, &dir)
        });
        assert!(result.is_err());
        assert_eq!(fs::read(source.join("sub/new")).unwrap(), b"b");
        assert_eq!(fs::read(source.join("a")).unwrap(), b"a");
        assert_eq!(fs::read(target.join("a")).unwrap(), b"a");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Outside the FAT image when the temporary directory is on one.
    fn beside_program(name: &str) -> PathBuf {
        let program = std::env::current_exe().unwrap();
        let dir = program
            .parent()
            .unwrap()
            .join(format!("ned-ops-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(target_os = "macos")]
    fn set_attribute(path: &Path) {
        let out = std::process::Command::new("xattr")
            .args(["-w", "ned.test", "kept"])
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    #[cfg(target_os = "macos")]
    fn attribute(path: &Path) -> Vec<u8> {
        let out = std::process::Command::new("xattr")
            .args(["-p", "ned.test"])
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out.stdout
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_cross_volume_move_keeps_folder_attributes() {
        let (dir, other) = (
            scratch("move-folder-attributes"),
            beside_program("move-folder-attributes"),
        );
        let source = dir.join("source");
        for target in [dir.join("moved"), other.join("moved")] {
            fs::create_dir_all(source.join("sub")).unwrap();
            fs::write(source.join("sub/a"), "a").unwrap();
            for path in [source.clone(), source.join("sub"), source.join("sub/a")] {
                set_attribute(&path);
            }
            move_across(&source, &target).unwrap();
            for path in [target.clone(), target.join("sub"), target.join("sub/a")] {
                assert_eq!(attribute(&path), b"kept\n", "{}", path.display());
            }
            assert_eq!(fs::read(target.join("sub/a")).unwrap(), b"a");
            assert!(!source.exists());
        }
        assert_eq!(entries(&dir), 1);
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(other).unwrap();
    }

    #[test]
    fn a_cross_volume_move_takes_ordinary_dot_underscore_entries() {
        let (dir, other) = (
            scratch("move-dot-underscore"),
            beside_program("move-dot-underscore"),
        );
        let source = dir.join("source");
        fs::create_dir_all(source.join("folder")).unwrap();
        fs::write(source.join("folder/y"), "y").unwrap();
        // On FAT and exFAT macOS already made a `._folder` file for the folder's own attributes.
        let _ = fs::remove_file(source.join("._folder"));
        fs::create_dir(source.join("._folder")).unwrap();
        fs::write(source.join("._folder/kept"), "kept").unwrap();
        let target = other.join("folders");
        move_across(&source, &target).unwrap();
        assert_eq!(fs::read(target.join("folder/y")).unwrap(), b"y");
        assert_eq!(fs::read(target.join("._folder/kept")).unwrap(), b"kept");
        assert!(!source.exists());

        // macOS reads `._` files as attributes, so unrelated bytes there can prevent a copy.
        fs::create_dir(&source).unwrap();
        fs::write(source.join("x"), "x").unwrap();
        fs::write(source.join("._x"), "not attributes").unwrap();
        let target = other.join("files");
        let files = [("x", "x"), ("._x", "not attributes")];
        match move_across(&source, &target) {
            Ok(()) => {
                for (name, data) in files {
                    assert_eq!(fs::read(target.join(name)).unwrap(), data.as_bytes(), "{name}");
                }
                assert!(!source.exists());
            }
            Err(err) => {
                for (name, data) in files {
                    assert_eq!(
                        fs::read(source.join(name)).unwrap(),
                        data.as_bytes(),
                        "{name}: {err}"
                    );
                }
                assert!(!target.exists(), "{err}");
            }
        }
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(other).unwrap();
    }

    /// Windows refuses to claim a folder while a file in it is open.
    #[cfg(unix)]
    #[test]
    fn a_write_after_the_check_keeps_the_file() {
        use std::io::Write as _;
        let dir = scratch("move-late-write");
        let (source, target) = (dir.join("source"), dir.join("target"));
        fs::create_dir(&source).unwrap();
        for name in ["a", "b"] {
            fs::write(source.join(name), name).unwrap();
        }
        let mut entries = Vec::new();
        let mut state = CopyState {
            moved: Some(&mut entries),
            ..CopyState::default()
        };
        let options = CopyOpts {
            overwrite: false,
            recursive: true,
            preserve: true,
        };
        staged_copy(
            &source,
            &target,
            options,
            &CancelToken::never(),
            &mut state,
            rename_new,
        )
        .unwrap();
        let mut writer = OpenOptions::new().write(true).open(source.join("a")).unwrap();
        let time = fs::metadata(source.join("a")).unwrap().modified().unwrap();
        let private = private_dir(&dir, "move").unwrap();
        let claim = private.join("entry");
        fs::rename(&source, &claim).unwrap();
        verify_claim(&source, &claim, &target, &entries).unwrap();
        writer.write_all(b"A").unwrap();
        drop(writer);
        set_file_time(&claim.join("a"), time).unwrap();
        assert!(remove_claim(&source, &claim, &target, &entries).is_err());
        assert_eq!(fs::read(claim.join("a")).unwrap(), b"A");
        assert_eq!(fs::read(target.join("a")).unwrap(), b"a");
        assert_eq!(fs::read(target.join("b")).unwrap(), b"b");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_folder_put_in_place_after_the_check_stays() {
        let dir = scratch("move-late-folder");
        let (source, target) = (dir.join("source"), dir.join("target"));
        for replace_folder in [false, true] {
            fs::create_dir_all(source.join("sub")).unwrap();
            fs::write(source.join("file"), b"data").unwrap();
            let mut entries = Vec::new();
            let mut state = CopyState {
                moved: Some(&mut entries),
                ..CopyState::default()
            };
            let options = CopyOpts {
                overwrite: false,
                recursive: true,
                preserve: true,
            };
            staged_copy(
                &source,
                &target,
                options,
                &CancelToken::never(),
                &mut state,
                rename_new,
            )
            .unwrap();
            let private = private_dir(&dir, "move").unwrap();
            let claim = private.join("entry");
            fs::rename(&source, &claim).unwrap();
            verify_claim(&source, &claim, &target, &entries).unwrap();
            let replaced = claim.join(if replace_folder { "sub" } else { "file" });
            fs::create_dir(claim.join("new")).unwrap();
            remove_checked(&replaced, RemoveOpts::default()).unwrap();
            fs::rename(claim.join("new"), &replaced).unwrap();
            assert!(remove_claim(&source, &claim, &target, &entries).is_err());
            assert!(replaced.is_dir());
            fs::remove_dir_all(&private).unwrap();
            fs::remove_dir_all(&target).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_tree_of_locked_clones_needs_only_a_few_descriptors() {
        use std::os::macos::fs::MetadataExt;
        const CHILD: &str = "NED_LOCKED_TREE_TEST";
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = Path::new(&dir);
            copy(
                &dir.join("source"),
                &dir.join("copy"),
                CopyOpts {
                    recursive: true,
                    preserve: true,
                    overwrite: false,
                },
                &CancelToken::never(),
            )
            .unwrap();
            return;
        }
        let dir = scratch("locked-tree");
        let source = dir.join("source");
        let target = dir.join("copy");
        fs::create_dir(&source).unwrap();
        for index in 0..96 {
            let path = source.join(index.to_string());
            fs::write(&path, b"locked").unwrap();
            set_flags(&File::open(path).unwrap(), libc::UF_IMMUTABLE).unwrap();
        }
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", r#"ulimit -n 48 && exec "$1" --exact fs::ops::tests::a_tree_of_locked_clones_needs_only_a_few_descriptors"#, "sh"])
            .arg(std::env::current_exe().unwrap())
            .env(CHILD, &dir)
            .status().unwrap();
        let mut locked = 0;
        for tree in [&source, &target] {
            for entry in fs::read_dir(tree).into_iter().flatten() {
                let file = File::open(entry.unwrap().path()).unwrap();
                if file.metadata().unwrap().st_flags() & LOCKS != 0 {
                    locked += 1;
                    set_flags(&file, 0).unwrap();
                }
            }
        }
        fs::remove_dir_all(&dir).unwrap();
        assert!(status.success());
        assert_eq!(locked, 192);
    }

    #[cfg(windows)]
    #[test]
    fn a_staged_relative_directory_link_keeps_its_type_on_copy_and_move() {
        use std::os::windows::fs::{FileTypeExt, symlink_dir};
        let dir = scratch("relative-directory");
        let source = dir.join("source");
        fs::create_dir(&source).unwrap();
        fs::create_dir(dir.join("shared")).unwrap();
        fs::write(dir.join("shared/data"), "shared").unwrap();
        if let Err(err) = symlink_dir(r"..\shared", source.join("link")) {
            assert_eq!(err.raw_os_error(), Some(1314), "{err}");
            fs::remove_dir_all(dir).unwrap();
            return;
        }
        let copied = dir.join("copied");
        let moved = dir.join("moved");
        copy(
            &source,
            &copied,
            CopyOpts {
                recursive: true,
                ..CopyOpts::default()
            },
            &CancelToken::never(),
        )
        .unwrap();
        move_across(&source, &moved).unwrap();
        for tree in [copied, moved] {
            let link = tree.join("link");
            assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink_dir());
            assert_eq!(fs::read(link.join("data")).unwrap(), b"shared");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_move_across_file_systems_keeps_the_source_if_the_destination_folder_cannot_sync() {
        let dir = scratch("move-sync");
        let source = dir.join("source");
        let folder = dir.join("drop");
        let target = folder.join("target");
        fs::write(&source, "text").unwrap();
        fs::create_dir(&folder).unwrap();
        set_permissions(&folder, 0o300).unwrap();
        if fs::File::open(&folder).is_err() {
            move_across(&source, &target).unwrap_err();
            assert_eq!(fs::read(&source).unwrap(), b"text");
            assert_eq!(fs::read(&target).unwrap(), b"text");
        }
        set_permissions(&folder, 0o700).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn deletion_can_remove_an_unreadable_empty_child_but_reports_a_blocked_subtree() {
        let dir = scratch("delete-unreadable");
        let tree = dir.join("tree");
        let child = tree.join("nested/sub");
        fs::create_dir_all(&child).unwrap();
        set_permissions(&child, 0).unwrap();
        let cancel = CancelToken::never();
        remove_entry(&tree, &entry_id(&tree).unwrap(), &cancel).unwrap();
        assert!(!tree.exists());

        fs::create_dir_all(&child).unwrap();
        let file = child.join("keep");
        fs::write(&file, "keep").unwrap();
        set_permissions(&child, 0).unwrap();
        // Root and some test filesystems can still read a mode-000 directory.
        if File::open(&child).is_err() {
            let err = remove_entry(&tree, &entry_id(&tree).unwrap(), &cancel).unwrap_err();
            set_permissions(&child, 0o700).unwrap();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            assert!(err.to_string().contains("nested/sub"), "{err}");
            assert_eq!(fs::read(file).unwrap(), b"keep");
        } else {
            set_permissions(&child, 0o700).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_cancellable_delete_removes_links_without_visiting_their_targets() {
        let dir = scratch("delete-links");
        let tree = dir.join("tree");
        fs::create_dir_all(tree.join("nested")).unwrap();
        fs::write(dir.join("keep"), "keep").unwrap();
        std::os::unix::fs::symlink(&dir, tree.join("nested/outside")).unwrap();
        let cancel = CancelToken::detached();
        cancel.cancel();
        let entry = entry_id(&tree).unwrap();
        assert_eq!(
            remove_entry(&tree, &entry, &cancel).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert!(tree.join("nested/outside").is_symlink());
        remove_entry(&tree, &entry, &CancelToken::never()).unwrap();
        assert!(!tree.exists());
        assert!(dir.join("keep").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_entry_made_again_at_its_name_is_not_removed() {
        use super::super::local::{CreationId, path_creation_id};
        let dir = scratch("made-again");
        let place = dir.join("place");
        let never = CancelToken::never();
        for kind in [FileKind::Dir, FileKind::File] {
            let make = |text: &str| {
                if kind == FileKind::Dir {
                    fs::create_dir(&place).unwrap();
                    fs::write(place.join("inside"), text).unwrap();
                } else {
                    fs::write(&place, text).unwrap();
                }
            };
            make("old");
            let seen = entry_id(&place).unwrap();
            remove_entry(&place, &seen, &never).unwrap();
            // Apart by more than a coarse creation clock's step.
            std::thread::sleep(std::time::Duration::from_millis(20));
            make("valuable");
            let now = path_creation_id(&place).unwrap().unwrap();
            let changed = super::super::local::status_changed(&fs::symlink_metadata(&place).unwrap());
            assert_eq!(entry_id(&place).unwrap(), EntryId::local(kind, now, changed));
            let earlier = now.created.map(|at| at - std::time::Duration::from_secs(60));
            let reused = EntryId::local(
                kind,
                CreationId {
                    created: earlier,
                    ..now
                },
                changed,
            );
            // Windows gives a file made again within seconds the old time, on FAT also the number.
            let mut others = vec![];
            others.extend((seen != entry_id(&place).unwrap()).then_some(&seen));
            others.extend(earlier.map(|_| &reused));
            assert!(
                !others.is_empty() || cfg!(windows),
                "{kind:?}: nothing tells them apart here"
            );
            for other in others {
                let mut refused = vec![remove_entry(&place, other, &never)];
                if kind == FileKind::Dir {
                    refused.push(remove_tree(&place, Some(other), &never));
                }
                for refused in refused {
                    assert_eq!(refused.unwrap_err().to_string(), crate::fs::REPLACED, "{kind:?}");
                }
            }
            let kept = if kind == FileKind::Dir {
                place.join("inside")
            } else {
                place.clone()
            };
            assert_eq!(fs::read_to_string(kept).unwrap(), "valuable");
            remove_entry(&place, &entry_id(&place).unwrap(), &never).unwrap();
            assert!(!place.exists());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_copy_over_a_file_never_writes_into_it() {
        use crate::test_tools::symlink_or_skip;

        let dir = scratch("copy-over-file");
        for folder in ["src/tree", "out/tree"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        let (old, other_name) = (dir.join("out/tree/x"), dir.join("other name"));
        fs::write(dir.join("src/tree/x"), "new").unwrap();
        fs::write(&other_name, "old").unwrap();
        let cancel = CancelToken::detached();
        cancel.cancel();
        for (from, to) in [("src/tree", "out/tree"), ("src/tree/x", "out/tree/x")] {
            let (from, to) = (dir.join(from), dir.join(to));
            fs::hard_link(&other_name, &old).unwrap();
            copy(&from, &to, ALL, &cancel).unwrap_err();
            assert_eq!(fs::read_to_string(&old).unwrap(), "old");
            copy(&from, &to, ALL, &CancelToken::never()).unwrap();
            assert_eq!(fs::read_to_string(&old).unwrap(), "new");
            assert_eq!(fs::read_to_string(&other_name).unwrap(), "old");
            assert_eq!(entries(&dir.join("out/tree")), 1, "nothing is left beside it");
            fs::remove_file(&old).unwrap();
        }
        if symlink_or_skip(&other_name, &old) {
            let missing = dir.join("missing");
            assert!(symlink_or_skip(&missing, dir.join("out/tree/y")));
            fs::write(dir.join("src/tree/y"), "new").unwrap();
            copy(
                &dir.join("src/tree"),
                &dir.join("out/tree"),
                ALL,
                &CancelToken::never(),
            )
            .unwrap();
            assert_eq!(fs::read_to_string(&other_name).unwrap(), "old");
            assert!(!missing.exists());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unfinished_copy_is_removed_only_where_nobody_else_writes() {
        let dir = scratch("unfinished");
        let (to, aside) = (dir.join("to"), dir.join("aside"));
        let swap = || {
            fs::rename(&to, &aside)?;
            fs::write(&to, "theirs")
        };
        let theirs = || fs::read_to_string(&to).unwrap() == "theirs";

        let made = File::create_new(&to).unwrap();
        let failing = |_: &Path, _: &Path| {
            swap()?;
            Err(io::ErrorKind::StorageFull.into())
        };
        remove_unfinished(&to, made.try_clone().unwrap(), failing).unwrap_err();
        assert!(theirs());
        assert_eq!(entries(&dir), 2, "no folder is left");

        fs::rename(&aside, &to).unwrap();
        remove_unfinished(&to, made.try_clone().unwrap(), |from, claimed| {
            swap()?;
            fs::rename(from, claimed)
        })
        .unwrap();
        assert!(theirs());
        assert_eq!(entries(&dir), 2);

        fs::rename(&aside, &to).unwrap();
        let mut kept = PathBuf::new();
        let err = remove_unfinished(&to, made.try_clone().unwrap(), |from, claimed| {
            swap()?;
            fs::rename(from, claimed)?;
            kept = claimed.to_owned();
            fs::write(from, "third")
        })
        .unwrap_err();
        let folder = kept.parent().unwrap().display().to_string();
        assert!(err.to_string().starts_with(&folder), "{err}");
        assert_eq!(fs::read_to_string(&kept).unwrap(), "theirs");
        assert_eq!(fs::read_to_string(&to).unwrap(), "third");

        fs::rename(&aside, &to).unwrap();
        remove_unfinished(&to, made.try_clone().unwrap(), |from, to| fs::rename(from, to)).unwrap();
        assert!(!to.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_put_at_the_name_during_a_copy_stays() {
        use std::io::Write as _;
        for stop in [true, false] {
            let dir = scratch("copy-meanwhile");
            // Hold the copy at its first read until the test replaces the destination.
            let (pipe, like, to) = (dir.join("pipe"), dir.join("like"), dir.join("to"));
            let made = std::process::Command::new("mkfifo").arg(&pipe).status().unwrap();
            assert!(made.success());
            fs::write(&like, "").unwrap();
            set_file_time(&like, std::time::SystemTime::UNIX_EPOCH).unwrap();
            let cancel = CancelToken::detached();
            let copying = std::thread::spawn({
                let (pipe, to, cancel) = (pipe.clone(), to.clone(), cancel.clone());
                let meta = fs::metadata(&like).unwrap();
                let options = CopyOpts {
                    preserve: true,
                    ..CopyOpts::default()
                };
                move || copy_contents(&pipe, &to, &meta, options, &cancel)
            });
            let mut source = OpenOptions::new().write(true).open(&pipe).unwrap();
            let started = std::time::Instant::now();
            while !to.exists() && started.elapsed() < std::time::Duration::from_secs(20) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert!(to.exists(), "the copy has begun");
            fs::write(dir.join("theirs"), "whole").unwrap();
            let written = fs::metadata(dir.join("theirs")).unwrap().modified().unwrap();
            fs::rename(dir.join("theirs"), &to).unwrap();
            if stop {
                cancel.cancel();
            }
            // Cancellation is checked after a full chunk.
            source.write_all(&vec![b'x'; 1 << 20]).unwrap();
            drop(source);
            let copied = copying.join().unwrap().map_err(|err| err.kind());
            assert_eq!(
                copied,
                Err(if stop {
                    io::ErrorKind::Interrupted
                } else {
                    io::ErrorKind::Other
                })
            );
            assert_eq!(fs::read_to_string(&to).unwrap(), "whole");
            assert_eq!(fs::metadata(&to).unwrap().modified().unwrap(), written);
            assert_eq!(entries(&dir), 3, "nothing is left beside it");
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn a_cancelled_move_across_file_systems_keeps_the_source() {
        let dir = scratch("move-cancel");
        fs::create_dir_all(dir.join("tree/sub")).unwrap();
        fs::write(dir.join("tree/sub/file"), "text").unwrap();
        fs::create_dir_all(dir.join("empty")).unwrap();
        for (to, before) in [("new", 2), ("empty", 2)] {
            let cancel = CancelToken::detached();
            cancel.cancel();
            let err = super::move_across(&dir.join("tree"), &dir.join(to), &cancel).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Interrupted);
            assert_eq!(fs::read_to_string(dir.join("tree/sub/file")).unwrap(), "text");
            assert_eq!(entries(&dir), before, "no unfinished copy is left");
        }
        let cancel = CancelToken::detached();
        let copied = super::publish_across(&dir.join("tree"), &dir.join("new"), &cancel, |staged, to| {
            cancel.cancel();
            rename_new(staged, to)
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            copied.moved_identity(),
            entry_id(&dir.join("new")).unwrap().moved_identity()
        );
        assert!(!dir.join("tree").exists());
        assert_eq!(fs::read_to_string(dir.join("new/sub/file")).unwrap(), "text");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The pipe forces a copy failure.
    #[cfg(unix)]
    #[test]
    fn a_copied_folder_is_private_until_it_is_whole() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("copy-private");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let source = dir.join("private");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::write(source.join("sub/letter"), "text").unwrap();
        let pipe = source.join("sub/pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status().unwrap();
        assert!(made.success());
        fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
        // `ALL` overwrites, so that no platform goes through a private stage.
        let target = dir.join("copy");
        copy(&source, &target, ALL, &CancelToken::never()).unwrap_err();
        assert_eq!(mode(&target), 0o700, "a stopped copy");
        assert_eq!(mode(&target.join("sub")), 0o700, "a folder it stopped in");
        fs::remove_file(&pipe).unwrap();
        fs::remove_dir_all(&target).unwrap();
        fs::set_permissions(source.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
        copy(&source, &target, ALL, &CancelToken::never()).unwrap();
        assert_eq!(mode(&target), 0o700);
        assert_eq!(
            mode(&target.join("sub")),
            0o755,
            "a whole copy has the folder's own mode"
        );
        fs::set_permissions(target.join("sub"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
        copy(&source, &target, ALL, &CancelToken::never()).unwrap();
        assert_eq!(mode(&target), 0o700, "a merge keeps the existing root private");
        assert_eq!(mode(&target.join("sub")), 0o700, "and its existing children");
        fs::remove_dir_all(&dir).unwrap();
    }
}
