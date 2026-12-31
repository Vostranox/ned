// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Every report, even a duplicate, extends the debounce up to `max_latency` from the first.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::sub::{ChangeKind, FsBatch, FsChange};

/// Match `ned-base`'s `BatchLimits::ITEMS`.
pub const MAX_CHANGES: usize = 4096;

#[derive(Debug, Default)]
pub(super) struct Pending {
    changes: Vec<FsChange>,
    latest: HashMap<PathBuf, usize>,
    rescan: bool,
    /// Subtrees the hub must reconcile before it delivers this batch.
    scans: BTreeSet<PathBuf>,
    /// After overflow the rescan covers all later changes in this batch.
    flooded: bool,
    first_at: Option<Instant>,
    last_at: Option<Instant>,
}

impl Pending {
    pub(super) fn push(&mut self, change: FsChange, now: Instant) {
        self.touch(now);
        if self.flooded {
            return;
        }
        // A rename changes both names. Either end can be used again in the same batch.
        let source_changed =
            matches!(&change.kind, ChangeKind::Renamed { from } if self.latest.remove(from).is_some());
        if !source_changed
            && let Some(&at) = self.latest.get(&change.path)
            && self.changes[at] == change
        {
            return;
        }
        if self.changes.len() == MAX_CHANGES {
            self.flooded = true;
            self.rescan = true;
            self.changes = Vec::new();
            self.latest = HashMap::new();
            return;
        }
        self.latest.insert(change.path.clone(), self.changes.len());
        self.changes.push(change);
    }

    pub(super) fn rescan(&mut self, now: Instant) {
        self.touch(now);
        self.rescan = true;
    }

    pub(super) fn scan(&mut self, path: &Path, now: Instant) {
        self.rescan(now);
        if !path.ancestors().any(|p| self.scans.contains(p)) {
            self.scans.insert(path.to_owned());
        }
    }

    /// Parents sort before their children. A later request for a parent covers them too.
    pub(super) fn take_scans(&mut self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for path in std::mem::take(&mut self.scans) {
            if roots.last().is_none_or(|root| !path.starts_with(root)) {
                roots.push(path);
            }
        }
        roots
    }

    pub(super) fn due(&self, debounce: Duration, max_latency: Duration) -> Option<Instant> {
        let (first, last) = (self.first_at?, self.last_at?);
        match (last.checked_add(debounce), first.checked_add(max_latency)) {
            (Some(quiet), Some(latest)) => Some(quiet.min(latest)),
            (quiet, latest) => quiet.or(latest),
        }
    }

    pub(super) fn take(&mut self) -> FsBatch {
        let batch = FsBatch {
            changes: std::mem::take(&mut self.changes),
            rescan: self.rescan,
        };
        *self = Self::default();
        batch
    }

    fn touch(&mut self, now: Instant) {
        self.first_at.get_or_insert(now);
        self.last_at = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, kind: ChangeKind) -> FsChange {
        FsChange {
            path: Path::new(path).to_path_buf(),
            kind,
        }
    }

    #[test]
    fn a_move_back_makes_the_next_move_new() {
        let now = Instant::now();
        let mut pending = Pending::default();
        let out = change("b", ChangeKind::Renamed { from: "a".into() });
        let back = change("a", ChangeKind::Renamed { from: "b".into() });
        for event in [&out, &out, &back, &out] {
            pending.push(event.clone(), now);
        }
        assert_eq!(pending.take().changes, [out.clone(), back, out]);
    }

    #[test]
    fn repeats_are_kept_once_and_a_flood_becomes_a_rescan() {
        let now = Instant::now();
        let mut pending = Pending::default();
        for kind in [ChangeKind::Modified, ChangeKind::Modified, ChangeKind::Metadata] {
            pending.push(change("/a", kind), now);
        }
        pending.push(change("/b", ChangeKind::Created), now);
        pending.push(change("/a", ChangeKind::Metadata), now);
        let batch = pending.take();
        let kinds: Vec<_> = batch
            .changes
            .iter()
            .map(|c| (c.path.clone(), c.kind.clone()))
            .collect();
        assert_eq!(
            kinds,
            [
                (PathBuf::from("/a"), ChangeKind::Modified),
                (PathBuf::from("/a"), ChangeKind::Metadata),
                (PathBuf::from("/b"), ChangeKind::Created),
            ]
        );
        assert!(!batch.rescan);
        assert_eq!(pending.due(Duration::ZERO, Duration::ZERO), None, "taken");

        for i in 0..=MAX_CHANGES {
            pending.push(change(&format!("/f{i}"), ChangeKind::Created), now);
        }
        let flood = pending.take();
        assert!(flood.rescan && flood.changes.is_empty());
    }
}
