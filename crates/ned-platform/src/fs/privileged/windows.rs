// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! UAC may start the helper as another account. Grant Administrators access to the
//! staged files while keeping the directory private. The helper uses absolute paths
//! and relies on bypass traverse checking.

#![allow(
    unsafe_code,
    reason = "waiting on the elevated helper and reading its status require its Windows process handle"
)]

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::{ERROR_CANCELLED, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};

use super::{CopyMode, RootSave, SavedAsRoot, uac_args};
use crate::fs::shell_windows::start_helper;
use crate::ipc::windows::create_new_for_administrators;
use ned_base::CancelToken;

pub(super) const RUNAS: &str = "runas";

static STAGED: AtomicU32 = AtomicU32::new(0);

/// A crashed instance may have left files with this process ID.
const STAGED_TRIES: u32 = 64;

struct Staged {
    file: PathBuf,
    result: PathBuf,
}

impl Staged {
    fn new(share: u32) -> io::Result<(Staged, File)> {
        let dir = std::env::temp_dir().join("ned-privileged");
        crate::ipc::windows::prepare_private_dir(&dir)?;
        let mut last = None;
        for _ in 0..STAGED_TRIES {
            let n = STAGED.fetch_add(1, Ordering::Relaxed);
            let name = format!("{}-{n}", std::process::id());
            let (file, result) = (
                dir.join(format!("{name}.staged")),
                dir.join(format!("{name}.result")),
            );
            let held = match create_new_for_administrators(&file, share) {
                Ok(held) => held,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    last = Some(err);
                    continue;
                }
                Err(err) => return Err(err),
            };
            // Made now, with its DACL: the helper only truncates and writes it.
            match create_new_for_administrators(&result, FILE_SHARE_READ) {
                Ok(_) => return Ok((Staged { file, result }, held)),
                Err(err) => {
                    drop(held);
                    let _ = std::fs::remove_file(&file);
                    if err.kind() != io::ErrorKind::AlreadyExists {
                        return Err(err);
                    }
                    last = Some(err);
                }
            }
        }
        Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
    }

    fn failure(&self, status: u32) -> io::Error {
        let words = std::fs::read_to_string(&self.result).unwrap_or_default();
        let words = words.trim();
        if let Ok(code) = words.parse::<i32>() {
            io::Error::from_raw_os_error(code)
        } else if words.is_empty() {
            io::Error::other(format!("the elevated copy failed (status {status})"))
        } else {
            let err = super::save_error(words);
            if crate::fs::not_as_expected(&err) {
                err
            } else {
                io::Error::other(words.to_owned())
            }
        }
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_file(&self.result);
    }
}

pub(super) fn write_elevated(
    program: &Path,
    path: &Path,
    bytes: &[u8],
    save: &RootSave,
    verb: &str,
    cancel: &CancelToken,
) -> io::Result<Option<SavedAsRoot>> {
    // Held, with read sharing alone, until the copy ended: nobody else writes, renames or removes it.
    let (staged, mut held) = Staged::new(FILE_SHARE_READ)?;
    held.write_all(bytes)?;
    held.flush()?;
    let status = shell_copy(
        verb,
        program,
        &staged.file,
        path,
        &staged.result,
        &CopyMode::Write(save.clone()),
        cancel,
    )?;
    drop(held);
    if status != 0 {
        return Err(staged.failure(status));
    }
    let told = std::fs::read_to_string(&staged.result).unwrap_or_default();
    Ok(SavedAsRoot::read(told.trim()))
}

pub(super) fn read_elevated(
    program: &Path,
    path: &Path,
    limit: u64,
    verb: &str,
    cancel: &CancelToken,
) -> io::Result<Vec<u8>> {
    let (staged, made) = Staged::new(FILE_SHARE_READ)?;
    drop(made);
    let status = shell_copy(
        verb,
        program,
        path,
        &staged.file,
        &staged.result,
        &CopyMode::Read(limit),
        cancel,
    )?;
    if status != 0 {
        return Err(staged.failure(status));
    }
    let file = File::open(&staged.file)?;
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("more than {limit} bytes"),
        ));
    }
    Ok(bytes)
}

