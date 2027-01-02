// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Local VFS operations run on the pool's I/O threads. Dropping the future cancels queued
//! work. Long operations must check the cancellation token between entries.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use futures_util::future::BoxFuture;
use ned_base::{CancelToken, CpuPool, Prio};

use super::vfs::{
    Attributes, Bytes, Copied, CopyOpts, DirChildren, DirEntry, EntryId, FileId, FileKind, RemoveOpts,
    SaveRequest, SavedFile, SeekRead, Stat, Vfs, too_large,
};
use super::{atomic, ops};
use crate::dirs;

#[derive(Clone, Debug)]
pub struct LocalVfs {
    cpu: CpuPool,
}

impl LocalVfs {
    pub fn new(cpu: CpuPool) -> Self {
        Self { cpu }
    }

    fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> BoxFuture<'static, io::Result<T>> {
        self.run_cancellable(move |_| f())
    }

    fn run_cancellable<T: Send + 'static>(
        &self,
        f: impl FnOnce(&CancelToken) -> io::Result<T> + Send + 'static,
    ) -> BoxFuture<'static, io::Result<T>> {
        let token = CancelToken::detached();
        let on_drop = CancelOnDrop(token.clone());
        let job = self.cpu.run(Prio::Io, token, f);
        Box::pin(async move {
            let _on_drop = on_drop;
            job.await.unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "the file operation was cancelled",
                ))
            })
        })
    }
}

