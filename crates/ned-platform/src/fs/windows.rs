// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ReplaceFileW` preserves ACLs, attributes, creation time and streams. Windows cannot
//! fsync a directory, so durable rename fallbacks use `MOVEFILE_WRITE_THROUGH`.

#![allow(
    unsafe_code,
    reason = "file ids, byte-range locks, ReplaceFileW, junctions and owners have no safe wrapper; the calls are confined here"
)]

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_FUNCTION,
    ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION, ERROR_NOT_SUPPORTED, ERROR_SHARING_VIOLATION,
    ERROR_UNABLE_TO_MOVE_REPLACEMENT, ERROR_UNABLE_TO_MOVE_REPLACEMENT_2, ERROR_UNABLE_TO_REMOVE_REPLACED,
    FILETIME,
};
use windows_sys::Win32::Security::Authentication::Identity::{
    LSA_OBJECT_ATTRIBUTES, LsaClose, LsaFreeMemory, LsaOpenPolicy, LsaQueryInformationPolicy,
    POLICY_ACCOUNT_DOMAIN_INFO, POLICY_VIEW_LOCAL_INFORMATION, PolicyAccountDomainInformation,
};
use windows_sys::Win32::Security::Authorization::{ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    GROUP_SECURITY_INFORMATION, LookupAccountSidW, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    GetFileInformationByHandle, GetFinalPathNameByHandleW, GetVolumeInformationByHandleW,
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH, MoveFileExW, READ_CONTROL, REPLACEFILE_IGNORE_ACL_ERRORS,
    REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW, UnlockFileEx,
};
use windows_sys::Win32::System::IO::OVERLAPPED;

use super::atomic::Durability;
use super::vfs::FileId;
use crate::ipc::windows::{sid_string, wide, wide_path};

/// Windows locks are mandatory. Lock beyond EOF so other handles can still read the file.
pub(crate) const LOCK_BYTE: u64 = (i64::MAX - 1).cast_unsigned();

/// Handles opened without `FILE_SHARE_DELETE` can briefly block replacement.
pub(crate) const REPLACE_TRIES: u32 = 5;

pub(crate) const REPLACE_PAUSE: Duration = Duration::from_millis(50);

/// Finds a remaining file that denies delete access and the processes using it.
/// Restart Manager cannot query directories.
pub(super) fn delete_blocker(
    root: &Path,
    cancel: &ned_base::CancelToken,
) -> Option<(std::path::PathBuf, Vec<String>)> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_ATTRIBUTE_REPARSE_POINT};
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        if cancel.is_cancelled() {
            return None;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        if meta.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&path) {
                for entry in entries {
                    if cancel.is_cancelled() {
                        return None;
                    }
                    if let Ok(entry) = entry {
                        pending.push(entry.path());
                    }
                }
            }
        } else if OpenOptions::new()
            .access_mode(DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
            .is_err_and(|error| super::ops::sharing_violation(&error))
            && let Some(owners) = file_users(&path, cancel)
        {
            return Some((path, owners));
        }
    }
    None
}

fn file_users(path: &Path, cancel: &ned_base::CancelToken) -> Option<Vec<String>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::RestartManager::{
        CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources, RmStartSession,
    };
    struct Session(u32);
    impl Drop for Session {
        fn drop(&mut self) {
            // SAFETY: this guard owns a successfully started session.
            unsafe { RmEndSession(self.0) };
        }
    }

    if cancel.is_cancelled() {
        return None;
    }
    let mut key = [0; CCH_RM_SESSION_KEY as usize + 1];
    let mut handle = 0;
    // SAFETY: the handle and session key have the output sizes required by Restart Manager.
    if unsafe { RmStartSession(&raw mut handle, 0, key.as_mut_ptr()) } != ERROR_SUCCESS {
        return None;
    }
    let session = Session(handle);
    let name = wide(path.as_os_str());
    let files = [name.as_ptr()];
    if cancel.is_cancelled() {
        return None;
    }
    // SAFETY: the file array and its terminated string remain live throughout the call.
    if unsafe { RmRegisterResources(session.0, 1, files.as_ptr(), 0, null(), 0, null()) } != ERROR_SUCCESS {
        return None;
    }
    let (mut needed, mut count, mut reasons) = (0, 0, 0);
    let mut apps = Vec::new();
    loop {
        if cancel.is_cancelled() {
            return None;
        }
        let ptr = if apps.is_empty() {
            null_mut()
        } else {
            apps.as_mut_ptr()
        };
        // SAFETY: count is the capacity of the initialized output slice, or zero on the size query.
        match unsafe { RmGetList(session.0, &raw mut needed, &raw mut count, ptr, &raw mut reasons) } {
            ERROR_MORE_DATA => {
                apps.resize(needed as usize, RM_PROCESS_INFO::default());
                count = needed;
            }
            ERROR_SUCCESS if count > 0 => break,
            _ => return None,
        }
    }
    Some(
        apps.iter()
            .take(count as usize)
            .map(|app| {
                let len = app
                    .strAppName
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(app.strAppName.len());
                let pid = app.Process.dwProcessId;
                if len == 0 {
                    format!("PID {pid}")
                } else {
                    format!("{} (PID {pid})", String::from_utf16_lossy(&app.strAppName[..len]))
                }
            })
            .collect(),
    )
}

