// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! A save's file system calls on Unix. Every step after the walk is relative to the open directory the name
//! led to, so renaming that directory or replacing one above it cannot redirect the write.

#![allow(
    unsafe_code,
    reason = "std has no calls relative to an open directory: openat, fstatat, statx, readlinkat, mkdirat, renameat"
)]

use std::ffi::{CStr, CString, OsStr};
use std::fs::{File, Permissions};
use std::io::{self, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::super::atomic::{self, MAX_LINK_HOPS};
use super::super::local::{file_id, written_stat};
use super::super::ops::{done, no_exclusive_rename, rename_or_link_at};
use super::super::vfs::{ChangedOnDisk, FileId, FileKind, Revision, Stat};
use super::attributes::{self, Kept};
use super::{Found, Open, Strategy};
use crate::dirs;

/// The user whose links a save may follow in a shared directory.
#[derive(Clone, Copy, Debug)]
pub(super) struct Saver {
    uid: libc::uid_t,
}

impl Saver {
    pub(super) fn current() -> Self {
        // SAFETY: geteuid(2) has no preconditions and cannot fail.
        Self::user(unsafe { libc::geteuid() })
    }

    pub(super) fn user(uid: libc::uid_t) -> Self {
        Self { uid }
    }
}

pub(super) struct Place {
    dir: OwnedFd,
    leaf: CString,
    pub(super) found: Option<Found>,
    name: PathBuf,
}

fn c_name(name: &[u8]) -> io::Result<CString> {
    Ok(CString::new(name)?)
}

fn open_at(dir: RawFd, name: &CStr, flags: libc::c_int, mode: u32) -> io::Result<OwnedFd> {
    loop {
        // SAFETY: `dir` is an open directory or `AT_FDCWD`, and `name` is NUL-terminated.
        let fd = unsafe { libc::openat(dir, name.as_ptr(), flags | libc::O_CLOEXEC, mode as libc::c_uint) };
        if fd >= 0 {
            // SAFETY: openat returned a new descriptor that nothing else owns.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn stat_at(dir: &OwnedFd, name: &CStr) -> io::Result<libc::stat> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `dir` is open, `name` is NUL-terminated and `stat` is writable.
    done(unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    // SAFETY: fstatat succeeded, so it filled `stat`.
    Ok(unsafe { stat.assume_init() })
}

fn stat_fd(fd: &OwnedFd) -> io::Result<libc::stat> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `fd` is open and `stat` is writable.
    done(unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) })?;
    // SAFETY: fstat succeeded, so it filled `stat`.
    Ok(unsafe { stat.assume_init() })
}

fn file_type(stat: &libc::stat) -> libc::mode_t {
    stat.st_mode & libc::S_IFMT
}

fn timestamp(secs: impl TryInto<u64>, nanos: impl TryInto<u32>) -> Option<SystemTime> {
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs.try_into().ok()?, nanos.try_into().ok()?))
}

/// The widths of these fields differ between the systems. They widen as std's metadata does.
#[allow(
    clippy::unnecessary_cast,
    clippy::useless_conversion,
    reason = "the fields have these types on some systems only"
)]
fn found(stat: &libc::stat) -> Found {
    // As `stat_of` reads them.
    let mtime = timestamp(stat.st_mtime, stat.st_mtime_nsec).filter(|at| *at > SystemTime::UNIX_EPOCH);
    Found {
        revision: Revision {
            id: Some(FileId {
                dev: stat.st_dev as u64,
                ino: stat.st_ino as u64,
            }),
            links: stat.st_nlink as u64,
            len: stat.st_size as u64,
            mtime,
        },
        kind: match file_type(stat) {
            libc::S_IFREG => FileKind::File,
            libc::S_IFDIR => FileKind::Dir,
            libc::S_IFLNK => FileKind::Symlink,
            _ => FileKind::Other,
        },
        mode: u32::from(stat.st_mode) & 0o7777,
    }
}