pub(super) struct CancelOnDrop(pub(super) CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn read_at_most(path: &Path, limit: u64) -> io::Result<Bytes> {
    match read_head(path, limit)? {
        (_, true) => Err(too_large(limit)),
        (bytes, false) => Ok(bytes),
    }
}

/// Open nonblocking before checking the handle so a swap to a FIFO cannot hang the open.
pub fn open_regular(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

/// The bool reports whether the file has more than `limit` bytes.
pub(super) fn read_head(path: &Path, limit: u64) -> io::Result<(Bytes, bool)> {
    let file = open_regular(path)?;
    let wanted = limit.saturating_add(1);
    // procfs can report size zero for a nonempty file.
    let hint = file.metadata().map_or(0, |m| m.len()).min(wanted);
    let mut bytes = Vec::with_capacity(usize::try_from(hint).unwrap_or(0));
    file.take(wanted).read_to_end(&mut bytes)?;
    let more = u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit;
    if more {
        bytes.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    }
    Ok((Bytes::from(bytes), more))
}

fn read_part(path: &Path, offset: u64, len: u64) -> io::Result<Bytes> {
    let mut file = open_regular(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(len).read_to_end(&mut bytes)?;
    Ok(Bytes::from(bytes))
}

impl Vfs for LocalVfs {
    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        let path = p.to_path_buf();
        self.run(move || {
            dirs::check_access(&path)?;
            read_at_most(&path, u64::MAX)
        })
    }

    fn read_max(&self, p: &Path, limit: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        let path = p.to_path_buf();
        self.run(move || {
            dirs::check_access(&path)?;
            read_at_most(&path, limit)
        })
    }

    fn read_head(&self, p: &Path, limit: u64) -> BoxFuture<'_, io::Result<(Bytes, bool)>> {
        let path = p.to_path_buf();
        self.run(move || {
            dirs::check_access(&path)?;
            read_head(&path, limit)
        })
    }

    fn read_at(&self, p: &Path, offset: u64, len: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        let path = p.to_path_buf();
        self.run(move || {
            dirs::check_access(&path)?;
            read_part(&path, offset, len)
        })
    }

    fn open_reader(&self, p: &Path) -> BoxFuture<'_, io::Result<Box<dyn SeekRead>>> {
        let path = p.to_path_buf();
        self.run(move || {
            dirs::check_access(&path)?;
            Ok(Box::new(open_regular(&path)?) as Box<dyn SeekRead>)
        })
    }

    fn entry_count(&self, dir: &Path, at_most: usize) -> BoxFuture<'_, io::Result<usize>> {
        let dir = dir.to_path_buf();
        self.run_cancellable(move |cancel| {
            dirs::check_access(&dir)?;
            fs::read_dir(dir)?.take(at_most).try_fold(0, |count, entry| {
                ops::check_cancel(cancel)?;
                entry.map(|_| count + 1)
            })
        })
    }

    #[cfg(unix)]
    fn stage_sparse(&self, path: &Path, mode: u32) -> BoxFuture<'_, io::Result<atomic::SparseFile>> {
        let path = path.to_owned();
        self.run(move || atomic::SparseFile::create(path, mode))
    }

    fn write_new(&self, p: &Path, data: Bytes, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.run(move || atomic::write_new(&path, &data, mode))
    }

    fn write_exclusive_buffered(&self, path: &Path, data: Bytes, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        let path = path.to_owned();
        let mode = mode & 0o777 & !crate::umask();
        self.run(move || {
            atomic::write_exclusive(&path, data.as_ref(), Some(mode), atomic::Durability::Buffered)
        })
    }

    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        let path = p.to_path_buf();
        self.run(move || {
            dirs::check_access(&path)?;
            stat_path(&path)
        })
    }

    fn lstat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        let path = p.to_owned();
        self.run(move || entry_stat(&path))
    }

    fn lstat_many_checked(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
        self.run_cancellable(move |cancel| {
            let mut stats = Vec::with_capacity(paths.len());
            for path in paths {
                ops::check_cancel(cancel)?;
                stats.push(entry_stat(&path));
            }
            Ok(stats)
        })
    }

    fn entry_ids(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<EntryId>>>> {
        self.run_cancellable(move |cancel| {
            let mut ids = Vec::with_capacity(paths.len());
            for path in paths {
                ops::check_cancel(cancel)?;
                ids.push(entry_id(&path));
            }
            Ok(ids)
        })
    }

    fn stat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<Stat>>> {
        let job = self.stat_many_checked(paths);
        Box::pin(async move {
            job.await
                .unwrap_or_default()
                .into_iter()
                .map(Result::ok)
                .collect()
        })
    }

    fn stat_many_checked(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, io::Result<Vec<io::Result<Stat>>>> {
        self.run_cancellable(move |cancel| {
            let mut stats = Vec::with_capacity(paths.len());
            for path in paths {
                ops::check_cancel(cancel)?;
                stats.push(target_stat(&path));
            }
            Ok(stats)
        })
    }

    fn lstat_many(&self, paths: Vec<PathBuf>) -> BoxFuture<'_, Vec<Option<DirEntry>>> {
        let job = self.run_cancellable(move |cancel| {
            let mut entries = Vec::with_capacity(paths.len());
            for path in paths {
                ops::check_cancel(cancel)?;
                entries.push(own_entry(&path));
            }
            Ok(entries)
        });
        Box::pin(async move { job.await.unwrap_or_default() })
    }

    fn writable(&self, p: &Path) -> BoxFuture<'_, io::Result<bool>> {
        let path = p.to_path_buf();
        self.run(move || ops::writable(&path))
    }

    fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        let path = p.to_path_buf();
        self.run(move || {
            dirs::check_access(&path)?;
            crate::path::canonical(&path)
        })
    }

    fn free_space(&self, dir: &Path) -> BoxFuture<'_, io::Result<u64>> {
        let dir = dir.to_path_buf();
        self.run(move || ops::free_space(&dir))
    }

    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        let path = p.to_path_buf();
        self.run_cancellable(move |cancel| list(&path, cancel, true))
    }

    fn list_for_completion(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        let path = p.to_path_buf();
        self.run_cancellable(move |cancel| list(&path, cancel, false))
    }

    fn dir_children(&self, dir: &Path) -> BoxFuture<'_, io::Result<DirChildren>> {
        let dir = dir.to_owned();
        self.run(move || {
            dirs::check_access(&dir)?;
            let mut entries = fs::read_dir(dir)?;
            let Some(first) = entries.next().transpose()? else {
                return Ok(DirChildren::Empty);
            };
            if entries.next().transpose()?.is_some() {
                return Ok(DirChildren::Many);
            }
            Ok(DirChildren::Only(
                first.file_name(),
                file_kind(first.file_type()?),
            ))
        })
    }

    fn save(&self, name: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        let (name, request) = (name.to_path_buf(), request.clone());
        self.run(move || atomic::save_named(&name, &data, &request))
    }

    fn move_new(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        self.run(move || ops::move_new(&from, &to))
    }

    fn publish_staged(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        self.run(move || ops::publish_staged(&from, &to))
    }

    fn remove_stage(&self, dir: &Path) -> BoxFuture<'_, io::Result<()>> {
        let dir = dir.to_owned();
        self.run(move || ops::remove_stage(&dir))
    }

    fn rename_known(&self, from: &Path, to: &Path, known: &Stat) -> BoxFuture<'_, io::Result<()>> {
        let (from, to, known) = (from.to_path_buf(), to.to_path_buf(), known.clone());
        self.run(move || ops::direct::rename(&from, &to, &known))
    }

    fn create_direct(&self, path: &Path, kind: FileKind) -> BoxFuture<'_, io::Result<()>> {
        let path = path.to_owned();
        self.run(move || ops::direct::create(&path, kind))
    }

    fn write_exclusive(&self, p: &Path, data: Bytes, mode: Option<u32>) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.run(move || atomic::save_exclusive(&path, data.as_ref(), mode.map(|m| m & 0o777)))
    }

    fn stage_file(&self, p: &Path, data: Bytes, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_owned();
        self.run(move || {
            atomic::write_temp(
                &path,
                data.as_ref(),
                Some(mode & 0o777),
                atomic::Durability::Synced,
            )
            .map(drop)
        })
    }

    fn sync_parent(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_owned();
        self.run(move || atomic::sync_parent(&path))
    }

    fn rename(&self, from: &Path, to: &Path) -> BoxFuture<'_, io::Result<()>> {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        self.run(move || ops::rename(&from, &to))
    }

    fn copy(&self, from: &Path, to: &Path, o: CopyOpts) -> BoxFuture<'_, io::Result<u64>> {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        self.run_cancellable(move |cancel| ops::copy(&from, &to, o, cancel))
    }

    fn remove(&self, p: &Path, o: RemoveOpts) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.run(move || ops::remove(&path, o))
    }

    fn create_file(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.run(move || {
            dirs::check_access(&path)?;
            std::fs::File::create_new(path).map(drop)
        })
    }

    fn remove_file(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.run(move || ops::remove_file(&path))
    }

    fn remove_known(&self, p: &Path, known: &Stat) -> BoxFuture<'_, io::Result<()>> {
        let (path, known) = (p.to_path_buf(), known.clone());
        self.run(move || ops::direct::remove(&path, &known))
    }

    fn remove_empty_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.run(move || ops::remove_empty_dir(&path))
    }

    fn copy_cancellable(
        &self,
        from: &Path,
        to: &Path,
        o: CopyOpts,
        cancel: CancelToken,
    ) -> BoxFuture<'_, io::Result<Copied>> {
        let (from, to) = (from.to_owned(), to.to_owned());
        // The pool waits on its own token so cancellation reaches the worker without detaching its caller.
        self.run(move || ops::copy(&from, &to, o, &cancel).map(Copied::complete))
    }

    fn move_cancellable(
        &self,
        from: &Path,
        to: &Path,
        overwrite: bool,
        cancel: CancelToken,
    ) -> BoxFuture<'_, io::Result<Option<EntryId>>> {
        let (from, to) = (from.to_owned(), to.to_owned());
        self.run(move || ops::move_entry(&from, &to, overwrite, &cancel))
    }

    fn remove_entry(&self, p: &Path, entry: &EntryId, cancel: CancelToken) -> BoxFuture<'_, io::Result<()>> {
        let (path, entry) = (p.to_owned(), entry.clone());
        self.run(move || ops::remove_entry(&path, &entry, &cancel))
    }

    fn create_dir_all(&self, p: &Path) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.run(move || ops::create_dir_all(&path))
    }

    fn set_permissions(&self, p: &Path, mode: u32) -> BoxFuture<'_, io::Result<()>> {
        let path = p.to_path_buf();
        self.run(move || ops::set_permissions(&path, mode))
    }

    fn attributes(&self, _p: &Path) -> Attributes {
        ops::attributes()
    }

    fn trash_entry(&self, p: &Path, entry: &EntryId) -> BoxFuture<'_, io::Result<()>> {
        let (path, entry) = (p.to_owned(), entry.clone());
        self.run(move || crate::trash::trash(&path, &entry))
    }

    fn symlink(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        let (target, link) = (target.to_path_buf(), link.to_path_buf());
        self.run(move || ops::symlink(&target, &link))
    }

    fn replace_symlink(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        let (target, link) = (target.to_owned(), link.to_owned());
        self.run(move || ops::replace_link(&link, |at| ops::symlink(&target, at)))
    }

    #[cfg(windows)]
    fn junction(&self, target: &Path, link: &Path, overwrite: bool) -> BoxFuture<'_, io::Result<()>> {
        let (target, link) = (target.to_owned(), link.to_owned());
        self.run(move || {
            dirs::check_access(&target)?;
            dirs::check_access(&link)?;
            let create = |at: &Path| super::windows::junction(&target, at);
            if overwrite {
                ops::replace_link(&link, create)
            } else {
                create(&link)
            }
        })
    }

    fn hard_link(&self, target: &Path, link: &Path) -> BoxFuture<'_, io::Result<()>> {
        let (target, link) = (target.to_path_buf(), link.to_path_buf());
        self.run(move || ops::hard_link(&target, &link))
    }
}