pub(super) fn file_info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is `file`'s, open; `info` is a valid output.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// The identity and link count of the open file, from the same handle query.
pub(super) fn file_identity(file: &File) -> io::Result<(FileId, u64)> {
    Ok(identity(&file_info(file)?))
}

pub(super) fn identity(info: &BY_HANDLE_FILE_INFORMATION) -> (FileId, u64) {
    let id = FileId {
        dev: u64::from(info.dwVolumeSerialNumber),
        ino: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    };
    (id, u64::from(info.nNumberOfLinks))
}

/// The real path of the open file or directory `file`, with the verbatim prefix `\\?\`.
pub(super) fn final_path(file: &File) -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt as _;
    let mut path = vec![0u16; 512];
    loop {
        let room = u32::try_from(path.len()).unwrap_or(u32::MAX);
        // SAFETY: the handle is `file`'s, open; `path` is writable for `room` units. The flags 0 ask for
        // the normalized name with a drive letter.
        let len = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), path.as_mut_ptr(), room, 0) };
        let len = usize::try_from(len).unwrap_or(0);
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < path.len() {
            path.truncate(len);
            return Ok(std::ffi::OsString::from_wide(&path).into());
        }
        path.resize(len + 1, 0);
    }
}

/// The entry at `path`, a link itself, open without data access.
pub(super) fn open_entry(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Follows links without requesting data access.
pub(super) fn open_target(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

pub(super) fn path_identity(path: &Path) -> io::Result<(FileId, u64)> {
    file_identity(&open_target(path)?)
}

pub(super) fn ticks(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// `ReplaceFileW` carries hidden and system attributes over to the replacement.
pub(super) fn attributes_if_same(path: &Path, id: FileId) -> io::Result<Option<u32>> {
    let file = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let info = file_info(&file)?;
    Ok((identity(&info).0 == id).then_some(info.dwFileAttributes))
}

/// FAT and exFAT derive IDs from directory entries, so a move can change the ID.
pub(super) fn ids_follow_entries(path: &Path) -> io::Result<bool> {
    let file = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut name = [0u16; 64];
    // SAFETY: the handle is `file`'s, open; only the file system name is asked for, into `name` with
    // its length; the other outputs are null, which the call allows.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    let name = String::from_utf16_lossy(&name[..len]).to_ascii_uppercase();
    Ok(name.starts_with("FAT") || name == "EXFAT")
}

/// A mapped network drive can still have a drive letter.
fn local_dos_path(path: &Path) -> io::Result<PathBuf> {
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows_sys::Win32::System::WindowsProgramming::{
        DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE,
    };

    let path = std::fs::canonicalize(path)?;
    let unsupported = || io::Error::new(io::ErrorKind::Unsupported, "A junction needs a local drive");
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(unsupported());
    };
    let Prefix::VerbatimDisk(drive) = prefix.kind() else {
        return Err(unsupported());
    };
    let root = [u16::from(drive), 0x3a, 0x5c, 0];
    // SAFETY: root is a NUL-terminated drive root.
    let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
    if !matches!(kind, DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM | DRIVE_RAMDISK) {
        return Err(unsupported());
    }
    Ok(path)
}

/// A junction can cross drives, but both volumes must be local.
pub(super) fn local_junction_paths(target: &Path, link: &Path) -> bool {
    local_dos_path(target).is_ok()
        && super::atomic::parent_of(link)
            .and_then(|p| local_dos_path(&p))
            .is_ok()
}

pub(super) fn junction(target: &Path, link: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GENERIC_WRITE;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_DISPOSITION_INFO, FILE_FLAG_POSIX_SEMANTICS,
        FileDispositionInfo, SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;

    if !std::fs::metadata(target)?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    // The reparse buffer takes the local DOS name without the verbatim prefix.
    let target: Vec<_> = local_dos_path(target)?
        .as_os_str()
        .encode_wide()
        .skip(4)
        .collect();
    let data = super::ops::mount_point_buffer(&target)?;
    let parent = local_dos_path(&super::atomic::parent_of(link)?)?;
    let name = link.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    // Create the directory and obtain its exclusive handle in one call. Reopening by name could
    // set the reparse point on a directory that another process put in its place.
    let dir = OpenOptions::new()
        .write(true)
        .create_new(true)
        .access_mode(GENERIC_WRITE | DELETE)
        .attributes(FILE_ATTRIBUTE_DIRECTORY)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_POSIX_SEMANTICS)
        .share_mode(0)
        .open(parent.join(name))?;
    let mut returned = 0;
    // SAFETY: dir is the synchronous handle of the new directory, data is a complete mount-point
    // buffer (at most 16 KiB) and this control takes no output buffer.
    let ok = unsafe {
        DeviceIoControl(
            dir.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            data.as_ptr().cast(),
            data.len() as u32,
            std::ptr::null_mut(),
            0,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        let delete = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: dir was opened with DELETE. This marks only that directory for removal at close.
        if unsafe {
            SetFileInformationByHandle(
                dir.as_raw_handle(),
                FileDispositionInfo,
                (&raw const delete).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "{err}. Could not remove {}: {}",
                    link.display(),
                    io::Error::last_os_error()
                ),
            ));
        }
        return Err(err);
    }
    Ok(())
}

