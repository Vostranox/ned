// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! cmd cannot start in a UNC directory. Map the share ourselves because killing the job
//! skips `pushd` cleanup and would leak the drive letter for the rest of the logon session.
//! Release only mappings ned created, never the user's drives.

use std::io;
use std::path::{Path, PathBuf};

/// Release the last lease on `ned-spawn` to avoid racing a new mapping.
#[derive(Debug)]
pub(crate) struct Lease {
    key: String,
}

impl Drop for Lease {
    fn drop(&mut self) {
        super::spawner::release_share(std::mem::take(&mut self.key));
    }
}

/// Expects a UNC folder with backslashes and no trailing separator.
pub(crate) fn lease(folder: &str) -> io::Result<(Lease, PathBuf)> {
    let (root, rest) = split_share(folder).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{folder} is no network folder"),
        )
    })?;
    let letter = imp::hold(root)?;
    let lease = Lease { key: root_key(root) };
    Ok((lease, drive_path(letter, rest)))
}

pub(crate) fn release(key: &str) {
    imp::release(key);
}

/// Stops new mappings and returns the remaining letters at editor exit.
/// The caller can stop waiting when its exit budget runs out.
pub async fn release_all() {
    #[cfg(windows)]
    imp::release_all().await;
}

/// Converts a job's drive path to its share path without calling a network provider.
/// While a letter is free it still names the share ned gave back, for output read after exit.
pub fn share_path(path: &Path) -> Option<PathBuf> {
    share_path_with(path, |_| None)
}

/// Like [`share_path`], also checking drives mapped to WSL outside ned. Call on a worker only.
/// A user can reassign a letter between any two reports, even without us seeing it free.
pub fn share_path_blocking(path: &Path) -> Option<PathBuf> {
    share_path_with(path, imp::remote_drive)
}

pub async fn link_path(rt: &tokio::runtime::Handle, path: &Path) -> Option<PathBuf> {
    if !cfg!(windows) || drive_of(&path.to_string_lossy()).is_none() {
        return None;
    }
    let path = path.to_owned();
    rt.spawn_blocking(move || share_path_blocking(&path)).await.ok()?
}

fn share_path_with(path: &Path, lookup: impl FnOnce(u8) -> Option<String>) -> Option<PathBuf> {
    let text = path.to_string_lossy();
    let (letter, rest) = drive_of(&text)?;
    let root = imp::share_of(letter)
        .or_else(|| lookup(letter).filter(|root| crate::remote::wsl::share_name(root).is_some()))?;
    let rest = rest.trim_matches(['\\', '/']).replace('/', "\\");
    Some(PathBuf::from(if rest.is_empty() {
        root
    } else {
        format!("{root}\\{rest}")
    }))
}

fn split_share(folder: &str) -> Option<(&str, &str)> {
    let after = folder.strip_prefix(r"\\")?;
    let server = after.find('\\')?;
    let share_end = after[server + 1..]
        .find('\\')
        .map_or(after.len(), |at| server + 1 + at);
    if share_end == server + 1 {
        return None;
    }
    let root = &folder[..2 + share_end];
    let rest = after[share_end..].trim_start_matches('\\');
    Some((root, rest))
}

/// Windows compares share names without regard to case.
fn root_key(root: &str) -> String {
    root.to_lowercase()
}

fn drive_path(letter: u8, rest: &str) -> PathBuf {
    PathBuf::from(format!("{}:\\{rest}", char::from(letter)))
}

fn drive_of(text: &str) -> Option<(u8, &str)> {
    let bytes = text.as_bytes();
    let (&letter, after) = bytes.split_first()?;
    if !letter.is_ascii_alphabetic() || after.first() != Some(&b':') {
        return None;
    }
    let rest = &text[2..];
    if !(rest.is_empty() || rest.starts_with(['\\', '/'])) {
        return None;
    }
    Some((letter.to_ascii_uppercase(), rest))
}

#[test]
fn each_report_uses_the_current_external_drive() {
    let path = Path::new(r"A:\src\x.c");
    let lookup = |root: &str| share_path_with(path, |_| Some(root.to_owned()));
    let first = lookup(r"\\wsl.localhost\Debian");
    assert_eq!(first, Some(PathBuf::from(r"\\wsl.localhost\Debian\src\x.c")));
    assert_eq!(
        lookup(r"\\wsl$\Ubuntu"),
        Some(PathBuf::from(r"\\wsl$\Ubuntu\src\x.c"))
    );
    assert_eq!(share_path_with(path, |_| None), None);
    assert_eq!(lookup(r"\\server\share"), None);
}

