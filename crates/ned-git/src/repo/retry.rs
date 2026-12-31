// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `LC_ALL` can override `LC_MESSAGES=C` and hide Git's English lock diagnostics.
//! Only use exit 128 with a local `index.lock` when the English prefixes are missing.
//! Many unrelated failures also exit with 128.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use super::RepoPaths;

const LOCK_NAMES: [&str; 3] = ["index.lock", "HEAD.lock", "config.lock"];
const MODULES: u8 = 1 << LOCK_NAMES.len();

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DirLocks {
    absent: u8,
    modified: [Option<SystemTime>; LOCK_NAMES.len()],
}

impl DirLocks {
    fn from_mask(absent: u8) -> Self {
        Self {
            absent,
            ..Self::default()
        }
    }

    fn capture(dir: &Path) -> Self {
        let mut locks = Self::default();
        for (i, name) in LOCK_NAMES.into_iter().chain(["modules"]).enumerate() {
            match dir.join(name).symlink_metadata() {
                Ok(meta) if i < LOCK_NAMES.len() && meta.is_file() => {
                    locks.modified[i] = meta.modified().ok()
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => locks.absent |= 1 << i,
                _ => {}
            }
        }
        locks
    }

    fn changed(&self, i: usize, meta: &std::fs::Metadata, began: SystemTime) -> bool {
        if self.absent & (1 << i) != 0 {
            return true;
        }
        // Inside an existing modules tree we have no per-file snapshot.
        let touched = meta.modified().is_ok_and(|now| match self.modified[i] {
            Some(old) => now != old,
            None => now >= began,
        });
        touched || meta.created().is_ok_and(|time| time >= began)
    }
}

/// A new lock can predate the write by one filesystem tick. Record missing names and
/// modification times before writing. Walk the module tree only on a stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockSnapshot {
    pub(crate) began: SystemTime,
    git: DirLocks,
    common: DirLocks,
}

impl LockSnapshot {
    pub(super) fn start() -> Self {
        Self {
            began: SystemTime::now(),
            git: DirLocks::default(),
            common: DirLocks::default(),
        }
    }

    pub(super) fn capture(mut self, paths: &super::RepoPaths) -> Self {
        self.git = DirLocks::capture(&paths.git_dir);
        if paths.common_dir != paths.git_dir {
            self.common = DirLocks::capture(&paths.common_dir);
        }
        self
    }

    pub(crate) fn encode(self) -> Option<Vec<u8>> {
        fn nanos(time: SystemTime) -> Option<u64> {
            u64::try_from(time.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos()).ok()
        }
        let mut bytes = nanos(self.began)?.to_le_bytes().to_vec();
        bytes.extend([self.git.absent, self.common.absent]);
        // Only pre-existing locks add a slot byte and an eight-byte modification time.
        let times = self.git.modified.into_iter().chain(self.common.modified);
        for (i, time) in times.enumerate() {
            if let Some(stamp) = time.and_then(nanos) {
                bytes.push(i as u8);
                bytes.extend(stamp.to_le_bytes());
            }
        }
        Some(bytes)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        fn time(bytes: &[u8]) -> Option<SystemTime> {
            let nanos = u64::from_le_bytes(bytes.try_into().ok()?);
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_nanos(nanos))
        }
        let (began, rest) = bytes.split_first_chunk::<8>()?;
        let [git_absent, common_absent, stamps @ ..] = rest else {
            return None;
        };
        let mut git = DirLocks::from_mask(*git_absent);
        let mut common = DirLocks::from_mask(*common_absent);
        for stamp in stamps.chunks(9) {
            let (&i, bytes) = stamp.split_first()?;
            let mut times = git.modified.iter_mut().chain(&mut common.modified);
            *times.nth(usize::from(i))? = Some(time(bytes)?);
        }
        Some(Self {
            began: time(began)?,
            git,
            common,
        })
    }
}

/// A reused filename can retain an older creation time on Windows. A concurrent external Git
/// could still own a new lock, so never unlink one or say that it is safe to do so unconditionally.
pub(crate) fn leftover_locks(paths: &super::RepoPaths, before: LockSnapshot) -> Option<Arc<str>> {
    let mut found = Vec::new();
    let mut check = |dir: &Path, prior: &DirLocks| {
        for (i, name) in LOCK_NAMES.iter().enumerate() {
            let file = dir.join(name);
            if let Ok(meta) = file.symlink_metadata()
                && meta.is_file()
                && prior.changed(i, &meta, before.began)
            {
                found.push(file.display().to_string());
            }
        }
    };
    let mut pending = Vec::new();
    let mut root = |dir: &Path, prior: &DirLocks| {
        check(dir, prior);
        // A new modules directory cannot contain any of the old locks.
        let absent = if prior.absent & MODULES != 0 { u8::MAX } else { 0 };
        pending.push((dir.join("modules"), absent));
    };
    root(&paths.git_dir, &before.git);
    if paths.common_dir != paths.git_dir {
        root(&paths.common_dir, &before.common);
    }
    // Module names can have slashes. Once inside a git directory descend only into its modules.
    while let Some((root, absent)) = pending.pop() {
        if !root.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let prior = DirLocks::from_mask(absent);
        for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
            if !entry.file_type().is_ok_and(|ty| ty.is_dir()) {
                continue;
            }
            let dir = entry.path();
            check(&dir, &prior);
            let next = if dir.join("HEAD").exists() || dir.join("objects").is_dir() {
                dir.join("modules")
            } else {
                dir
            };
            pending.push((next, absent));
        }
    }
    (!found.is_empty()).then(|| format!(
        "possible stale Git lock after stop: {}. Once no Git process is using it, delete the listed lock file(s) and retry.",
        found.join(", ")
    ).into())
}