fn lock_byte() -> OVERLAPPED {
    let mut overlapped = OVERLAPPED::default();
    overlapped.Anonymous.Anonymous.Offset = (LOCK_BYTE & 0xffff_ffff) as u32;
    overlapped.Anonymous.Anonymous.OffsetHigh = (LOCK_BYTE >> 32) as u32;
    overlapped
}

pub(crate) fn try_lock(file: &File) -> io::Result<bool> {
    let mut overlapped = lock_byte();
    // SAFETY: the handle is `file`'s, open for synchronous I/O, so the call completes before it returns;
    // `overlapped` names the byte.
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &raw mut overlapped,
        )
    };
    if locked != 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        return Ok(false);
    }
    Err(err)
}

pub(crate) fn unlock(file: &File) -> io::Result<()> {
    let mut overlapped = lock_byte();
    // SAFETY: as in `try_lock`.
    if unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &raw mut overlapped) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Returns whether read-only protection was restored. On [`TargetMoved`],
/// the caller must keep `fresh`, the only copy of the new contents.
pub(super) fn replace(fresh: &Path, target: &Path, durability: Durability) -> io::Result<bool> {
    replace_checked(fresh, target, durability, || Ok(()))
}

pub(super) fn replace_checked(
    fresh: &Path,
    target: &Path,
    durability: Durability,
    mut recheck: impl FnMut() -> io::Result<()>,
) -> io::Result<bool> {
    if !std::fs::metadata(target).is_ok_and(|meta| meta.permissions().readonly()) {
        return replace_writable(fresh, target, durability, recheck).map(|()| false);
    }
    // Either name can change during a retry. Attribute-only handles allow replacement
    // and follow the original on failure and the published file on success.
    let original = attribute_handle(target)?;
    let staged = attribute_handle(fresh)?;
    if !original.metadata()?.permissions().readonly() {
        recheck()?;
        return replace_writable(fresh, target, durability, recheck).map(|()| false);
    }
    set_read_only(&original, false)?;
    let replaced = replace_writable(fresh, target, durability, recheck);
    let protect = if replaced.is_ok() { &staged } else { &original };
    after_restore(target, replaced, set_read_only(protect, true))
}

#[derive(Debug, thiserror::Error)]
#[error("{replace}. Restoring the read-only attribute failed: {restore}")]
struct RestoreFailure {
    replace: io::Error,
    restore: io::Error,
}