/// A save must report the same metadata as [`Vfs::stat`] for comparisons to work.
pub(super) fn stat_path(path: &Path) -> io::Result<Stat> {
    let stat = named_stat(path, stat_of(&fs::metadata(path)?), || on_wsl_share(path));
    #[cfg(windows)]
    if stat.kind == FileKind::File
        && let Ok(file) = super::windows::open_target(path)
    {
        let mut stat = stat;
        let _ = fill_id(&mut stat, &file);
        return Ok(stat);
    }
    Ok(stat)
}

/// Take the save baseline from the writer before another process can replace or edit the published file.
pub(super) fn written_stat(file: &fs::File, path: &Path) -> io::Result<Stat> {
    #[cfg(windows)]
    let stat = {
        use super::vfs::WinAttributes;
        let info = super::windows::file_info(file)?;
        let (id, nlink) = super::windows::identity(&info);
        let time = info.ftLastWriteTime;
        let attributes = WinAttributes(info.dwFileAttributes);
        Stat {
            kind: FileKind::File,
            len: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
            mtime: windows_time((u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)),
            mode: attribute_mode(FileKind::File, attributes.has(WinAttributes::READ_ONLY)),
            id: Some(id),
            nlink,
            windows: Some(attributes),
            ..Stat::default()
        }
    };
    #[cfg(not(windows))]
    let stat = stat_of(&file.metadata()?);
    Ok(named_stat(path, stat, || on_wsl_share(path)))
}

