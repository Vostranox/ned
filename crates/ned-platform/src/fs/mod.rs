// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub mod atomic;
pub mod local;
mod named;
pub mod ops;
pub mod privileged;
mod remote_attributes;
pub mod rescue_format;
pub mod save_copies;
#[cfg(windows)]
pub(crate) mod shell_windows;
pub mod ssh;
pub mod transfer;
pub mod vfs;
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod xattr;

pub use local::LocalVfs;
pub use vfs::{
    Attributes, Bytes, ChangedOnDisk, Copied, CopyOpts, DirChildren, DirEntry, EntryId, Expect, FileId,
    FileKind, FileType, How, ModeBits, Owner, OwnerNames, REPLACED, RemoveOpts, Revision, SaveRequest,
    SavedFile, SeekRead, Special, Stat, Vfs, WinAttributes, mode_string, not_as_expected,
};
/// Streaming hash of file bytes. Its 128-bit digest matches [`SavedFile::hash`].
pub use xxhash_rust::xxh3::Xxh3Default as FileHasher;

pub fn if_present<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}