fn read_link_at(dir: &OwnedFd, name: &CStr) -> io::Result<Vec<u8>> {
    let mut text = vec![0u8; 256];
    loop {
        // SAFETY: `dir` is open, `name` is NUL-terminated and `text` is writable for its whole length.
        let len = unsafe {
            libc::readlinkat(
                dir.as_raw_fd(),
                name.as_ptr(),
                text.as_mut_ptr().cast(),
                text.len(),
            )
        };
        let len = usize::try_from(len).map_err(|_| io::Error::last_os_error())?;
        if len < text.len() {
            text.truncate(len);
            return Ok(text);
        }
        text.resize(text.len() * 2, 0);
    }
}

/// Fall back to lookup-only access for directories we can enter but cannot list.
fn open_dir(dir: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW;
    let opened = open_at(dir, name, libc::O_RDONLY | flags, 0);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if opened
        .as_ref()
        .is_err_and(|err| err.kind() == io::ErrorKind::PermissionDenied)
    {
        #[cfg(target_os = "linux")]
        const SEARCH: libc::c_int = libc::O_PATH;
        #[cfg(target_os = "macos")]
        const SEARCH: libc::c_int = libc::O_EXEC;
        return open_at(dir, name, SEARCH | flags, 0);
    }
    opened
}

fn not_found() -> io::Error {
    io::Error::from_raw_os_error(libc::ENOENT)
}

struct Walk<'a> {
    saver: &'a Saver,
    name: &'a Path,
    hops: usize,
    create: bool,
    no_follow: bool,
}

enum Child {
    Dir(OwnedFd),
    Link,
    Missing,
}

fn components(path: &[u8]) -> Vec<&[u8]> {
    path.split(|&b| b == b'/')
        .filter(|part| !part.is_empty())
        .collect()
}

fn is_dots(part: &[u8]) -> bool {
    part == b"." || part == b".."
}

