// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Win32 resolves `..` lexically. Hold directories open against renames and removal
//! and use the real paths from their handles.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_EXISTS, ERROR_SHARING_VIOLATION};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use super::super::atomic::{self, Durability, MAX_LINK_HOPS};
use super::super::local::{file_id, stat_of, written_stat};
use super::super::vfs::{ChangedOnDisk, FileId, FileKind, Revision, Stat, WinAttributes};
use super::super::windows as win;
use super::{Found, Open, Reason, Strategy};
use crate::path::into_shown;

/// Windows has no directories shared like `/tmp`, so links need no rule about whose they are.
#[derive(Clone, Copy, Debug)]
pub(super) struct Saver;

impl Saver {
    pub(super) fn current() -> Self {
        Self
    }
}

pub(super) struct Place {
    _dir: File,
    path: PathBuf,
    no_follow: bool,
    pub(super) found: Option<Found>,
}

/// Fall back to lookup-only access if listing is denied or deletion is pending.
fn open_dir(path: &Path) -> io::Result<File> {
    let opened = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path);
    let refused = opened.as_ref().is_err_and(|err| {
        [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION]
            .iter()
            .any(|&code| err.raw_os_error() == Some(code.cast_signed()))
    });
    if refused { open_attributes(path) } else { opened }
}

/// Request no data access so this handle can coexist with open readers and writers.
fn open_attributes(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// Some RAM disks and mounted images cannot report a real path.
pub(super) fn real_path(dir: &File, name: PathBuf) -> PathBuf {
    win::final_path(dir).unwrap_or(name)
}

fn found(path: &Path, meta: &fs::Metadata) -> io::Result<Found> {
    let kind = if meta.is_dir() {
        FileKind::Dir
    } else if meta.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    };
    let (id, links) = match kind {
        FileKind::File => win::path_identity(path).map(|(id, links)| (Some(id), links))?,
        _ => (None, 1),
    };
    let Stat { len, mtime, .. } = stat_of(meta);
    Ok(Found {
        revision: Revision {
            id,
            links,
            len,
            mtime,
        },
        kind,
        mode: if meta.permissions().readonly() {
            0o444
        } else {
            0o666
        },
    })
}

impl Place {
    pub(super) fn resolve(
        name: &Path,
        _saver: &Saver,
        create_parents: bool,
        no_follow: bool,
    ) -> io::Result<Self> {
        let mut at = name.to_path_buf();
        for _ in 0..=MAX_LINK_HOPS {
            let parent = atomic::parent_of(&at)?;
            let dir = match open_dir(&parent) {
                Err(err) if create_parents && err.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir_all(&parent)?;
                    open_dir(&parent)?
                }
                dir => dir?,
            };
            if !dir.metadata()?.is_dir() {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            let leaf = at.file_name().ok_or_else(is_a_directory)?;
            let real = real_path(&dir, parent);
            let path = real.join(leaf);
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Ok(Self {
                        _dir: dir,
                        path,
                        no_follow,
                        found: None,
                    });
                }
                Err(err) => return Err(err),
            };
            if !meta.file_type().is_symlink() {
                return Ok(Self {
                    found: Some(found(&path, &meta)?),
                    _dir: dir,
                    path,
                    no_follow,
                });
            }
            if no_follow {
                return Err(ChangedOnDisk.into());
            }
            // A verbatim path would take a `..` of the link's text for a name.
            at = into_shown(real).join(fs::read_link(&path)?);
        }
        Err(atomic::too_many_links(name))
    }

    pub(super) fn path(&self) -> Option<PathBuf> {
        Some(self.shown())
    }

    pub(super) fn shown(&self) -> PathBuf {
        into_shown(self.path.clone())
    }

    pub(super) fn open(&self, how: Open) -> io::Result<File> {
        OpenOptions::new()
            .custom_flags(if self.no_follow {
                FILE_FLAG_OPEN_REPARSE_POINT
            } else {
                0
            })
            .read(how != Open::Write)
            .write(how != Open::Read)
            .open(&self.path)
    }

    pub(super) fn create(&self, mode: Option<u32>) -> io::Result<File> {
        atomic::create_new(&self.path, mode)
    }

    pub(super) fn look(&self) -> io::Result<Option<Found>> {
        super::super::if_present(fs::symlink_metadata(&self.path).and_then(|meta| found(&self.path, &meta)))
    }

    pub(super) fn holds(&self, id: Option<FileId>) -> bool {
        id.is_some() && win::path_identity(&self.path).ok().map(|(id, _)| id) == id
    }

    pub(super) fn remove_if(&self, file: &File) {
        if file_id(file).is_ok_and(|id| self.holds(id)) {
            let _ = fs::remove_file(&self.path);
        }
    }

    pub(super) fn stage(&self, mode: Option<u32>) -> io::Result<Stage<'_>> {
        let path = atomic::temp_path(&atomic::parent_of(&self.path)?, &self.path)?;
        let file = atomic::create_new(&path, mode)?;
        Ok(Stage {
            place: self,
            path,
            file: Some(file),
            kept: false,
        })
    }

    /// Windows cannot fsync a directory. The renames ask for write-through.
    #[allow(
        clippy::unnecessary_wraps,
        clippy::unused_self,
        reason = "as on Unix, where it can fail"
    )]
    pub(super) fn sync(&self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) struct Stage<'a> {
    place: &'a Place,
    path: PathBuf,
    file: Option<File>,
    /// The file took the name, or holds the only copy of the text.
    kept: bool,
}

