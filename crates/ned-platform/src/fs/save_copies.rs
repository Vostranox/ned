// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! In-place saves sync a private copy of the old bytes before writing and discard it only
//! after verifying the new bytes. The root save script must use the same names and `.path` format.
//! Names use `pathhash-dev-ino-ms-pid-start-counter`. The start token distinguishes reused PIDs.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::vfs::FileId;
use super::{atomic, ops};
use crate::dirs;

pub fn dir(state: &Path) -> PathBuf {
    state.join("save-copies")
}

const ABOUT: &str = "path";

const TOLD: &str = "told";

pub(super) fn name(path: &Path, id: Option<FileId>) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let hash = hash_of(path);
    let FileId { dev, ino } = id.unwrap_or(FileId { dev: 0, ino: 0 });
    let (ms, pid) = (milliseconds(SystemTime::now()), std::process::id());
    let start = start_of(pid).unwrap_or(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{hash}-{dev}-{ino}-{ms}-{pid}-{start:x}-{n}")
}

fn hash_of(path: &Path) -> String {
    let hash = xxhash_rust::xxh3::xxh3_64(path.as_os_str().as_encoded_bytes());
    format!("{hash:016x}")
}

fn start_of(pid: u32) -> Option<u64> {
    let start = crate::proc::inspector().start_token(pid)?;
    // Linux can reuse both PID and start time after a reboot.
    #[cfg(target_os = "linux")]
    let start = {
        let boot = fs::read("/proc/sys/kernel/random/boot_id").unwrap_or_default();
        xxhash_rust::xxh3::xxh3_64_with_seed(&boot, start)
    };
    Some(start)
}

fn milliseconds(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()
}

/// The `.path` file holds milliseconds, `dev:ino`, then the raw path, which can contain newlines.
fn about(referent: &Path, id: FileId) -> Vec<u8> {
    let mut text = format!("{}\n{}:{}\n", milliseconds(SystemTime::now()), id.dev, id.ino).into_bytes();
    text.extend_from_slice(referent.as_os_str().as_encoded_bytes());
    text
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

pub(super) struct SafetyCopy {
    path: PathBuf,
    /// How many bytes the file held.
    pub(super) held: u64,
}

impl SafetyCopy {
    /// Rewinds `file` and leaves it at EOF on success.
    pub(super) fn make(copies: &Path, referent: &Path, id: FileId, file: &mut File) -> io::Result<Self> {
        dirs::check_access(copies)?;
        ops::create_dir_all_mode(copies, 0o700)?;
        let name = name(referent, Some(id));
        let part = copies.join(format!(".{name}.part"));
        let copy = copies.join(name);
        let made = (|| {
            let mut out = atomic::create_new(&part, Some(0o600))?;
            file.rewind()?;
            let held = io::copy(file, &mut out)?;
            atomic::sync_to_disk(&out)?;
            // Windows renames no file that is open without sharing.
            drop(out);
            let mut note = atomic::create_new(&with_suffix(&copy, ABOUT), Some(0o600))?;
            note.write_all(&about(referent, id))?;
            atomic::sync_to_disk(&note)?;
            fs::rename(&part, &copy)?;
            atomic::sync_dir(copies)?;
            Ok(held)
        })();
        match made {
            Ok(held) => Ok(Self { path: copy, held }),
            Err(err) => {
                let _ = fs::remove_file(&part);
                discard(&copy);
                Err(err)
            }
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn discard(&self) {
        discard(&self.path);
    }
}

fn discard(copy: &Path) {
    let _ = fs::remove_file(copy);
    let _ = fs::remove_file(with_suffix(copy, ABOUT));
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftCopy {
    pub referent: PathBuf,
    /// The identity that finds the file under its other names. `None` once another file has the path.
    pub id: Option<FileId>,
    pub path: PathBuf,
}

/// Deletes entries older than `age` and reports unannounced copies from processes that ended.
pub fn left(copies: &Path, age: Duration) -> io::Result<Vec<LeftCopy>> {
    dirs::check_access(copies)?;
    let Some(entries) = super::if_present(fs::read_dir(copies))? else {
        return Ok(Vec::new());
    };
    let now = SystemTime::now();
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| now.duration_since(at).is_ok_and(|past| past > age));
        if old {
            let _ = fs::remove_file(&path);
            continue;
        }
        if path.extension().is_none_or(|ext| ext != ABOUT) {
            continue;
        }
        let copy = path.with_extension("");
        // The copy of a running ned belongs to a save under way, or to one whose failure named it.
        let ended = maker(&copy).is_some_and(|(pid, start)| start_of(pid) != Some(start));
        if ended
            && copy.is_file()
            && let Some((id, referent)) = about_in(&path)
        {
            found.push(LeftCopy {
                id: identity_now(&referent, id),
                referent,
                path: copy,
            });
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

/// A killed save helper cannot report the path of its copy.
pub fn left_since(copies: &Path, path: &Path, id: Option<FileId>, since: SystemTime) -> Option<PathBuf> {
    dirs::check_access(copies).ok()?;
    let (hash, since) = (hash_of(path), milliseconds(since));
    let made = |copy: &Path| {
        let name = copy.file_name()?.to_str()?;
        let at: u128 = name.rsplit('-').nth(3)?.parse().ok()?;
        (at >= since).then_some((at, name.starts_with(&hash)))
    };
    let of_file =
        |about: &Path| about_in(about).is_some_and(|(of, referent)| Some(of) == id || referent == path);
    fs::read_dir(copies)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|about| about.extension().is_some_and(|ext| ext == ABOUT))
        .filter_map(|about| {
            let copy = about.with_extension("");
            let (at, named) = made(&copy)?;
            ((named || of_file(&about)) && copy.is_file()).then_some((at, copy))
        })
        .max()
        .map(|(_, copy)| copy)
}

/// Remembers that the user was told of `copy`, which stays until it is old.
pub fn told(copy: &LeftCopy) -> io::Result<()> {
    dirs::check_access(&copy.path)?;
    fs::rename(with_suffix(&copy.path, ABOUT), with_suffix(&copy.path, TOLD))
}

/// The id and the start of the process that made `copy`, from its name.
fn maker(copy: &Path) -> Option<(u32, u64)> {
    let mut parts = copy.file_name()?.to_str()?.rsplit('-').skip(1);
    let start = u64::from_str_radix(parts.next()?, 16).ok()?;
    Some((parts.next()?.parse().ok()?, start))
}

fn about_in(about: &Path) -> Option<(FileId, PathBuf)> {
    let mut bytes = Vec::new();
    File::open(about).ok()?.read_to_end(&mut bytes).ok()?;
    let mut lines = bytes.splitn(3, |&b| b == b'\n').skip(1);
    let (dev, ino) = std::str::from_utf8(lines.next()?).ok()?.split_once(':')?;
    let id = FileId {
        dev: dev.parse().ok()?,
        ino: ino.parse().ok()?,
    };
    let path = lines.next()?;
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt as _;
        std::ffi::OsStr::from_bytes(path)
    };
    #[cfg(not(unix))]
    let path = std::str::from_utf8(path).ok()?;
    Some((id, PathBuf::from(path)))
}

fn identity_now(referent: &Path, id: FileId) -> Option<FileId> {
    let now = dirs::check_access(referent)
        .map_err(io::Error::from)
        .and_then(|()| super::local::path_id(referent));
    match now {
        // A device can have another number since the machine restarted.
        Ok(now) => now.filter(|now| now.ino == id.ino),
        // The file can still have its other names.
        Err(_) => Some(id),
    }
}