impl Walk<'_> {
    fn start(&self, dir: Option<&OwnedFd>, path: &[u8]) -> io::Result<OwnedFd> {
        if path.starts_with(b"/") {
            return open_dir(libc::AT_FDCWD, c"/");
        }
        match dir {
            Some(dir) => open_dir(dir.as_raw_fd(), c"."),
            None => open_dir(libc::AT_FDCWD, c"."),
        }
    }

    fn child(&self, dir: &OwnedFd, name: &CStr) -> io::Result<Child> {
        match open_dir(dir.as_raw_fd(), name) {
            Ok(dir) => Ok(Child::Dir(dir)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Child::Missing),
            // The systems disagree on the error for a link that must not be followed.
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(libc::ELOOP | libc::ENOTDIR | libc::EMLINK)
                ) =>
            {
                match stat_at(dir, name) {
                    Ok(stat) if file_type(&stat) == libc::S_IFLNK => Ok(Child::Link),
                    _ => Err(io::Error::from_raw_os_error(libc::ENOTDIR)),
                }
            }
            Err(err) => Err(err),
        }
    }

    /// In shared directories an untrusted symlink can redirect the save to another file
    /// owned by the saver. Enforce ownership checks even without Linux `protected_symlinks`.
    fn follow(&mut self, dir: &OwnedFd, name: &CStr) -> io::Result<Vec<u8>> {
        self.hops += 1;
        if self.hops > MAX_LINK_HOPS {
            return Err(atomic::too_many_links(self.name));
        }
        let link = stat_at(dir, name)?;
        let holder = stat_fd(dir)?;
        let shared = libc::S_ISVTX | libc::S_IWOTH;
        if holder.st_mode & shared == shared && ![self.saver.uid, 0, holder.st_uid].contains(&link.st_uid) {
            return Err(io::Error::other(format!(
                "Not following {}: a link another user owns in a shared directory",
                OsStr::from_bytes(name.to_bytes()).to_string_lossy()
            )));
        }
        let text = read_link_at(dir, name)?;
        let now = stat_at(dir, name)?;
        // The owner was checked for the link whose text was read.
        if (now.st_ino, now.st_ctime, now.st_ctime_nsec) != (link.st_ino, link.st_ctime, link.st_ctime_nsec) {
            return Err(ChangedOnDisk.into());
        }
        if text.is_empty() {
            return Err(not_found());
        }
        Ok(text)
    }

    /// Leave dangling directory links dangling, even when creating parents.
    fn directory(&mut self, dir: &OwnedFd, path: &[u8]) -> io::Result<OwnedFd> {
        let mut at = self.start(Some(dir), path)?;
        for part in components(path) {
            let name = c_name(part)?;
            at = match self.child(&at, &name)? {
                Child::Dir(dir) => dir,
                Child::Link => {
                    let text = self.follow(&at, &name)?;
                    self.directory(&at, &text)?
                }
                Child::Missing => return Err(not_found()),
            };
        }
        Ok(at)
    }

    fn place(&mut self, dir: Option<&OwnedFd>, path: &[u8]) -> io::Result<Place> {
        let parts = components(path);
        let mut at = self.start(dir, path)?;
        let Some((last, parents)) = parts.split_last() else {
            return Err(is_a_directory());
        };
        // `name/` and `name/..` name directories, whatever is there.
        let names_a_directory = is_dots(last) || path.ends_with(b"/");
        for (i, part) in parents.iter().enumerate() {
            let name = c_name(part)?;
            at = match self.child(&at, &name)? {
                Child::Dir(dir) => dir,
                Child::Link => {
                    let text = self.follow(&at, &name)?;
                    self.directory(&at, &text)?
                }
                Child::Missing => {
                    // `missing/..` must fail even when creating parents.
                    let rest = parents.get(i..).unwrap_or_default();
                    if !self.create || names_a_directory || rest.iter().any(|part| is_dots(part)) {
                        return Err(not_found());
                    }
                    if dirs::test_guard_armed()
                        && let Some(mut path) = path_of_fd(at.as_raw_fd())
                    {
                        path.extend(rest.iter().chain([last]).map(|part| OsStr::from_bytes(part)));
                        dirs::check_access(&path)?;
                    }
                    make_dir(&at, &name)?
                }
            };
        }
        let leaf = c_name(last)?;
        if names_a_directory {
            return Err(match self.child(&at, &leaf)? {
                Child::Missing => not_found(),
                Child::Dir(_) | Child::Link => is_a_directory(),
            });
        }
        let found = match stat_at(&at, &leaf) {
            Ok(stat) if file_type(&stat) == libc::S_IFLNK => {
                if self.no_follow {
                    return Err(ChangedOnDisk.into());
                }
                let text = self.follow(&at, &leaf)?;
                return self.place(Some(&at), &text);
            }
            Ok(stat) => Some(found(&stat)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        Ok(Place {
            dir: at,
            leaf,
            found,
            name: self.name.to_owned(),
        })
    }
}

/// Accept a directory created concurrently, but never follow a link put there instead.
fn make_dir(dir: &OwnedFd, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: `dir` is open and `name` is NUL-terminated.
    match done(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o777) }) {
        Err(err) if err.kind() != io::ErrorKind::AlreadyExists => Err(err),
        _ => open_dir(dir.as_raw_fd(), name),
    }
}

/// A server can change a name only through real directories. Keep each parent open
/// through the change and never fall back to copying or linking.
pub(in crate::fs) mod direct {
    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::fd::{AsRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Component, Path};

    use super::{c_name, done, found, make_dir, open_at, open_dir, stat_at, timestamp};
    use crate::fs::vfs::changed_meanwhile;
    use crate::fs::{FileKind, Stat, ops};

    fn directory(path: &Path, make: bool) -> io::Result<OwnedFd> {
        let mut parts = path.components();
        if parts.next() != Some(Component::RootDir) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut dir = open_dir(libc::AT_FDCWD, c"/")?;
        for part in parts {
            let Component::Normal(part) = part else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            let name = c_name(part.as_bytes())?;
            dir = match open_dir(dir.as_raw_fd(), &name) {
                Err(err) if make && err.kind() == io::ErrorKind::NotFound => make_dir(&dir, &name)?,
                result => result?,
            };
        }
        Ok(dir)
    }

    fn entry(path: &Path, make: bool) -> io::Result<(OwnedFd, CString)> {
        let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        Ok((directory(dir, make)?, c_name(name.as_bytes())?))
    }