/// Distinguishing a rename from another hard link requires both file id and link count.
#[cfg(windows)]
pub(super) fn fill_id(stat: &mut Stat, file: &fs::File) -> io::Result<()> {
    let (id, links) = super::windows::file_identity(file)?;
    stat.id = Some(id);
    stat.nlink = links;
    Ok(())
}

pub(super) fn entry_stat(path: &Path) -> io::Result<Stat> {
    dirs::check_access(path)?;
    #[cfg(windows)]
    {
        // Get the type and identity from the same entry, even for a dangling
        // link. A later lookup by name could identify a different file.
        let file = super::windows::open_entry(path)?;
        let mut stat = stat_of(&file.metadata()?);
        fill_id(&mut stat, &file)?;
        Ok(stat)
    }
    #[cfg(not(windows))]
    Ok(stat_of(&fs::symlink_metadata(path)?))
}

fn target_stat(path: &Path) -> io::Result<Stat> {
    dirs::check_access(path)?;
    let meta = fs::metadata(path)?;
    let stat = stat_of(&meta);
    #[cfg(windows)]
    if stat.kind == FileKind::File
        && let Ok(file) = super::windows::open_target(path)
    {
        // ReplaceFileW keeps the creation time. Use the handle for the WSL
        // share check to get the file id too.
        let mut stat = stat;
        if let Ok((id, links)) = super::windows::file_identity(&file) {
            stat.id = (id.ino != 0).then_some(id);
            stat.nlink = links;
        }
        return Ok(named_stat(path, stat, || {
            is_wsl_path(path, || super::windows::final_path(&file))
        }));
    }
    Ok(named_stat(path, stat, || on_wsl_share(path)))
}

fn own_entry(path: &Path) -> Option<DirEntry> {
    dirs::check_access(path).ok()?;
    let meta = fs::symlink_metadata(path).ok()?;
    let link_target = read_link_target(path, &meta);
    Some(DirEntry {
        name: path.file_name().map(ToOwned::to_owned).unwrap_or_default(),
        stat: listed_stat(path, &meta, || path.parent().is_some_and(on_wsl_share)),
        link_target,
    })
}

fn read_link_target(path: &Path, meta: &fs::Metadata) -> Option<PathBuf> {
    if meta.file_type().is_symlink() {
        fs::read_link(path).ok()
    } else {
        None
    }
}