/// Opens the operation's job before touching either file. If the requesting editor has
/// disappeared, the name is gone. Closing our temporary handle leaves ownership with it.
pub(super) fn join_copy_job(name: &OsStr) -> io::Result<()> {
    use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, OpenJobObjectW};
    use windows_sys::Win32::System::SystemServices::JOB_OBJECT_ASSIGN_PROCESS;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let name = crate::ipc::windows::wide(name);
    // SAFETY: the name is NUL terminated. No job handle is inherited by the helper.
    let handle = unsafe { OpenJobObjectW(JOB_OBJECT_ASSIGN_PROCESS, 0, name.as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenJobObjectW returned a fresh handle with assignment rights.
    let job = unsafe { OwnedHandle::from_raw_handle(handle) };
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Tests use `open` instead of `runas` to exercise the helper without a UAC prompt.
fn shell_copy(
    verb: &str,
    program: &Path,
    from: &Path,
    to: &Path,
    result: &Path,
    mode: &CopyMode,
    cancel: &CancelToken,
) -> io::Result<u32> {
    use windows_sys::Win32::System::Com::CoCreateGuid;
    let mut guid = windows_sys::core::GUID::from_u128(0);
    // SAFETY: the output has room for a GUID.
    let hr = unsafe { CoCreateGuid(&raw mut guid) };
    if hr < 0 {
        return Err(io::Error::other(format!("CoCreateGuid failed: {hr:#x}")));
    }
    let name = OsString::from(format!(
        r"Local\ned-copy-{:08x}{:04x}{:04x}{:016x}",
        guid.data1,
        guid.data2,
        guid.data3,
        u64::from_be_bytes(guid.data4)
    ));
    let job = crate::ipc::windows::copy_job(&name)?;
    let args = uac_args(name, from, to, result, mode);
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let process = start_helper(verb, program, &args).map_err(|err| {
        if err.raw_os_error() == Some(ERROR_CANCELLED.cast_signed()) {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the administrator's consent was declined",
            )
        } else {
            err
        }
    })?;
    // A write must finish once the helper can have truncated the file.
    if matches!(mode, CopyMode::Read(_)) {
        // Closing the last job handle ends an assigned helper. A late helper fails to join.
        loop {
            if cancel.is_cancelled() {
                drop(job);
                // SAFETY: the helper handle stays open until its staged files are no longer in use.
                unsafe {
                    WaitForSingleObject(process.as_raw_handle(), INFINITE);
                }
                return Err(io::ErrorKind::Interrupted.into());
            }
            // SAFETY: process owns the handle throughout the wait.
            match unsafe { WaitForSingleObject(process.as_raw_handle(), 50) } {
                WAIT_OBJECT_0 => break,
                windows_sys::Win32::Foundation::WAIT_TIMEOUT => {}
                _ => return Err(io::Error::last_os_error()),
            }
        }
    }
    let mut status = 0;
    // SAFETY: the owned process handle remains open through both calls.
    let ended = unsafe {
        WaitForSingleObject(process.as_raw_handle(), INFINITE) == WAIT_OBJECT_0
            && GetExitCodeProcess(process.as_raw_handle(), &raw mut status) != 0
    };
    if !ended {
        return Err(io::Error::last_os_error());
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ned_exe() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let candidate = exe.parent()?.parent()?.join("ned.exe");
        let found = candidate.is_file().then_some(candidate);
        if found.is_none() {
            eprintln!("skipped: no ned.exe built beside the tests (cargo build -p ned)");
        }
        found
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-uac-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_cancelled_read_or_write_starts_no_helper() {
        let cancel = CancelToken::detached();
        cancel.cancel();
        let missing = Path::new(r"C:\no-copy-helper\ned.exe");
        assert_eq!(
            read_elevated(missing, missing, 1, "open", &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        let save = RootSave {
            prior_len: None,
            expect: crate::fs::Expect::Absent,
            copies: None,
        };
        assert_eq!(
            write_elevated(missing, missing, b"x", &save, "open", &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[test]
    fn a_held_staged_file_refuses_other_writers() {
        let (staged, held) = Staged::new(FILE_SHARE_READ).unwrap();
        let file = staged.file.clone();
        assert!(File::open(&file).is_ok(), "the helper reads it");
        assert!(
            std::fs::OpenOptions::new().write(true).open(&file).is_err(),
            "nobody writes it"
        );
        assert!(
            std::fs::rename(&file, file.with_extension("other")).is_err(),
            "nor moves it away"
        );
        assert!(std::fs::remove_file(&file).is_err(), "nor removes it");
        assert!(staged.result.is_file(), "the result file is made with it");
        drop(held);
        let result = staged.result.clone();
        drop(staged);
        assert!(!file.exists() && !result.exists(), "both removed");
    }

    /// Manual UAC test. `NED_UAC_FILE` must be readable but write-protected for the user.
    /// Approving the administrator prompt overwrites it.
    #[test]
    #[ignore = "shows the UAC prompt: run by hand on the desktop"]
    fn a_write_as_administrator_asks_for_consent() {
        let path = PathBuf::from(std::env::var_os("NED_UAC_FILE").expect("NED_UAC_FILE names the file"));
        let ned = ned_exe().expect("ned.exe is built");
        let text = format!(
            "written as administrator by ned's test {}\r\n",
            std::process::id()
        );
        let copies = scratch("consent-copies");
        let save = RootSave {
            prior_len: None,
            expect: crate::fs::Expect::Any,
            copies: Some(copies.clone()),
        };
        write_elevated(&ned, &path, text.as_bytes(), &save, RUNAS, &CancelToken::never())
            .expect("consent given and the file written");
        let _ = std::fs::remove_dir_all(copies);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(
            read_elevated(&ned, &path, 1 << 20, RUNAS, &CancelToken::never()).unwrap(),
            text.as_bytes()
        );
    }
}