    fn stat(dir: &OwnedFd, name: &CStr) -> io::Result<Stat> {
        let raw = stat_at(dir, name)?;
        let entry = found(&raw);
        Ok(Stat {
            kind: entry.kind,
            id: entry.revision.id,
            len: entry.revision.len,
            mtime: entry.revision.mtime,
            entry_time: timestamp(raw.st_ctime, raw.st_ctime_nsec),
            ..Stat::default()
        })
    }

    pub(in crate::fs) fn create(path: &Path, kind: FileKind) -> io::Result<()> {
        ops::checked(&[path])?;
        match kind {
            FileKind::Dir => directory(path, true).map(drop),
            FileKind::File => {
                let (dir, name) = entry(path, true)?;
                let flags = libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW;
                open_at(dir.as_raw_fd(), &name, flags, 0o666).map(drop)
            }
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }

    pub(in crate::fs) fn rename(from: &Path, to: &Path, known: &Stat) -> io::Result<()> {
        ops::checked(&[from, to])?;
        let (src, from) = entry(from, false)?;
        let (dst, to) = entry(to, true)?;
        if !stat(&src, &from)?.moves_as(known) {
            return Err(changed_meanwhile());
        }
        match ops::rename_at(src.as_raw_fd(), &from, dst.as_raw_fd(), &to) {
            Err(err) if ops::no_exclusive_rename(&err) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the file system cannot rename without replacing",
            )),
            result => result,
        }
    }

    pub(in crate::fs) fn remove(path: &Path, known: &Stat) -> io::Result<()> {
        ops::checked(&[path])?;
        let (dir, name) = entry(path, false)?;
        if !stat(&dir, &name)?.unchanged_in_place(known) {
            return Err(changed_meanwhile());
        }
        // SAFETY: dir is open, name is NUL-terminated and zero flags cannot remove a directory.
        done(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) })
    }
}

impl Place {
    pub(super) fn resolve(
        name: &Path,
        saver: &Saver,
        create_parents: bool,
        no_follow: bool,
    ) -> io::Result<Self> {
        let mut walk = Walk {
            saver,
            name,
            hops: 0,
            create: create_parents,
            no_follow,
        };
        walk.place(None, name.as_os_str().as_bytes())
    }

    pub(super) fn path(&self) -> Option<PathBuf> {
        Some(path_of_fd(self.dir.as_raw_fd())?.join(OsStr::from_bytes(self.leaf.to_bytes())))
    }

    pub(super) fn shown(&self) -> PathBuf {
        self.path().unwrap_or_else(|| self.name.clone())
    }

