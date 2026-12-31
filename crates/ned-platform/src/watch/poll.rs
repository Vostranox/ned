// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Polling compares snapshots, so a rename appears as a removal and a creation.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::sub::ChangeKind;
use crate::fs::local::{self, CreationId, stat_of};
use crate::fs::{FileKind, Owner, WinAttributes};

pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

const DISPLAYED: u32 = WinAttributes::READ_ONLY
    | WinAttributes::HIDDEN
    | WinAttributes::SYSTEM
    | WinAttributes::ARCHIVE
    | WinAttributes::REPARSE_POINT;

/// Compare the link itself even when its target changes or disappears.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    kind: FileKind,
    len: u64,
    mtime: Option<SystemTime>,
    id: Option<CreationId>,
    mode: u32,
    owner: Owner,
    windows: Option<WinAttributes>,
}

impl Entry {
    fn change_to(&self, newer: &Entry) -> Option<ChangeKind> {
        if (self.kind, self.len, self.mtime, self.id) != (newer.kind, newer.len, newer.mtime, newer.id) {
            return Some(ChangeKind::Modified);
        }
        (self.mode != newer.mode || self.owner != newer.owner || self.windows != newer.windows)
            .then_some(ChangeKind::Metadata)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Listing(HashMap<OsString, Entry>);

impl Listing {
    /// Keep the last good listing after a failed read.
    pub(super) fn read(dir: &Path) -> io::Result<Listing> {
        let mut entries = HashMap::new();
        for entry in fs::read_dir(dir)? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) if super::tree::missing(&err) => continue,
                Err(err) => return Err(err),
            };
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(err) if super::tree::missing(&err) => continue,
                Err(err) => return Err(err),
            };
            let stat = stat_of(&meta);
            let id = stat.id.map(|id| CreationId {
                id,
                created: if stat.kind == FileKind::Dir {
                    local::creation_time(&meta)
                } else {
                    None
                },
            });
            let mtime = stat.mtime;
            #[cfg(windows)]
            let (id, mtime) = if stat.kind == FileKind::Dir {
                match local::directory_info(&entry.path(), false) {
                    Ok((id, time)) => (Some(id), time),
                    Err(_) => (None, mtime),
                }
            } else {
                (id, mtime)
            };
            entries.insert(
                entry.file_name(),
                Entry {
                    kind: stat.kind,
                    len: stat.len,
                    mtime,
                    id,
                    mode: stat.mode,
                    owner: stat.owner,
                    windows: stat
                        .windows
                        .map(|attributes| WinAttributes(attributes.0 & DISPLAYED)),
                },
            );
        }
        Ok(Listing(entries))
    }

    /// Only real directories have a reusable identity. A link's target needs its own lookup.
    pub(super) fn directory(&self, name: &OsStr) -> Option<CreationId> {
        self.0.get(name).filter(|entry| entry.kind == FileKind::Dir)?.id
    }

    /// The flag says whether the entry is, or was before removal, a directory.
    pub(super) fn changes_to(&self, newer: &Listing) -> Vec<(OsString, ChangeKind, bool)> {
        let mut changes = Vec::new();
        for (name, before) in &self.0 {
            let was_dir = before.kind == FileKind::Dir;
            if newer
                .0
                .get(name)
                .is_none_or(|now| (now.kind == FileKind::Dir) != was_dir)
            {
                changes.push((name.clone(), ChangeKind::Removed, was_dir));
            }
        }
        for (name, now) in &newer.0 {
            let is_dir = now.kind == FileKind::Dir;
            let change = match self.0.get(name) {
                Some(before) if (before.kind == FileKind::Dir) == is_dir => before.change_to(now),
                _ => Some(ChangeKind::Created),
            };
            if let Some(kind) = change {
                changes.push((name.clone(), kind, is_dir));
            }
        }
        changes.sort_by(|a, b| a.0.cmp(&b.0));
        changes
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-poll-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_group_or_attribute_change_alone_is_metadata() {
        let mut entry = Entry {
            kind: FileKind::File,
            len: 1,
            mtime: None,
            id: None,
            mode: 0o644,
            owner: Owner::Unix { uid: 1, gid: 2 },
            windows: None,
        };
        let before = entry.clone();
        entry.owner = Owner::Unix { uid: 1, gid: 3 };
        assert_eq!(before.change_to(&entry), Some(ChangeKind::Metadata));
        let before = entry.clone();
        entry.windows = Some(WinAttributes(WinAttributes::HIDDEN));
        assert_eq!(before.change_to(&entry), Some(ChangeKind::Metadata));
    }

    #[test]
    fn two_listings_tell_what_appeared_changed_and_went() {
        let dir = scratch("diff");
        fs::write(dir.join("kept"), "a").unwrap();
        fs::write(dir.join("grown"), "a").unwrap();
        fs::write(dir.join("gone"), "a").unwrap();
        fs::create_dir(dir.join("old-dir")).unwrap();
        let before = Listing::read(&dir).unwrap();
        assert_eq!(
            before.directory(OsStr::new("old-dir")),
            local::directory_id(&dir.join("old-dir"), false).unwrap(),
            "a child poll can use the full identity from the parent"
        );
        assert!(before.directory(OsStr::new("kept")).is_none());
        assert!(before.changes_to(&before).is_empty());

        fs::write(dir.join("grown"), "abc").unwrap();
        fs::remove_file(dir.join("gone")).unwrap();
        fs::remove_dir(dir.join("old-dir")).unwrap();
        fs::write(dir.join("new"), "").unwrap();
        fs::create_dir(dir.join("new-dir")).unwrap();
        let after = Listing::read(&dir).unwrap();
        let changes: Vec<_> = before
            .changes_to(&after)
            .into_iter()
            .map(|(name, kind, is_dir)| (name.into_string().unwrap(), kind, is_dir))
            .collect();
        assert_eq!(
            changes,
            [
                ("gone".to_owned(), ChangeKind::Removed, false),
                ("grown".to_owned(), ChangeKind::Modified, false),
                ("new".to_owned(), ChangeKind::Created, false),
                ("new-dir".to_owned(), ChangeKind::Created, true),
                ("old-dir".to_owned(), ChangeKind::Removed, true),
            ]
        );
        assert!(Listing::read(&dir.join("missing")).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