#[cfg(windows)]
#[allow(unsafe_code, reason = "WNetAddConnection2W and its kin have no safe wrapper")]
mod imp {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::io::OwnedHandle;

    use parking_lot::Mutex;
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_ASSIGNED, ERROR_DEVICE_ALREADY_REMEMBERED, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::WNet::{
        NETRESOURCEW, RESOURCETYPE_DISK, WNetAddConnection2W, WNetCancelConnection2W, WNetGetConnectionW,
    };
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;

    use super::root_key;
    use crate::ipc::windows::{try_named_lock, wide};

    struct Mapping {
        key: String,
        letter: u8,
        /// Held from before the connection until after the disconnect. None for a user's drive.
        reservation: Option<OwnedHandle>,
        holds: usize,
    }

    struct Table {
        held: Vec<Mapping>,
        closing: bool,
        /// Only the spawner connects or releases a letter during normal operation.
        changing: bool,
    }

    static TABLE: Mutex<Table> = Mutex::new(Table {
        held: Vec::new(),
        closing: false,
        changing: false,
    });
    static CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

    /// Keep a held root visible until Windows finishes disconnecting.
    enum Root {
        Held(String),
        Released(String),
    }

    static PATHS: Mutex<[Option<Root>; 26]> = Mutex::new([const { None }; 26]);

    fn index(letter: u8) -> usize {
        usize::from(letter - b'A')
    }