pub const LOCK_RETRY: Duration = Duration::from_secs(5);

const FIRST_PAUSE: Duration = Duration::from_millis(50);
const LONGEST_PAUSE: Duration = Duration::from_millis(800);

pub(crate) fn contended_lock(stderr: &[u8], code: Option<i32>, paths: &RepoPaths) -> Option<PathBuf> {
    let text = String::from_utf8_lossy(stderr);
    if let Some(lock) = unable_to_create(&text).or_else(|| config_lock(&text)) {
        // Git prints absolute paths as seen on the host.
        let host_git = ned_platform::fs::ssh::RemoteName::parse(&paths.git_dir);
        let git_dir = host_git.as_ref().map_or(paths.git_dir.as_path(), |n| n.path());
        // A hook can run git in another repository. Never replay the parent write for its lock.
        if let Ok(relative) = lock.strip_prefix(git_dir).or_else(|_| lock.strip_prefix(".git")) {
            return (!relative.starts_with("modules")
                && (relative.starts_with("refs") || relative.components().count() == 1))
                .then_some(lock);
        }
        // The primary worktree's HEAD and index belong to it alone.
        let host_common = ned_platform::fs::ssh::RemoteName::parse(&paths.common_dir);
        let common_dir = host_common
            .as_ref()
            .map_or(paths.common_dir.as_path(), |n| n.path());
        let shared = lock.strip_prefix(common_dir).ok()?;
        return (shared.starts_with("refs")
            || shared == Path::new("packed-refs.lock")
            || shared == Path::new("config.lock"))
        .then_some(lock);
    }
    let index_lock = paths.git_dir.join("index.lock");
    (code == Some(128)
        && !in_english(&text)
        && !crate::remote::is_remote(&paths.git_dir)
        && index_lock.exists())
    .then_some(index_lock)
}

fn in_english(text: &str) -> bool {
    text.lines()
        .any(|line| line.starts_with("fatal: ") || line.starts_with("error: "))
}

fn unable_to_create(text: &str) -> Option<PathBuf> {
    let start = text.find("Unable to create '")? + "Unable to create '".len();
    let rest = &text[start..];
    let end = rest.find("': File exists")?;
    Some(PathBuf::from(&rest[..end]))
}

fn config_lock(text: &str) -> Option<PathBuf> {
    let start = text.find("could not lock config file ")? + "could not lock config file ".len();
    let rest = &text[start..];
    let end = rest.find(": File exists")?;
    Some(PathBuf::from(format!("{}.lock", &rest[..end])))
}

/// The retry limit counts only the pauses between attempts.
#[derive(Clone, Debug)]
pub(crate) struct Backoff {
    limit: Duration,
    waited: Duration,
    next: Duration,
}

impl Backoff {
    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            waited: Duration::ZERO,
            next: FIRST_PAUSE,
        }
    }

    pub fn waited(&self) -> Duration {
        self.waited
    }
}

impl Iterator for Backoff {
    type Item = Duration;