fn after_restore(target: &Path, replaced: io::Result<()>, restored: io::Result<()>) -> io::Result<bool> {
    match (replaced, restored) {
        (Err(replace), Err(restore)) => Err(io::Error::new(
            replace.kind(),
            RestoreFailure { replace, restore },
        )),
        (Err(replace), Ok(())) => Err(replace),
        (Ok(()), Err(restore)) => {
            tracing::warn!(target: "ned_platform", "{} was saved and is no longer read-only: {restore}", target.display());
            Ok(false)
        }
        (Ok(()), Ok(())) => Ok(true),
    }
}

fn attribute_handle(path: &Path) -> io::Result<File> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES};
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
        .open(path)
}

fn set_read_only(file: &File, read_only: bool) -> io::Result<()> {
    let mut perms = file.metadata()?.permissions();
    #[allow(
        clippy::permissions_set_readonly_false,
        reason = "Windows: only the read-only attribute, no Unix mode"
    )]
    perms.set_readonly(read_only);
    file.set_permissions(perms)
}

fn replace_writable(
    fresh: &Path,
    target: &Path,
    durability: Durability,
    mut recheck: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let (fresh_w, target_w) = (wide_path(fresh)?, wide_path(target)?);
    let rename = || rename_replacing(&fresh_w, &target_w, durability);
    // A reader can be locked out too. Spend the same retry budget, without
    // attempting publication until the approval has been verified again.
    let mut verify = |tries: &mut u32| loop {
        match recheck() {
            Err(err) if super::ops::sharing_violation(&err) && *tries + 1 < REPLACE_TRIES => {
                *tries += 1;
                std::thread::sleep(REPLACE_PAUSE);
            }
            result => return result,
        }
    };
    let mut tries = 0;
    loop {
        // SAFETY: both names are NUL-terminated; no backup name; the reserved pointers are null.
        let replaced = unsafe {
            ReplaceFileW(
                target_w.as_ptr(),
                fresh_w.as_ptr(),
                std::ptr::null(),
                REPLACEFILE_IGNORE_MERGE_ERRORS | REPLACEFILE_IGNORE_ACL_ERRORS,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if replaced != 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        let code = err.raw_os_error().and_then(|code| u32::try_from(code).ok());
        match after_failed_replace(code, tries, || target.exists()) {
            AfterReplace::Retry => {
                tries += 1;
                std::thread::sleep(REPLACE_PAUSE);
                verify(&mut tries)?;
            }
            AfterReplace::Rename => {
                verify(&mut tries)?;
                return rename();
            }
            AfterReplace::RenameOrFail => {
                verify(&mut tries)?;
                return rename().map_err(|_| err);
            }
            AfterReplace::RenameKeepingFresh => {
                return rename().map_err(|source| {
                    io::Error::new(
                        source.kind(),
                        TargetMoved {
                            fresh: fresh.to_path_buf(),
                            source,
                        },
                    )
                });
            }
            AfterReplace::Fail => return Err(err),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterReplace {
    Retry,
    Rename,
    RenameOrFail,
    /// The target was moved away. Keep `fresh` if the fallback rename fails.
    RenameKeepingFresh,
    Fail,
}

fn after_failed_replace(code: Option<u32>, tries: u32, target_exists: impl FnOnce() -> bool) -> AfterReplace {
    match code {
        Some(ERROR_FILE_NOT_FOUND) if !target_exists() => AfterReplace::Rename,
        Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED | ERROR_UNABLE_TO_REMOVE_REPLACED) => {
            if tries + 1 < REPLACE_TRIES {
                AfterReplace::Retry
            } else {
                AfterReplace::RenameOrFail
            }
        }
        Some(ERROR_UNABLE_TO_MOVE_REPLACEMENT | ERROR_UNABLE_TO_MOVE_REPLACEMENT_2) => {
            AfterReplace::RenameKeepingFresh
        }
        // File systems without ReplaceFile (some network redirectors and FUSE-like drivers).
        Some(ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION) => AfterReplace::Rename,
        _ => AfterReplace::Fail,
    }
}

#[derive(Debug)]
pub(crate) struct TargetMoved {
    fresh: std::path::PathBuf,
    source: io::Error,
}

impl std::fmt::Display for TargetMoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}; the saved text is kept in {}",
            self.source,
            self.fresh.display()
        )
    }
}