    pub(super) fn open(&self, how: Open) -> io::Result<File> {
        let access = match how {
            Open::Read => libc::O_RDONLY,
            Open::ReadWrite => libc::O_RDWR,
            Open::Write => libc::O_WRONLY,
        };
        let flags = access | libc::O_NOFOLLOW | libc::O_NOCTTY;
        let dir = self.dir.as_raw_fd();
        // Avoid blocking on a substituted pipe, but allow waiting for a lease to break.
        let opened = match open_at(dir, &self.leaf, flags | libc::O_NONBLOCK, 0) {
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => open_at(dir, &self.leaf, flags, 0),
            opened => opened,
        };
        match opened {
            Ok(fd) => {
                let file = File::from(fd);
                if !file.metadata()?.is_file() {
                    return Err(ChangedOnDisk.into());
                }
                Ok(file)
            }
            Err(err) if matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ELOOP | libc::ENXIO)) => {
                Err(ChangedOnDisk.into())
            }
            Err(err) => Err(err),
        }
    }

    pub(super) fn create(&self, mode: Option<u32>) -> io::Result<File> {
        self.create_new(&self.leaf, mode.unwrap_or(0o666))
    }

    fn create_new(&self, name: &CStr, mode: u32) -> io::Result<File> {
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
        open_at(self.dir.as_raw_fd(), name, flags, mode).map(File::from)
    }

    pub(super) fn look(&self) -> io::Result<Option<Found>> {
        let stat = super::super::if_present(stat_at(&self.dir, &self.leaf))?;
        Ok(stat.as_ref().map(found))
    }

    /// A bind mount can be on the same device as its parent. Ask the kernel only after a refusal.
    #[cfg(target_os = "linux")]
    pub(super) fn is_file_mount(&self) -> bool {
        const STATX_ATTR_MOUNT_ROOT: u64 = 0x2000;
        if !self
            .found
            .is_some_and(|file| file.kind == FileKind::File && file.revision.links == 1)
        {
            return false;
        }
        let mut stat = std::mem::MaybeUninit::<libc::statx>::zeroed();
        // SAFETY: the directory is open, the leaf is NUL-terminated and stat is writable.
        let rc = unsafe {
            libc::statx(
                self.dir.as_raw_fd(),
                self.leaf.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
                libc::STATX_BASIC_STATS,
                stat.as_mut_ptr(),
            )
        };
        // SAFETY: on success statx filled the structure.
        rc == 0 && unsafe { stat.assume_init() }.stx_attributes & STATX_ATTR_MOUNT_ROOT != 0
    }

    pub(super) fn holds(&self, id: Option<FileId>) -> bool {
        id.is_some() && matches!(self.look(), Ok(Some(now)) if now.revision.id == id)
    }

    pub(super) fn remove_if(&self, file: &File) {
        if file_id(file).is_ok_and(|id| self.holds(id)) {
            self.unlink(&self.leaf);
        }
    }

    fn unlink(&self, name: &CStr) {
        // SAFETY: the directory is open and `name` is NUL-terminated.
        let _ = unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) };
    }

    /// Keep a replacement private until it has the original file's permissions.
    pub(super) fn stage(&self, mode: Option<u32>) -> io::Result<Stage<'_>> {
        const TRIES: u32 = 16;
        let mode = if self.found.is_some() {
            0o600
        } else {
            mode.unwrap_or(0o666)
        };
        let mut tries = 0;
        loop {
            let name = atomic::temp_name(OsStr::from_bytes(self.leaf.to_bytes()));
            let name = c_name(name.as_bytes())?;
            match self.create_new(&name, mode) {
                Ok(file) => {
                    return Ok(Stage {
                        place: self,
                        name,
                        file: Some(file),
                        named: false,
                    });
                }
                // Left by a killed ned that had this process id.
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists && tries < TRIES => tries += 1,
                Err(err) => return Err(err),
            }
        }
    }

    pub(super) fn sync(&self) -> io::Result<()> {
        // The walk may have opened the directory for lookups alone.
        let dir = open_at(self.dir.as_raw_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        atomic::sync_to_disk(&File::from(dir))
    }
}

pub(super) struct Stage<'a> {
    place: &'a Place,
    name: CString,
    /// `None` once it is complete. Nothing holds it open over its rename: an SMB server may refuse to rename
    /// an open file, and on a Windows drive in WSL a handle from before the rename is dead after it.
    file: Option<File>,
    named: bool,
}

impl Stage<'_> {
    pub(super) fn take_attributes(&self, file: &File) -> io::Result<Strategy> {
        let stage = self.file.as_ref().ok_or(io::ErrorKind::InvalidInput)?;
        let theirs = Kept::of(file)?;
        attributes::copy(&theirs, stage);
        Ok(attributes::strategy(
            file.metadata()?.nlink(),
            &theirs,
            &Kept::of(stage)?,
        ))
    }

    pub(super) fn fill(&mut self, data: &[u8], mode: Option<u32>) -> io::Result<Stat> {
        let mut file = self.file.take().ok_or(io::ErrorKind::InvalidInput)?;
        fill(&mut file, data, mode)?;
        written_stat(&file, &self.place.shown())
    }

    pub(super) fn publish_new(mut self, stat: Stat) -> Result<(Option<File>, Stat), (io::Error, Self)> {
        let dir = self.place.dir.as_raw_fd();
        match rename_or_link_at(dir, &self.name, &self.place.leaf, Err) {
            Ok(()) => {
                self.named = true;
                Ok((None, stat))
            }
            Err(err) => Err((err, self)),
        }
    }

    pub(super) fn replace(mut self, stat: Stat) -> io::Result<(Option<File>, Stat)> {
        let dir = self.place.dir.as_raw_fd();
        // SAFETY: the directory is open and both names are NUL-terminated.
        done(unsafe { libc::renameat(dir, self.name.as_ptr(), dir, self.place.leaf.as_ptr()) })?;
        self.named = true;
        Ok((None, stat))
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if !self.named {
            self.place.unlink(&self.name);
        }
    }
}