    pub(super) fn hold(root: &str) -> io::Result<u8> {
        let key = root_key(root);
        let mut table = TABLE.lock();
        if table.closing {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if let Some(mapping) = table.held.iter_mut().find(|m| m.key == key) {
            mapping.holds += 1;
            return Ok(mapping.letter);
        }
        table.changing = true;
        drop(table);
        let connection = match letter_of(&key) {
            Some(letter) => Ok((letter, None)),
            None => map(root).map(|(letter, guard)| (letter, Some(guard))),
        };
        let mut table = TABLE.lock();
        if table.closing {
            drop(table);
            if let Ok((letter, Some(_guard))) = connection {
                cancel(letter);
            }
            finish_change();
            return Err(io::ErrorKind::Interrupted.into());
        }
        table.changing = false;
        let (letter, reservation) = connection?;
        table.held.push(Mapping {
            key,
            letter,
            reservation,
            holds: 1,
        });
        PATHS.lock()[index(letter)] = Some(Root::Held(root.to_owned()));
        Ok(letter)
    }

    pub(super) fn release(key: &str) {
        let mut table = TABLE.lock();
        let Some(at) = table.held.iter().position(|m| m.key == key) else {
            return;
        };
        table.held[at].holds -= 1;
        if table.held[at].holds != 0 {
            return;
        }
        let mapping = table.held.swap_remove(at);
        table.changing = true;
        drop(table);
        give_back(mapping);
        finish_change();
    }

    fn finish_change() {
        let mut table = TABLE.lock();
        table.changing = false;
        if table.closing {
            CHANGED.notify_one();
        }
    }

    pub(super) async fn release_all() {
        let mappings = {
            let mut table = TABLE.lock();
            table.closing = true;
            std::mem::take(&mut table.held)
        };
        if !mappings.is_empty() {
            // A spawn ahead of the last release may itself be waiting on a network folder.
            let (done, wait) = tokio::sync::oneshot::channel();
            if let Err(err) = ned_base::spawn_named("ned-share-close".into(), ned_base::Role::Io, move || {
                for mapping in mappings {
                    give_back(mapping);
                }
                let _ = done.send(());
            }) {
                tracing::warn!(target: "ned_platform", %err, "cannot start drive cleanup");
            }
            let _ = wait.await;
        }
        while TABLE.lock().changing {
            CHANGED.notified().await;
        }
    }

    fn give_back(mapping: Mapping) {
        let owned = mapping.reservation.is_some();
        if owned {
            cancel(mapping.letter);
        }
        let path = &mut PATHS.lock()[index(mapping.letter)];
        let old = path.take();
        if owned && let Some(Root::Held(root)) = old {
            *path = Some(Root::Released(root));
        }
    }

    pub(super) fn share_of(letter: u8) -> Option<String> {
        let path = &mut PATHS.lock()[index(letter)];
        match path.as_ref()? {
            Root::Held(root) => Some(root.clone()),
            Root::Released(root) => {
                // SAFETY: GetLogicalDrives reads the local drive mask. Zero means failure.
                let drives = unsafe { GetLogicalDrives() };
                if drives & (1 << index(letter)) != 0 {
                    *path = None;
                    return None;
                }
                (drives != 0).then(|| root.clone())
            }
        }
    }

    /// A letter reserved by any ned in this session cannot be borrowed as a user's drive.
    /// Reserve it before looking up the connection so its owner cannot disconnect in between.
    fn reserve(letter: u8) -> Option<OwnedHandle> {
        let name = format!(r"Local\ned.share.{}", char::from(letter));
        try_named_lock(OsStr::new(&name)).ok()
    }

    pub(super) fn letter_of(key: &str) -> Option<u8> {
        // SAFETY: no arguments.
        let drives = unsafe { GetLogicalDrives() };
        (b'A'..=b'Z')
            .filter(|letter| drives & (1 << (letter - b'A')) != 0)
            .find(|&letter| {
                let Some(_guard) = reserve(letter) else {
                    return false;
                };
                remote_drive(letter).is_some_and(|root| root_key(&root) == key)
            })
    }

    pub(super) fn remote_drive(letter: u8) -> Option<String> {
        let root = wide(OsStr::new(&format!("{}:\\", char::from(letter))));
        // SAFETY: `root` is NUL-terminated.
        if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_REMOTE {
            return None;
        }
        let local = drive_name(letter);
        let mut buf = vec![0u16; 1024];
        let mut len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: `local` is NUL-terminated; `buf` holds `len` units.
        let err = unsafe { WNetGetConnectionW(local.as_ptr(), buf.as_mut_ptr(), &raw mut len) };
        if err != NO_ERROR {
            return None;
        }
        let end = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }

    /// Keep the mapping local to the logon session by omitting `CONNECT_UPDATE_PROFILE`.
    fn map(root: &str) -> io::Result<(u8, OwnedHandle)> {
        // SAFETY: no arguments.
        let used = unsafe { GetLogicalDrives() };
        let mut remote = wide(OsStr::new(root));
        // Match cmd's `pushd`, which starts at Z and works backwards.
        for letter in (b'D'..=b'Z').rev().filter(|l| used & (1 << (l - b'A')) == 0) {
            if TABLE.lock().closing {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let Some(guard) = reserve(letter) else {
                continue;
            };
            let mut local = drive_name(letter);
            let resource = NETRESOURCEW {
                dwType: RESOURCETYPE_DISK,
                lpLocalName: local.as_mut_ptr(),
                lpRemoteName: remote.as_mut_ptr(),
                ..NETRESOURCEW::default()
            };
            // SAFETY: the names are NUL-terminated and outlive the call; no password, no user name.
            let err =
                unsafe { WNetAddConnection2W(&raw const resource, std::ptr::null(), std::ptr::null(), 0) };
            match err {
                NO_ERROR => return Ok((letter, guard)),
                // Taken meanwhile, or remembered for a connection that is not up: the next one.
                ERROR_ALREADY_ASSIGNED | ERROR_DEVICE_ALREADY_REMEMBERED => {}
                err => {
                    return Err(io::Error::from_raw_os_error(
                        i32::try_from(err).unwrap_or(i32::MAX),
                    ));
                }
            }
        }
        Err(io::Error::other("no drive letter is free"))
    }

    /// Disconnects drive `letter` even if a process still has a folder on it open. A job can outlive
    /// the wait at shutdown.
    fn cancel(letter: u8) {
        let local = drive_name(letter);
        // SAFETY: `local` is NUL-terminated.
        let err = unsafe { WNetCancelConnection2W(local.as_ptr(), 0, 1) };
        if err != NO_ERROR {
            tracing::warn!(target: "ned_platform", letter = %char::from(letter), err, "cannot give back the drive letter of a network folder");
        }
    }

    #[cfg(test)]
    pub(super) fn mapped(letter: u8) -> bool {
        TABLE
            .lock()
            .held
            .iter()
            .any(|m| m.letter == letter && m.reservation.is_some())
    }

    #[cfg(test)]
    pub(super) fn check_external_drive(root: &str) {
        let (letter, _reservation) = map(root).expect("a temporary external drive");
        let path = super::drive_path(letter, r"tmp\x.c");
        let cached = super::share_path(&path);
        let resolved = super::share_path_blocking(&path);
        cancel(letter);
        assert_eq!(cached, None);
        assert_eq!(resolved, Some(std::path::Path::new(root).join(r"tmp\x.c")));
        assert_eq!(super::share_path(&path), None, "the old lease was superseded");
    }

    fn drive_name(letter: u8) -> Vec<u16> {
        wide(OsStr::new(&format!("{}:", char::from(letter))))
    }

    #[test]
    fn a_local_path_does_not_wait_for_the_mapping_table() {
        let table = TABLE.lock();
        let (sent, received) = std::sync::mpsc::channel();
        let lookup = std::thread::spawn(move || sent.send(share_of(b'C')));
        let result = received.recv_timeout(std::time::Duration::from_secs(5));
        drop(table);
        lookup.join().unwrap().unwrap();
        assert!(result.is_ok(), "the core waited for the spawner");
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io;

    pub(super) fn hold(_root: &str) -> io::Result<u8> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "drive letters are Windows' own",
        ))
    }