impl Stage<'_> {
    /// `ReplaceFileW` gives the new file the access list, attributes and streams of the old one. Only the
    /// other names are lost.
    #[allow(
        clippy::unused_self,
        reason = "as on Unix, where the stage takes the attributes"
    )]
    pub(super) fn take_attributes(&self, file: &File) -> io::Result<Strategy> {
        Ok(if links(file)? > 1 {
            Strategy::InPlace(Reason::Names)
        } else {
            Strategy::Replace
        })
    }

    pub(super) fn fill(&mut self, data: &[u8], mode: Option<u32>) -> io::Result<Stat> {
        let file = self.file.as_mut().ok_or(io::ErrorKind::InvalidInput)?;
        fill(file, data, mode)?;
        written_stat(file, &self.place.shown())
    }

    /// Ends the writing, which would keep the file from being renamed, but keeps a handle on the file.
    fn close(&mut self) -> io::Result<File> {
        let written = open_attributes(&self.path)?;
        self.file = None;
        Ok(written)
    }

    pub(super) fn publish_new(mut self, stat: Stat) -> Result<(Option<File>, Stat), (io::Error, Self)> {
        match self.close().and_then(|file| {
            win::rename_exclusive(&self.path, &self.place.path)?;
            Ok(file)
        }) {
            Ok(file) => {
                self.kept = true;
                let stat = renamed(&file, stat);
                Ok((Some(file), stat))
            }
            Err(err) => Err((err, self)),
        }
    }

    pub(super) fn replace(
        mut self,
        stat: Stat,
        approved: super::Approved<'_>,
    ) -> io::Result<(Option<File>, Stat)> {
        let written = self.close()?;
        let replaced = win::replace_checked(&self.path, &self.place.path, Durability::Synced, || {
            approved.check_contents(self.place)
        });
        self.kept = replaced.as_ref().map_or_else(win::keeps_fresh, |_| true);
        let restored = replaced?;
        let mut stat = renamed(&written, stat);
        if restored {
            stat.mode &= !0o222;
            if let Some(attributes) = &mut stat.windows {
                attributes.0 |= WinAttributes::READ_ONLY;
            }
        }
        // ReplaceFileW can carry over attributes that the staged file never had.
        if let (Some(id), Some(_)) = (stat.id, stat.windows)
            && let Ok(Some(kept)) = win::attributes_if_same(&self.place.path, id)
        {
            let attributes = WinAttributes(kept);
            stat.mode = if attributes.has(WinAttributes::READ_ONLY) {
                stat.mode & !0o222
            } else {
                stat.mode | 0o222
            };
            stat.windows = Some(attributes);
        }
        Ok((Some(written), stat))
    }
}

/// `stat` of `file` after a rename: a volume can give a file another identity with its new name.
fn renamed(file: &File, mut stat: Stat) -> Stat {
    if let Ok(id) = file_id(file) {
        stat.id = id;
    }
    stat
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        self.file = None;
        if !self.kept {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// The mode was set at creation.
pub(super) fn fill(file: &mut File, data: &[u8], _mode: Option<u32>) -> io::Result<()> {
    file.write_all(data)?;
    atomic::sync_to_disk(file)
}

/// Every Windows file system renames without replacing.
pub(super) fn cannot_publish(_err: &io::Error) -> bool {
    false
}

pub(super) fn is_a_directory() -> io::Error {
    io::Error::new(io::ErrorKind::IsADirectory, "Is a directory")
}

pub(super) fn already_exists() -> io::Error {
    io::Error::from_raw_os_error(ERROR_FILE_EXISTS.cast_signed())
}

pub(super) fn links(file: &File) -> io::Result<u64> {
    win::file_identity(file).map(|(_, links)| links)
}

pub(super) fn path_of(file: &File) -> Option<PathBuf> {
    win::final_path(file).ok().map(into_shown)
}

pub(super) fn look_again(name: &Path, _saver: &Saver) -> io::Result<Option<FileId>> {
    match win::path_identity(name) {
        Ok((id, _)) => Ok(Some(id)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}