fn list(dir: &Path, cancel: &CancelToken, details: bool) -> io::Result<Vec<DirEntry>> {
    dirs::check_access(dir)?;
    let mut entries = Vec::new();
    let share = std::cell::OnceCell::new();
    for entry in fs::read_dir(dir)? {
        ops::check_cancel(cancel)?;
        let entry = entry?;
        let path = entry.path();
        // On Windows, `entry.metadata()` uses the listing without opening the file.
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let on_share = || *share.get_or_init(|| on_wsl_share(dir));
        let (stat, link_target) = if details {
            (
                listed_stat(&path, &meta, on_share),
                read_link_target(&path, &meta),
            )
        } else {
            (named_stat(&path, stat_of(&meta), on_share), None)
        };
        entries.push(DirEntry {
            name: entry.file_name(),
            stat,
            link_target,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

fn listed_stat(path: &Path, meta: &fs::Metadata, on_share: impl FnOnce() -> bool) -> Stat {
    let mut stat = named_stat(path, stat_of(meta), on_share);
    #[cfg(windows)]
    if let Ok(details) = super::windows::details(path) {
        stat.owner = super::vfs::Owner::Sid {
            user: details.owner,
            group: details.group,
        };
        stat.id = details.id;
        stat.nlink = details.links;
        stat.entry_time = windows_time(details.created);
        // A parent directory's cached entry can lag behind changes inside the child.
        if stat.kind == FileKind::Dir {
            stat.mtime = windows_time(details.last_write);
        }
        return stat;
    }
    stat.entry_time = creation_time(meta);
    #[cfg(unix)]
    if stat.entry_time.is_none() {
        stat.entry_time = status_changed(meta);
    }
    stat
}

/// Windows FILETIME counts 100 ns intervals from 1601.
/// Omit times at or before the Unix epoch to match `stat_of`.
#[cfg(any(windows, test))]
fn windows_time(ticks: u64) -> Option<SystemTime> {
    const PER_SECOND: u64 = 10_000_000;
    let elapsed = ticks.checked_sub(11_644_473_600 * PER_SECOND)?;
    let duration = std::time::Duration::new(elapsed / PER_SECOND, ((elapsed % PER_SECOND) * 100) as u32);
    SystemTime::UNIX_EPOCH
        .checked_add(duration)
        .filter(|t| *t > SystemTime::UNIX_EPOCH)
}

fn named_stat(path: &Path, mut stat: Stat, on_share: impl FnOnce() -> bool) -> Stat {
    if cfg!(windows) && stat.kind == FileKind::File && is_program_name(path) {
        stat.mode |= (stat.mode & 0o444) >> 2;
    }
    // WSL's share uses the Unix listing format.
    if stat.windows.is_some() && on_share() {
        stat.windows = None;
    }
    stat
}

/// Mapped drives and junctions can hide a WSL share. Resolving the final path
/// opens a handle, so listings check once per directory.
fn on_wsl_share(path: &Path) -> bool {
    is_wsl_path(path, || fs::canonicalize(path))
}

fn is_wsl_path(path: &Path, resolve: impl FnOnce() -> io::Result<PathBuf>) -> bool {
    crate::path::is_wsl_share_in(&path.to_string_lossy())
        || (cfg!(windows)
            && resolve().is_ok_and(|real| crate::path::is_wsl_share_in(&real.to_string_lossy())))
}

const PROGRAM_EXTENSIONS: [&str; 5] = ["exe", "com", "bat", "cmd", "ps1"];

fn is_program_name(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| PROGRAM_EXTENSIONS.iter().any(|p| p.eq_ignore_ascii_case(ext)))
}

/// Windows uses the read-only bit on directories for customization.
/// Program execute bits come from the extension in `named_stat`.
pub fn attribute_mode(kind: FileKind, read_only: bool) -> u32 {
    let owner = match kind {
        FileKind::Symlink => 0o7,
        FileKind::Dir => 0o7,
        FileKind::File | FileKind::Other if read_only => 0o4,
        FileKind::File | FileKind::Other => 0o6,
    };
    owner << 6 | owner << 3 | owner
}

fn file_kind(file_type: fs::FileType) -> FileKind {
    if file_type.is_symlink() {
        FileKind::Symlink
    } else if file_type.is_dir() {
        FileKind::Dir
    } else if file_type.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    }
}

pub fn stat_of(meta: &fs::Metadata) -> Stat {
    let kind = file_kind(meta.file_type());
    let mut stat = Stat {
        kind,
        len: meta.len(),
        mtime: meta.modified().ok().filter(|t| *t > SystemTime::UNIX_EPOCH),
        ..Stat::default()
    };
    fill_native(&mut stat, meta);
    stat
}

#[cfg(all(unix, not(target_os = "macos")))]
fn device_numbers(rdev: u64) -> (u64, u64) {
    (u64::from(libc::major(rdev)), u64::from(libc::minor(rdev)))
}

/// macOS widens a 32-bit `dev_t` with 8 major and 24 minor bits (`<sys/types.h>`).
#[cfg(target_os = "macos")]
fn device_numbers(rdev: u64) -> (u64, u64) {
    ((rdev >> 24) & 0xff, rdev & 0xff_ffff)
}

#[cfg(unix)]
fn fill_native(stat: &mut Stat, meta: &fs::Metadata) {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    use super::vfs::{Owner, Special};
    // Visits and batch index reads need the same stamp even after a restored mtime.
    if stat.kind == FileKind::File {
        stat.entry_time = status_changed(meta);
    }
    stat.mode = meta.mode() & 0o7777;
    stat.owner = Owner::Unix {
        uid: meta.uid(),
        gid: meta.gid(),
    };
    stat.nlink = meta.nlink();
    stat.id = Some(FileId {
        dev: meta.dev(),
        ino: meta.ino(),
    });
    let file_type = meta.file_type();
    let (major, minor) = device_numbers(meta.rdev());
    stat.special = if file_type.is_fifo() {
        Some(Special::Fifo)
    } else if file_type.is_socket() {
        Some(Special::Socket)
    } else if file_type.is_char_device() {
        Some(Special::Char { major, minor })
    } else if file_type.is_block_device() {
        Some(Special::Block { major, minor })
    } else {
        None
    };
}

/// The link count defaults to one until a handle supplies it.
#[cfg(windows)]
fn fill_native(stat: &mut Stat, meta: &fs::Metadata) {
    use std::os::windows::fs::MetadataExt;

    use super::vfs::WinAttributes;
    let attributes = WinAttributes(meta.file_attributes());
    stat.mode = attribute_mode(stat.kind, attributes.has(WinAttributes::READ_ONLY));
    stat.nlink = 1;
    stat.windows = Some(attributes);
}

#[cfg(not(any(unix, windows)))]
fn fill_native(_stat: &mut Stat, _meta: &fs::Metadata) {}

/// Windows metadata lacks the file id. Read it from the open handle.
pub fn file_id(file: &fs::File) -> io::Result<Option<FileId>> {
    #[cfg(windows)]
    return super::windows::file_identity(file).map(|(id, _)| Some(id));
    #[cfg(not(windows))]
    Ok(stat_of(&file.metadata()?).id)
}

/// Follows symlinks. `None` means file ids are unavailable.
pub fn path_id(path: &Path) -> io::Result<Option<FileId>> {
    #[cfg(windows)]
    return super::windows::path_identity(path).map(|(id, _)| Some(id));
    #[cfg(not(windows))]
    Ok(stat_of(&fs::metadata(path)?).id)
}

/// Creation time distinguishes a replacement when the file system immediately
/// reuses the deleted file's inode number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CreationId {
    pub id: FileId,
    pub created: Option<SystemTime>,
}

/// Checks the type and identity together. Only a watch root may follow a link.
#[cfg(not(windows))]
pub(crate) fn directory_id(path: &Path, follow: bool) -> io::Result<Option<CreationId>> {
    let meta = if follow {
        fs::metadata(path)?
    } else {
        fs::symlink_metadata(path)?
    };
    if !meta.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(stat_of(&meta).id.map(|id| CreationId {
        id,
        created: creation_time(&meta),
    }))
}

/// Read type, identity and birth time from one handle so they all describe the same directory.
#[cfg(windows)]
pub(crate) fn directory_id(path: &Path, follow: bool) -> io::Result<Option<CreationId>> {
    directory_info(path, follow).map(|(id, _)| Some(id))
}

/// A directory's cached timestamp in its parent's listing can lag behind writes.
#[cfg(windows)]
pub(crate) fn directory_info(path: &Path, follow: bool) -> io::Result<(CreationId, Option<SystemTime>)> {
    use super::{WinAttributes, windows};

    let file = if follow {
        windows::open_target(path)?
    } else {
        windows::open_entry(path)?
    };
    let info = windows::file_info(&file)?;
    let attributes = WinAttributes(info.dwFileAttributes);
    if !attributes.has(WinAttributes::DIRECTORY)
        || (!follow && attributes.has(WinAttributes::REPARSE_POINT) && !file.metadata()?.is_dir())
    {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    let identity = CreationId {
        id: windows::identity(&info).0,
        created: windows_time(windows::ticks(info.ftCreationTime)),
    };
    Ok((identity, windows_time(windows::ticks(info.ftLastWriteTime))))
}

pub fn path_creation_id(path: &Path) -> io::Result<Option<CreationId>> {
    let Some(id) = path_id(path)? else {
        return Ok(None);
    };
    let created = fs::metadata(path)?.created().ok();
    Ok(Some(CreationId { id, created }))
}

/// Identifies the link itself. Fails with `Unsupported` without file ids.
pub fn entry_id(path: &Path) -> io::Result<EntryId> {
    dirs::check_access(path)?;
    #[cfg(windows)]
    return open_entry_id(&super::windows::open_entry(path)?);
    #[cfg(not(windows))]
    entry_id_of(&fs::symlink_metadata(path)?, |stat| Ok(stat.id))
}

pub(super) fn open_entry_id(file: &fs::File) -> io::Result<EntryId> {
    entry_id_of(&file.metadata()?, |_| file_id(file))
}

fn entry_id_of(
    meta: &fs::Metadata,
    id: impl FnOnce(&Stat) -> io::Result<Option<FileId>>,
) -> io::Result<EntryId> {
    let stat = stat_of(meta);
    let making = CreationId {
        id: id(&stat)?.ok_or(io::ErrorKind::Unsupported)?,
        created: creation_time(meta),
    };
    Ok(EntryId::local(stat.kind, making, status_changed(meta)))
}

/// Some file systems give the start of the calendar for a time they do not know.
pub(crate) fn creation_time(meta: &fs::Metadata) -> Option<SystemTime> {
    meta.created().ok().filter(|at| *at > SystemTime::UNIX_EPOCH)
}

/// Unix ctime still records a change after mtime is restored. Elsewhere use mtime.
pub fn status_changed(meta: &fs::Metadata) -> Option<SystemTime> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let secs = u64::try_from(meta.ctime()).ok()?;
        let nanos = u32::try_from(meta.ctime_nsec()).unwrap_or(0);
        SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::new(secs, nanos))
    }
    #[cfg(not(unix))]
    meta.modified().ok()
}