    pub(super) fn release(_key: &str) {}

    pub(super) fn remote_drive(_letter: u8) -> Option<String> {
        None
    }

    pub(super) fn share_of(_letter: u8) -> Option<String> {
        None
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_mapped_letter_is_given_back_with_its_last_hold() {
        let Some(distro) = std::env::var("NED_TEST_WSL_DISTRO")
            .ok()
            .filter(|d| !d.is_empty())
        else {
            eprintln!("skipped: NED_TEST_WSL_DISTRO names no distribution");
            return;
        };
        let root = format!(r"\\wsl.localhost\{distro}");
        // The share answers while the distribution runs: a session over ssh does not start it.
        let mut running = std::process::Command::new("wsl.exe");
        running.args(["-d", &distro, "--exec", "sleep", "60"]);
        struct Running(std::process::Child);
        impl Drop for Running {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let _running = Running(ned_base::spawn_lock::spawn(&mut running).expect("wsl.exe"));
        struct Hold(String);
        impl Drop for Hold {
            fn drop(&mut self) {
                release(&self.0)
            }
        }
        for _ in 0..80 {
            if Path::new(&format!(r"{root}\tmp")).is_dir() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        assert!(
            Path::new(&format!(r"{root}\tmp")).is_dir(),
            "WSL share did not become ready"
        );
        let letter = imp::hold(&root).expect("a letter");
        let first = Hold(root_key(&root));
        let dir = drive_path(letter, "tmp");
        assert!(dir.is_dir(), "{} is the folder", dir.display());
        let again = imp::hold(&root.to_uppercase()).expect("a letter");
        let second = Hold(root_key(&root));
        assert_eq!(again, letter, "one letter per share");
        assert_eq!(
            share_path(&dir.join("x.c")),
            Some(PathBuf::from(format!(r"{root}\tmp\x.c"))),
            "the letter's path as the share names it"
        );
        let mapped = imp::mapped(letter);
        if mapped {
            assert_ne!(
                imp::letter_of(&root_key(&root)),
                Some(letter),
                "another editor cannot borrow this temporary drive"
            );
        }
        drop(first);
        assert!(drive_path(letter, "").exists(), "another job still holds it");
        drop(second);
        if mapped {
            assert!(!drive_path(letter, "").exists(), "the letter is gone");
            assert_eq!(
                share_path(&dir.join("x.c")),
                Some(PathBuf::from(format!(r"{root}\tmp\x.c"))),
                "output read after the job ended still leads to the share"
            );
            #[cfg(feature = "test-hooks")]
            let _pause = crate::proc::Spawner::global().unwrap().pause();
            imp::check_external_drive(&root);
        }
        let letter = imp::hold(&root).expect("a drive held at exit");
        let _at_exit = Hold(root_key(&root));
        super::super::spawner::check_share_spawns(Path::new(&format!(r"{root}\tmp")));
        let mapped = imp::mapped(letter);
        #[cfg(feature = "test-hooks")]
        let _pause = crate::proc::Spawner::global().unwrap().pause();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async { tokio::time::timeout(std::time::Duration::from_secs(5), release_all()).await })
            .expect("cleanup runs independently of the spawner");
        assert_eq!(drive_path(letter, "").exists(), !mapped);
        if mapped {
            let source = drive_path(letter, r"tmp\My Project\src\main.cpp");
            assert_eq!(
                rt.block_on(link_path(rt.handle(), &source)),
                Some(PathBuf::from(format!(r"{root}\tmp\My Project\src\main.cpp")))
            );
        }
        assert_eq!(imp::hold(&root).unwrap_err().kind(), io::ErrorKind::Interrupted);
    }
}