    fn next(&mut self) -> Option<Duration> {
        let left = self.limit.saturating_sub(self.waited);
        if left.is_zero() {
            return None;
        }
        let pause = self.next.min(left);
        self.waited += pause;
        self.next = (self.next * 2).min(LONGEST_PAUSE);
        Some(pause)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_locks_can_have_timestamps_before_the_write_started() {
        let root = ned_platform::test_tools::Scratch::new("git-locks").unwrap();
        let paths = crate::RepoPaths {
            worktree: root.to_path_buf(),
            git_dir: root.join("linked"),
            common_dir: root.join("common"),
        };
        std::fs::create_dir(&paths.git_dir).unwrap();
        std::fs::create_dir(&paths.common_dir).unwrap();
        std::fs::write(paths.git_dir.join("HEAD.lock"), "").unwrap();
        std::fs::write(paths.common_dir.join("index.lock"), "").unwrap();
        let reused = paths.git_dir.join("config.lock");
        std::fs::write(&reused, "").unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        ned_platform::test_tools::set_modified(&reused, old).unwrap();
        let existing = paths.git_dir.join("modules/existing");
        std::fs::create_dir_all(&existing).unwrap();
        std::fs::write(existing.join("HEAD.lock"), "").unwrap();
        let mut before = LockSnapshot::start().capture(&paths);
        let index = paths.git_dir.join("index.lock");
        let config = paths.common_dir.join("config.lock");
        std::fs::write(&index, "").unwrap();
        std::fs::write(&config, "").unwrap();
        ned_platform::test_tools::set_modified(&reused, old + Duration::from_secs(10)).unwrap();
        let mut nested = paths.common_dir.clone();
        nested.extend(["modules", "sub", "modules", "inner"]);
        std::fs::create_dir_all(&nested).unwrap();
        let nested = nested.join("index.lock");
        std::fs::write(&nested, "").unwrap();
        // Model a filesystem that stamps new files at the previous clock tick.
        before.began = SystemTime::now() + Duration::from_millis(1);
        let saved = LockSnapshot::decode(&before.encode().unwrap()).unwrap();
        assert_eq!(saved, before);
        let advice = leftover_locks(&paths, saved).unwrap();
        assert!(advice.contains(&index.display().to_string()));
        assert!(advice.contains(&config.display().to_string()));
        assert!(advice.contains(&reused.display().to_string()), "{advice}");
        assert!(advice.contains(&nested.display().to_string()), "{advice}");
        assert!(!advice.contains(&paths.common_dir.join("index.lock").display().to_string()));
        assert!(!advice.contains("HEAD.lock"));
    }

    #[test]
    fn git_lock_messages_name_their_lock() {
        let mut paths = RepoPaths {
            worktree: "/w".into(),
            git_dir: "/w/.git".into(),
            common_dir: "/w/.git".into(),
        };
        let index =
            b"fatal: Unable to create '/w/.git/index.lock': File exists.\n\nAnother git process seems...";
        assert_eq!(
            contended_lock(index, Some(128), &paths),
            Some(PathBuf::from("/w/.git/index.lock"))
        );
        let reference = b"error: cannot lock ref 'refs/heads/main': Unable to create '/w/.git/refs/heads/main.lock': File exists.";
        assert_eq!(
            contended_lock(reference, Some(1), &paths),
            Some(PathBuf::from("/w/.git/refs/heads/main.lock"))
        );
        let config = b"error: could not lock config file .git/config: File exists";
        assert_eq!(
            contended_lock(config, Some(255), &paths),
            Some(PathBuf::from(".git/config.lock"))
        );
        assert_eq!(
            contended_lock(b"error: patch failed: a.txt:1", Some(1), &paths),
            None
        );
        paths.git_dir = paths.common_dir.join("worktrees/topic");
        assert_eq!(contended_lock(index, Some(128), &paths), None);
        let head = b"fatal: Unable to create '/w/.git/HEAD.lock': File exists.";
        assert_eq!(contended_lock(head, Some(128), &paths), None);
        assert_eq!(
            contended_lock(reference, Some(1), &paths),
            Some(PathBuf::from("/w/.git/refs/heads/main.lock"))
        );
        let packed = b"error: could not delete reference refs/heads/topic: Unable to create '/w/.git/packed-refs.lock': File exists.";
        assert_eq!(
            contended_lock(packed, Some(1), &paths),
            Some("/w/.git/packed-refs.lock".into())
        );
        let shared = b"error: could not lock config file /w/.git/config: File exists";
        assert_eq!(
            contended_lock(shared, Some(255), &paths),
            Some("/w/.git/config.lock".into())
        );
        let other = b"fatal: Unable to create '/w/.git/worktrees/other/HEAD.lock': File exists.";
        assert_eq!(contended_lock(other, Some(128), &paths), None);
        paths.git_dir = "/ssh:host:/w/.git/worktrees/topic".into();
        paths.common_dir = "/ssh:host:/w/.git".into();
        assert_eq!(
            contended_lock(shared, Some(255), &paths),
            Some("/w/.git/config.lock".into())
        );
        assert_eq!(
            contended_lock(reference, Some(1), &paths),
            Some("/w/.git/refs/heads/main.lock".into())
        );
        assert_eq!(contended_lock(other, Some(128), &paths), None);
        assert_eq!(contended_lock(index, Some(128), &paths), None);
        let unrelated = b"fatal: Unable to create '/else/.git/refs/heads/topic.lock': File exists.";
        assert_eq!(contended_lock(unrelated, Some(128), &paths), None);
    }

    #[test]
    fn an_english_failure_is_no_contention_by_its_exit_code() {
        let git_dir = std::env::temp_dir().join(format!("ned-retry-{}", std::process::id()));
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("index.lock"), "").unwrap();
        let paths = RepoPaths {
            worktree: git_dir.clone(),
            git_dir: git_dir.clone(),
            common_dir: git_dir.clone(),
        };
        let unknown = b"fatal: ambiguous argument 'nosuchrev': unknown revision or path";
        assert_eq!(contended_lock(unknown, Some(128), &paths), None);
        let translated = b"schwerwiegend: Konnte nicht erstellen: Datei existiert bereits.";
        assert_eq!(
            contended_lock(translated, Some(128), &paths),
            Some(git_dir.join("index.lock")),
            "a translated message falls back to the exit code"
        );
        std::fs::remove_dir_all(&git_dir).unwrap();
    }
}