/// The umask may narrow the mode and writing can clear set-id bits.
pub(super) fn fill(file: &mut File, data: &[u8], mode: Option<u32>) -> io::Result<()> {
    fill_with(file, data, mode, File::set_permissions)
}

pub(super) fn fill_with(
    file: &mut File,
    data: &[u8],
    mode: Option<u32>,
    chmod: impl FnOnce(&File, Permissions) -> io::Result<()>,
) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    file.write_all(data)?;
    // Windows drives in WSL can refuse even a chmod that changes no bits.
    if let Some(mode) = mode
        && let Err(err) = chmod(file, Permissions::from_mode(mode))
        && (err.kind() != io::ErrorKind::PermissionDenied
            || !file.metadata().is_ok_and(|meta| meta.mode() & 0o7777 == mode))
    {
        return Err(err);
    }
    atomic::sync_to_disk(file)
}

/// FAT, exFAT and SMB return `EPERM` for hard links.
pub(in crate::fs) fn cannot_publish(err: &io::Error) -> bool {
    no_exclusive_rename(err) || err.raw_os_error() == Some(libc::EPERM)
}

pub(super) fn is_a_directory() -> io::Error {
    io::Error::from_raw_os_error(libc::EISDIR)
}

pub(super) fn already_exists() -> io::Error {
    io::Error::from_raw_os_error(libc::EEXIST)
}

pub(super) fn links(file: &File) -> io::Result<u64> {
    Ok(file.metadata()?.nlink())
}

#[cfg(not(target_os = "macos"))]
pub(super) fn path_of(file: &File) -> Option<PathBuf> {
    path_of_fd(file.as_raw_fd())
}

/// Removing one hard link can leave F_GETPATH without a name even after another was renamed.
#[cfg(target_os = "macos")]
pub(super) fn path_of(file: &File) -> Option<PathBuf> {
    let id = file_id(file).ok()??;
    let names_file = |path: &PathBuf| super::super::local::path_id(path).ok().flatten() == Some(id);
    path_of_fd(file.as_raw_fd())
        .filter(names_file)
        .or_else(|| path_by_inode(file, id.ino).filter(names_file))
}

#[cfg(target_os = "macos")]
fn path_by_inode(file: &File, ino: u64) -> Option<PathBuf> {
    unsafe extern "C" {
        fn fsgetpath(buf: *mut libc::c_char, len: usize, fsid: *mut libc::fsid_t, ino: u64) -> libc::ssize_t;
    }
    let mut info = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: the file is open and `info` is a writable statfs.
    done(unsafe { libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) }).ok()?;
    // SAFETY: fstatfs filled the volume's identifier.
    let mut fsid = unsafe { info.assume_init() }.f_fsid;
    let mut path = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: `fsid` identifies the open file's volume and `path` is writable for the given length.
    if unsafe { fsgetpath(path.as_mut_ptr().cast(), path.len(), &raw mut fsid, ino) } < 0 {
        return None;
    }
    let path = CStr::from_bytes_until_nul(&path).ok()?;
    Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

pub(super) fn look_again(name: &Path, saver: &Saver) -> io::Result<Option<FileId>> {
    let place = Place::resolve(name, saver, false, false)?;
    Ok(place.found.and_then(|found| found.revision.id))
}

#[cfg(target_os = "linux")]
fn path_of_fd(fd: RawFd) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()
}

#[cfg(target_os = "macos")]
fn path_of_fd(fd: RawFd) -> Option<PathBuf> {
    let mut path = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: `fd` is open and `F_GETPATH` fills a buffer of `PATH_MAX` bytes.
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) } != 0 {
        return None;
    }
    let path = CStr::from_bytes_until_nul(&path).ok()?;
    Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn path_of_fd(_fd: RawFd) -> Option<PathBuf> {
    None
}
