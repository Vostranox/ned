// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use super::engine::Command;
use super::hub::HubShared;

pub type PathFilter = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// Even a resolved file can be recreated with different case or Unicode spelling. The subscriber
/// must check the requested name on disk because equivalence depends on the volume.
pub fn file_filter(path: &Path) -> PathFilter {
    #[cfg(target_os = "macos")]
    if let Some(key) = path.file_name().and_then(super::macos::name_key) {
        return Arc::new(move |path| {
            path.file_name().is_some_and(|other| {
                if other.is_ascii() {
                    let folded = other
                        .as_encoded_bytes()
                        .iter()
                        .map(|b| u16::from(b.to_ascii_lowercase()));
                    key.iter().copied().eq(folded)
                } else {
                    super::macos::name_key(other).as_ref() == Some(&key)
                }
            })
        });
    }
    let file = path.to_owned();
    Arc::new(move |path| path == file)
}

#[cfg(target_os = "macos")]
#[test]
fn file_watches_skip_unrelated_siblings() {
    let accepts = |name: &str, other: &str| file_filter(Path::new(name))(Path::new(other));
    assert!(accepts("notes.txt", "NOTES.TXT"));
    assert!(accepts("CAFÉ.txt", "cafe\u{301}.TXT"));
    assert!(accepts("K.txt", "K.txt"));
    assert!(accepts("日本語.txt", "日本語.TXT"));
    assert!(!accepts("日本語.txt", "log"));
    assert!(!accepts("notes", "日本語.txt"));
    assert!(!accepts("café", "cafe"));
}

/// On the live hub a slow sink blocks further reads.
pub type FsSink = Arc<dyn Fn(FsBatch) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IgnoreFiles {
    None,
    /// `.gitignore` (in a repository), `.ignore`, `.git/info/exclude` and the global excludes file.
    Standard,
    /// Apply the standard files and give this filename's rules priority.
    StandardAnd(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Depth {
    Dir,
    /// On recursive backends, request rescans for matching events and visible polls
    /// without opening a watch for a potentially large tree.
    Shallow,
    /// Include subdirectory timestamp changes. On inotify this needs a watch per subdirectory.
    Listing,
    Tree {
        ignore: IgnoreFiles,
        exclude_git_dir: bool,
    },
}

#[derive(Clone)]
pub struct WatchSpec {
    /// While visible, poll for a missing root and rescan when it appears.
    /// Shallow probes on recursive backends request rescans even while it is missing.
    pub root: PathBuf,
    pub depth: Depth,
    pub filter: Option<PathFilter>,
    /// Measured from the last change.
    pub debounce: Duration,
    /// Measured from the first change.
    pub max_latency: Duration,
}

impl fmt::Debug for WatchSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatchSpec")
            .field("root", &self.root)
            .field("depth", &self.depth)
            .field("filter", &self.filter.is_some())
            .field("debounce", &self.debounce)
            .field("max_latency", &self.max_latency)
            .finish()
    }
}

impl WatchSpec {
    pub fn covers(&self, path: &Path) -> bool {
        let Ok(rest) = path.strip_prefix(&self.root) else {
            return false;
        };
        let inside = match self.depth {
            Depth::Dir | Depth::Shallow | Depth::Listing => rest.components().count() <= 1,
            Depth::Tree { exclude_git_dir, .. } => {
                !(exclude_git_dir
                    && rest
                        .parent()
                        .is_some_and(|parent| parent.components().any(|c| c.as_os_str() == ".git")))
            }
        };
        inside && self.filter.as_ref().is_none_or(|accept| accept(path))
    }

    /// A rename out of the watched area still removes the old path.
    pub fn covers_change(&self, change: &FsChange) -> bool {
        self.covers(&change.path) || matches!(&change.kind, ChangeKind::Renamed { from } if self.covers(from))
    }

    pub fn changes_seen<'a>(&'a self, change: &'a FsChange) -> impl Iterator<Item = FsChange> + 'a {
        self.covers_change(change)
            .then(|| change.clone())
            .into_iter()
            .chain(self.subdirs_touched(change))
    }