impl std::error::Error for TargetMoved {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Whether a failed [`replace`] left the only copy of the new contents in its fresh file, which the
/// caller must then keep.
pub(crate) fn keeps_fresh(err: &io::Error) -> bool {
    err.get_ref().is_some_and(|inner| {
        inner.is::<TargetMoved>()
            || inner
                .downcast_ref::<RestoreFailure>()
                .is_some_and(|failure| keeps_fresh(&failure.replace))
    })
}

pub(super) fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (wide_path(from)?, wide_path(to)?);
    // SAFETY: both names are NUL-terminated.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn rename_replacing(from: &[u16], to: &[u16], durability: Durability) -> io::Result<()> {
    let flags = match durability {
        Durability::Synced if !super::atomic::syncs_skipped() => {
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
        }
        Durability::Synced | Durability::Buffered => MOVEFILE_REPLACE_EXISTING,
    };
    // SAFETY: both names are NUL-terminated.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn move_to_free_name(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (wide_path(from)?, wide_path(to)?);
    // SAFETY: both paths are NUL-terminated. With no flags an occupied name is left alone.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Details {
    pub(crate) owner: Arc<str>,
    /// Omit the local `None` group ([`crate::users::shown_group`]).
    pub(crate) group: Option<Arc<str>>,
    pub(crate) id: Option<FileId>,
    pub(crate) links: u64,
    /// Creation time in 100 ns intervals since 1601.
    pub(crate) created: u64,
    /// Last write time in 100 ns intervals since 1601.
    pub(crate) last_write: u64,
}

/// A handle without data access avoids sharing violations.
pub(crate) fn details(path: &Path) -> io::Result<Details> {
    let file = OpenOptions::new()
        .access_mode(READ_CONTROL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut sid: PSID = std::ptr::null_mut();
    let mut group_sid: PSID = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: the handle is `file`'s, open with READ_CONTROL; the outputs are valid; `sid` and
    // `group_sid` point into `descriptor`, freed below.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION,
            &raw mut sid,
            &raw mut group_sid,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status.cast_signed()));
    }
    let owner = sid_string(sid);
    let group = if group_sid.is_null() {
        None
    } else {
        sid_string(group_sid).ok()
    };
    // SAFETY: the descriptor was allocated with LocalAlloc by the call; freed once, after the SIDs' use.
    unsafe { windows_sys::Win32::Foundation::LocalFree(descriptor) };
    let info = file_info(&file)?;
    let (id, links) = identity(&info);
    Ok(Details {
        owner: owner?,
        group: group.filter(|g| crate::users::shown_group(g, machine_domain())),
        id: (id.ino != 0).then_some(id),
        links,
        created: ticks(info.ftCreationTime),
        last_write: ticks(info.ftLastWriteTime),
    })
}

/// If the local security policy is unreadable, show every group.
fn machine_domain() -> Option<&'static str> {
    static DOMAIN: OnceLock<Option<Arc<str>>> = OnceLock::new();
    DOMAIN.get_or_init(read_machine_domain).as_deref()
}

fn read_machine_domain() -> Option<Arc<str>> {
    let attributes = LSA_OBJECT_ATTRIBUTES::default();
    let mut policy = 0;
    // SAFETY: a null system name is this computer; the attributes are zeroed as the call requires;
    // `policy` is a valid output, closed below.
    let opened = unsafe {
        LsaOpenPolicy(
            std::ptr::null(),
            &raw const attributes,
            POLICY_VIEW_LOCAL_INFORMATION.cast_unsigned(),
            &raw mut policy,
        )
    };
    if opened != 0 {
        return None;
    }
    let mut info: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `policy` is open for viewing local information; `info` is freed with LsaFreeMemory.
    let queried = unsafe { LsaQueryInformationPolicy(policy, PolicyAccountDomainInformation, &raw mut info) };
    let domain = if queried == 0 && !info.is_null() {
        // SAFETY: the call answered this class with a POLICY_ACCOUNT_DOMAIN_INFO at `info`.
        let sid = unsafe { (*info.cast::<POLICY_ACCOUNT_DOMAIN_INFO>()).DomainSid };
        let domain = if sid.is_null() { None } else { sid_string(sid).ok() };
        // SAFETY: allocated by the call; freed once, after the SID's use.
        unsafe { LsaFreeMemory(info) };
        domain
    } else {
        None
    };
    // SAFETY: opened above; closed once.
    unsafe { LsaClose(policy) };
    domain
}