#[cfg(test)]
mod tests {
    use ned_base::PoolConfig;

    use super::*;
    #[cfg(windows)]
    use crate::fs::Owner;

    fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    #[cfg(unix)]
    fn a_fifo_with_no_writer_is_rejected_at_open() {
        let fifo = std::env::temp_dir().join(format!("read-fifo-{}", std::process::id()));
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let result = open_regular(&fifo);
        let vfs = LocalVfs::new(CpuPool::new(PoolConfig {
            cpu_permits: 1,
            io_workers: 1,
        }));
        assert_eq!(
            block_on(vfs.read(&fifo)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        fs::remove_file(fifo).unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn only_the_known_entry_is_moved_or_removed() {
        let scratch = crate::test_tools::Scratch::new("known-entry").unwrap();
        let dir = crate::path::canonical(&scratch).unwrap();
        let (from, to) = (dir.join("from"), dir.join("to"));
        let vfs = LocalVfs::new(CpuPool::new(ned_base::PoolConfig::small()));
        let known = || block_on(vfs.lstat(&from)).unwrap();
        let removed = |known: &Stat| block_on(vfs.remove_known(&from, known));
        let moved = |known: &Stat| block_on(vfs.rename_known(&from, &to, known));

        fs::write(&from, "known").unwrap();
        let file = known();
        if cfg!(unix) {
            // A same-length rewrite can leave only the status time different.
            let mut stale = file.clone();
            stale.entry_time = Some(SystemTime::UNIX_EPOCH);
            assert!(
                removed(&stale).is_err(),
                "the approved status time no longer matches"
            );
            assert_eq!(fs::read(&from).unwrap(), b"known");
        }
        fs::write(&from, "written since").unwrap();
        assert!(removed(&file).is_err(), "other contents");
        fs::remove_file(&from).unwrap();
        fs::create_dir(&from).unwrap();
        fs::write(from.join("kept"), "kept").unwrap();
        assert!(removed(&file).is_err(), "a directory now");
        assert_eq!(fs::read(from.join("kept")).unwrap(), b"kept");

        // Adding a child changes the directory's timestamps but preserves its identity.
        let directory = known();
        fs::write(from.join("another"), "").unwrap();
        fs::write(&to, "theirs").unwrap();
        assert!(moved(&directory).is_err(), "the name is taken");
        assert_eq!(fs::read(&to).unwrap(), b"theirs");
        fs::remove_file(&to).unwrap();
        moved(&directory).unwrap();
        fs::create_dir(&from).unwrap();
        if directory.id.is_some() {
            assert!(moved(&directory).is_err(), "another directory");
        }
        fs::remove_dir(&from).unwrap();
        fs::write(&from, "known").unwrap();
        assert!(moved(&directory).is_err(), "a file now");
        removed(&known()).unwrap();
        assert!(!from.exists());

        fs::remove_dir_all(&to).unwrap();
        moved(&file).unwrap_err();
        fs::write(&from, "saved since").unwrap();
        moved(&file).unwrap_err();
        moved(&known()).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"saved since");
    }

    #[test]
    fn a_link_put_in_place_of_a_parent_cannot_redirect_an_operation() {
        let scratch = crate::test_tools::Scratch::new("direct").unwrap();
        let dir = crate::path::canonical(&scratch).unwrap();
        let vfs = LocalVfs::new(CpuPool::new(ned_base::PoolConfig::small()));
        let (old, new) = (dir.join("parent/file"), dir.join("missing/sub/file"));
        block_on(vfs.create_direct(&old, FileKind::File)).unwrap();
        fs::write(&old, "ours").unwrap();
        let known = block_on(vfs.lstat(&old)).unwrap();
        let real = dir.join("other");
        fs::rename(dir.join("parent"), &real).unwrap();
        if !crate::test_tools::symlink_or_skip(&real, dir.join("parent")) {
            return;
        }
        let nested = dir.join("parent/sub/file");
        block_on(vfs.create_direct(&nested, FileKind::File)).unwrap_err();
        block_on(vfs.rename_known(&old, &new, &known)).unwrap_err();
        block_on(vfs.remove_known(&old, &known)).unwrap_err();
        let from = real.join("file");
        block_on(vfs.rename_known(&from, &nested, &known)).unwrap_err();
        assert!(!real.join("sub").exists());
        block_on(vfs.rename_known(&from, &new, &known)).unwrap();
        assert_eq!(fs::read(new).unwrap(), b"ours");
    }

    #[test]
    fn windows_directory_times_preserve_subsecond_sort_order() {
        const EPOCH: u64 = 116_444_736_000_000_000;
        assert_eq!(windows_time(0), None);
        assert_eq!(windows_time(EPOCH), None);
        assert_eq!(
            windows_time(EPOCH + 12_345_678),
            Some(SystemTime::UNIX_EPOCH + std::time::Duration::new(1, 234_567_800))
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_completion_uses_the_directory_entry_without_opening_each_file() {
        let dir = crate::test_tools::Scratch::new("localvfs-completion").unwrap();
        fs::write(dir.join("run.CMD"), "echo").unwrap();
        let vfs = LocalVfs::new(CpuPool::new(PoolConfig::small()));
        let listed = block_on(vfs.list_for_completion(&dir)).unwrap();
        let stat = &listed[0].stat;
        assert_eq!(stat.mode_string(), "-rwxrwxrwx");
        assert_eq!(stat.len, 4);
        assert!(stat.mtime.is_some());
        assert_eq!(stat.owner, Owner::Unknown);
        assert!(stat.id.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_listing_shows_modes_links_owners_and_junctions() {
        let dir = crate::test_tools::Scratch::new("localvfs-win").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("plain.txt"), "x").unwrap();
        fs::write(dir.join("run.CMD"), "@echo hi").unwrap();
        fs::write(dir.join("locked.txt"), "x").unwrap();
        let mut perms = fs::metadata(dir.join("locked.txt")).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(dir.join("locked.txt"), perms).unwrap();
        fs::hard_link(dir.join("plain.txt"), dir.join("twin.txt")).unwrap();
        let vfs = LocalVfs::new(CpuPool::new(PoolConfig {
            cpu_permits: 1,
            io_workers: 1,
        }));
        block_on(vfs.junction(&dir.join("sub"), &dir.join("jct"), false)).unwrap();
        let listed = block_on(vfs.list_dir(&dir)).unwrap();
        let shown: Vec<(String, String, u64)> = listed
            .iter()
            .map(|e| {
                (
                    e.name.to_string_lossy().into_owned(),
                    e.stat.mode_string(),
                    e.stat.nlink,
                )
            })
            .collect();
        let expect = |name: &str, mode: &str, links: u64| (name.to_owned(), mode.to_owned(), links);
        assert_eq!(
            shown,
            [
                expect("jct", "lrwxrwxrwx", 1),
                expect("locked.txt", "-r--r--r--", 1),
                expect("plain.txt", "-rw-rw-rw-", 2),
                expect("run.CMD", "-rwxrwxrwx", 1),
                expect("sub", "drwxrwxrwx", 1),
                expect("twin.txt", "-rw-rw-rw-", 2),
            ]
        );
        let junction = listed.iter().find(|e| e.name == "jct").unwrap();
        let sub = listed.iter().find(|e| e.name == "sub").unwrap();
        assert_ne!(junction.stat.id.unwrap(), sub.stat.id.unwrap());
        assert_eq!(junction.stat.id, own_entry(&dir.join("jct")).unwrap().stat.id);
        let batch = block_on(vfs.lstat_many_checked(vec![dir.join("jct")])).unwrap();
        let entry = batch[0].as_ref().unwrap();
        assert!(entry.is_link());
        assert_eq!(entry.id, junction.stat.id);
        assert_eq!(
            junction.link_target.as_deref().map(crate::path::shown).as_deref(),
            Some(crate::path::shown(&fs::canonicalize(dir.join("sub")).unwrap()).as_ref())
        );
        let owner = crate::ipc::windows::default_owner();
        assert!(
            listed
                .iter()
                .all(|e| matches!(&e.stat.owner, Owner::Sid { user, .. } if Some(user) == owner.as_ref())),
            "{listed:?}"
        );
        let stat = block_on(vfs.stat(&dir.join("run.CMD"))).unwrap();
        assert_eq!(stat.mode_string(), "-rwxrwxrwx", "a stat names the program too");
        let mut perms = fs::metadata(dir.join("locked.txt")).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false, reason = "to remove the scratch file")]
        perms.set_readonly(false);
        fs::set_permissions(dir.join("locked.txt"), perms).unwrap();
        let sub = dir.join("sub");
        fs::write(sub.join("child"), "through the junction").unwrap();
        let plain = dir.join("plain.txt");
        let create = |overwrite| block_on(vfs.junction(&sub, &plain, overwrite));
        assert!(create(false).is_err());
        assert_eq!(fs::read_to_string(&plain).unwrap(), "x");
        create(true).unwrap();
        assert_eq!(
            fs::read_to_string(plain.join("child")).unwrap(),
            "through the junction"
        );
        assert_eq!(fs::read_to_string(dir.join("twin.txt")).unwrap(), "x");

        let full = dir.join("full");
        fs::create_dir(&full).unwrap();
        fs::write(full.join("keep"), "original").unwrap();
        assert_eq!(
            block_on(vfs.junction(&sub, &full, true)).unwrap_err().kind(),
            io::ErrorKind::DirectoryNotEmpty
        );
        assert_eq!(fs::read_to_string(full.join("keep")).unwrap(), "original");

        block_on(vfs.remove(&dir.join("jct"), RemoveOpts::default())).unwrap();
        assert!(dir.join("sub").is_dir());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_bounded_read_stops_at_its_limit_where_stat_says_nothing() {
        let vfs = LocalVfs::new(CpuPool::new(PoolConfig {
            cpu_permits: 1,
            io_workers: 1,
        }));
        let status = Path::new("/proc/self/status");
        block_on(async {
            assert_eq!(vfs.stat(status).await.unwrap().len, 0);
            let capped = vfs.read_max(status, 16).await.unwrap_err();
            assert_eq!(capped.kind(), io::ErrorKind::FileTooLarge);
            assert!(!vfs.read_max(status, 1 << 20).await.unwrap().is_empty());
        });
    }

    #[test]
    fn a_status_change_is_not_set_back_with_the_modification_time() {
        let path = std::env::temp_dir().join(format!("ned-status-changed-{}", std::process::id()));
        let file = fs::File::create(&path).unwrap();
        let before = SystemTime::now() - std::time::Duration::from_secs(1);
        file.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert!(meta.modified().unwrap() < before);
        let changed = status_changed(&meta).unwrap();
        let batch = target_stat(&path).unwrap();
        if cfg!(unix) {
            assert_eq!(batch.entry_time, Some(changed));
            assert!(
                changed > before,
                "setting the modification time is a status change"
            );
        } else {
            assert_eq!(Some(changed), meta.modified().ok());
        }
        assert_eq!(batch.id, file_id(&file).unwrap());
        fs::remove_file(&path).unwrap();
    }
}