    /// Adding or removing an entry changes its parent's mtime. Editing contents leaves it alone.
    pub fn subdirs_touched<'a>(&'a self, change: &'a FsChange) -> impl Iterator<Item = FsChange> + 'a {
        let (moved, from) = match &change.kind {
            ChangeKind::Created | ChangeKind::Removed => (true, None),
            ChangeKind::Renamed { from } => (true, Some(from.as_path())),
            ChangeKind::Modified | ChangeKind::Metadata => (false, None),
        };
        let listing = moved && self.depth == Depth::Listing;
        [Some(change.path.as_path()), from]
            .into_iter()
            .flatten()
            .filter(move |_| listing)
            .filter_map(Path::parent)
            .filter(move |&dir| {
                dir.strip_prefix(&self.root)
                    .is_ok_and(|rest| rest.components().count() == 1)
                    && self.filter.as_ref().is_none_or(|accept| accept(dir))
            })
            .map(|dir| FsChange {
                path: dir.to_path_buf(),
                kind: ChangeKind::Metadata,
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ChangeKind {
    Created,
    Modified,
    Removed,
    Renamed { from: PathBuf },
    Metadata,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FsChange {
    pub path: PathBuf,
    pub kind: ChangeKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FsBatch {
    /// The changes, oldest first; consecutive repeats of one change are reported once.
    pub changes: Vec<FsChange>,
    /// Changes may be incomplete. Re-read everything watched by this subscription.
    pub rescan: bool,
}

/// Dropping unsubscribes, but a batch already being delivered can still arrive.
pub struct WatchSub {
    pub(super) hub: Weak<HubShared>,
    pub(super) id: u64,
    pub(super) flags: Arc<SubFlags>,
}

#[derive(Debug)]
pub(super) struct SubFlags {
    pub(super) visible: AtomicBool,
    /// A walk can see a drop before the hub processes the unsubscribe command.
    pub(super) dropped: AtomicBool,
    pub(super) polled: AtomicBool,
    /// The switch to polling may have hidden a write in the first listing.
    pub(super) missed_writes: AtomicBool,
}

impl Default for SubFlags {
    fn default() -> Self {
        Self {
            visible: AtomicBool::new(true),
            dropped: AtomicBool::new(false),
            polled: AtomicBool::new(false),
            missed_writes: AtomicBool::new(false),
        }
    }
}

impl fmt::Debug for WatchSub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatchSub")
            .field("id", &self.id)
            .field("visible", &self.is_visible())
            .finish_non_exhaustive()
    }
}

impl WatchSub {
    /// Use a separate file watch to cover paths skipped by the tree's ignore rules.
    pub fn modified_if_unwatched(&self, path: PathBuf) {
        if let Some(hub) = self.hub.upgrade() {
            hub.send(Command::FileModified(self.id, path));
        }
    }

    /// Use for ignore files outside the tree. The hub handles edits inside the tree.
    pub fn reload_ignore_files(&self) {
        if let Some(hub) = self.hub.upgrade() {
            hub.send(Command::ReloadIgnoreFiles(self.id));
        }
    }

    /// Subscriptions start visible. Hidden users alone do not keep polls running.
    /// Showing a polled subscription again requests a rescan for changes missed while hidden.
    pub fn set_visible(&self, visible: bool) {
        if self.flags.visible.swap(visible, Ordering::SeqCst) != visible
            && let Some(hub) = self.hub.upgrade()
        {
            hub.visibility_changed(self.id);
        }
    }

    pub fn is_visible(&self) -> bool {
        self.flags.visible.load(Ordering::SeqCst)
    }

    /// The hub can defer updating this flag until a whole poll pass finishes.
    /// Includes periodic shallow rescans. Waiting for a missing root does not count.
    pub fn is_polled(&self) -> bool {
        self.flags.polled.load(Ordering::SeqCst)
    }

    /// A writer can restore the timestamp, so a matching listing alone cannot clear it.
    pub fn take_missed_writes(&self) -> bool {
        self.flags.missed_writes.load(Ordering::Relaxed)
            && self.flags.missed_writes.swap(false, Ordering::Relaxed)
    }
}

impl Drop for WatchSub {
    fn drop(&mut self) {
        self.flags.dropped.store(true, Ordering::SeqCst);
        if let Some(hub) = self.hub.upgrade() {
            hub.unsubscribe(self.id);
        }
    }
}