/// May contact a domain controller. Run off the core.
pub(crate) fn account_name(sid: &str) -> Option<String> {
    let text = wide(std::ffi::OsStr::new(sid));
    let mut binary: PSID = std::ptr::null_mut();
    // SAFETY: `text` is NUL-terminated; `binary` is freed with LocalFree below.
    if unsafe { ConvertStringSidToSidW(text.as_ptr(), &raw mut binary) } == 0 {
        return None;
    }
    let mut name = vec![0u16; 256];
    let mut domain = vec![0u16; 256];
    let mut found = None;
    for _ in 0..2 {
        let (mut name_len, mut domain_len) = (
            u32::try_from(name.len()).unwrap_or(u32::MAX),
            u32::try_from(domain.len()).unwrap_or(u32::MAX),
        );
        let mut kind = 0;
        // SAFETY: `binary` is a valid SID; the buffers hold the lengths given.
        let looked = unsafe {
            LookupAccountSidW(
                std::ptr::null(),
                binary,
                name.as_mut_ptr(),
                &raw mut name_len,
                domain.as_mut_ptr(),
                &raw mut domain_len,
                &raw mut kind,
            )
        };
        if looked != 0 {
            found = Some(String::from_utf16_lossy(&name[..name_len as usize]));
            break;
        }
        if io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            break;
        }
        name.resize(name_len as usize, 0);
        domain.resize(domain_len as usize, 0);
    }
    // SAFETY: allocated by ConvertStringSidToSidW with LocalAlloc; freed once.
    unsafe { windows_sys::Win32::Foundation::LocalFree(binary) };
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-fs-windows-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_file_keeps_its_id_under_another_name_and_a_replaced_one_changes() {
        let dir = scratch("ids");
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::write(&a, "a").unwrap();
        let (id, links) = path_identity(&a).unwrap();
        assert_eq!(links, 1);
        assert_eq!(file_identity(&File::open(&a).unwrap()).unwrap(), (id, 1));
        std::fs::hard_link(&a, &b).unwrap();
        assert_eq!(
            path_identity(&b).unwrap(),
            (id, 2),
            "a hard link is the same file"
        );
        let fresh = dir.join("fresh");
        std::fs::write(&fresh, "new").unwrap();
        let open = File::open(&a).unwrap();
        replace(&fresh, &a, Durability::Synced).expect("replaced while open");
        assert_ne!(path_identity(&a).unwrap().0, id, "another file");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "new");
        assert_eq!(
            file_identity(&open).unwrap().0,
            id,
            "the open handle keeps the old file"
        );
        drop(open);
        assert!(!fresh.exists());
        std::fs::write(&fresh, "first").unwrap();
        replace(&fresh, &dir.join("new"), Durability::Synced).expect("a new file");
        assert_eq!(std::fs::read_to_string(dir.join("new")).unwrap(), "first");
        assert_eq!(
            path_identity(&dir).unwrap(),
            path_identity(&dir).unwrap(),
            "directories have ids"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_blocked_replace_rechecks_before_publishing() {
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let dir = scratch("busy-save");
        let (target, fresh) = (dir.join("file"), dir.join("fresh"));
        std::fs::write(&target, "old").unwrap();
        std::fs::write(&fresh, "new").unwrap();
        let busy = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&target)
            .unwrap();
        let err = replace_checked(&fresh, &target, Durability::Synced, || {
            std::fs::write(&target, "other")?;
            Err(io::Error::other("changed during retry"))
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "changed during retry");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "other");
        drop(busy);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_read_lock_during_revalidation_uses_the_remaining_replace_tries() {
        let dir = scratch("busy-recheck");
        let (target, fresh) = (dir.join("file"), dir.join("fresh"));
        std::fs::write(&target, "old").unwrap();
        std::fs::write(&fresh, "new").unwrap();
        let mut lock = Some(OpenOptions::new().read(true).share_mode(0).open(&target).unwrap());
        let mut checks = 0;
        replace_checked(&fresh, &target, Durability::Synced, || {
            checks += 1;
            let read = std::fs::read_to_string(&target);
            if let Some(handle) = lock.take() {
                assert!(read.as_ref().is_err_and(super::super::ops::sharing_violation));
                drop(handle);
            }
            assert_eq!(read?, "old");
            Ok(())
        })
        .expect("saved after the reader released the file");
        assert_eq!(checks, 2);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_rejected_replace_restores_protection_on_the_renamed_original() {
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let dir = scratch("moved-read-only");
        let (target, fresh, moved) = (dir.join("file"), dir.join("fresh"), dir.join("moved"));
        std::fs::write(&target, "old").unwrap();
        std::fs::write(&fresh, "new").unwrap();
        set_read_only(&attribute_handle(&target).unwrap(), true).unwrap();
        let mut busy = Some(
            OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&target)
                .unwrap(),
        );
        let err = replace_checked(&fresh, &target, Durability::Synced, || {
            drop(busy.take().unwrap());
            std::fs::rename(&target, &moved)?;
            std::fs::write(&target, "other")?;
            Err(crate::fs::vfs::ChangedOnDisk.into())
        })
        .unwrap_err();
        assert!(crate::fs::not_as_expected(&err));
        assert!(!std::fs::metadata(&target).unwrap().permissions().readonly());
        assert!(std::fs::metadata(&moved).unwrap().permissions().readonly());
        set_read_only(&attribute_handle(&moved).unwrap(), false).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_read_only_file_is_replaced_and_stays_read_only() {
        let dir = scratch("read-only");
        let (target, fresh) = (dir.join("ro.txt"), dir.join("fresh"));
        std::fs::write(&target, "old").unwrap();
        set_read_only(&attribute_handle(&target).unwrap(), true).unwrap();
        std::fs::write(&fresh, "new").unwrap();
        replace(&fresh, &target, Durability::Synced).expect("replaced");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        assert!(
            std::fs::metadata(&target).unwrap().permissions().readonly(),
            "still read-only"
        );
        assert!(!fresh.exists());
        let saved =
            crate::fs::atomic::save_named(&target, b"saved", &crate::fs::SaveRequest::default()).unwrap();
        let actual = crate::fs::local::stat_path(&target).unwrap();
        assert_eq!(saved.stat, actual);
        set_read_only(&attribute_handle(&target).unwrap(), false).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_file_is_owned_by_this_users_default_owner() {
        let dir = scratch("owner");
        let file = dir.join("mine");
        std::fs::write(&file, "x").unwrap();
        // The user, or Administrators when the test runs elevated.
        assert_eq!(
            Some(details(&file).unwrap().owner),
            crate::ipc::windows::default_owner()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_replace_that_moved_the_target_away_renames_and_keeps_the_new_text() {
        use AfterReplace::*;
        let step = |code, tries| after_failed_replace(Some(code), tries, || true);
        assert_eq!(step(ERROR_UNABLE_TO_MOVE_REPLACEMENT, 0), RenameKeepingFresh);
        assert_eq!(step(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2, 0), RenameKeepingFresh);
        assert_eq!(step(ERROR_SHARING_VIOLATION, 0), Retry);
        assert_eq!(step(ERROR_SHARING_VIOLATION, REPLACE_TRIES - 1), RenameOrFail);
        assert_eq!(
            step(ERROR_NOT_SUPPORTED, 0),
            Rename,
            "no ReplaceFile on this file system"
        );
        assert_eq!(
            step(ERROR_FILE_NOT_FOUND, 0),
            Fail,
            "the target is there: the fresh file is gone"
        );
        assert_eq!(
            after_failed_replace(Some(ERROR_FILE_NOT_FOUND), 0, || false),
            Rename
        );
        assert_eq!(step(ERROR_LOCK_VIOLATION, 0), Fail);
        let moved = io::Error::new(
            io::ErrorKind::PermissionDenied,
            TargetMoved {
                fresh: "C:\\d\\.a.tmp.1.0".into(),
                source: io::Error::from_raw_os_error(5),
            },
        );
        assert!(keeps_fresh(&moved));
        assert!(moved.to_string().contains(".a.tmp.1.0"), "{moved}");
        assert!(!keeps_fresh(&io::Error::from_raw_os_error(5)));
        let refused = Err(io::Error::other("restore refused"));
        let both = after_restore(Path::new("C:/d/a"), Err(moved), refused).unwrap_err();
        assert!(keeps_fresh(&both));
        assert!(both.to_string().contains("restore refused"));
    }
}
