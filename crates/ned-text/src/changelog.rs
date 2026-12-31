// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Map older results forward through consecutive commits. The entry for `v` maps `v − 1` to `v`.
//! A version outside the log requires recomputation.

use std::collections::VecDeque;
use std::mem;
use std::sync::Arc;

use ned_base::{Pos, Version};

use crate::change::{Assoc, ChangeSet, Edit};

pub const MAX_COMMITS: usize = 256;

/// The byte limit for inserted text and edit records. The newest commit can exceed it.
pub const MAX_BYTES: usize = 1 << 20;

#[derive(Clone, Debug, Default)]
pub struct ChangeLog {
    entries: VecDeque<(Version, Arc<ChangeSet>)>,
    bytes: usize,
    /// The newest version recorded and the text length it produced.
    newest: Option<(Version, usize)>,
}

impl ChangeLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Always keep the latest commit so results from just before a large edit still map across it.
    pub fn record(&mut self, version: Version, changes: Arc<ChangeSet>) {
        self.bytes += weight(&changes);
        self.newest = Some((version, changes.len_after()));
        self.entries.push_back((version, changes));
        while self.entries.len() > 1 && (self.entries.len() > MAX_COMMITS || self.bytes > MAX_BYTES) {
            let Some((_, dropped)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= weight(&dropped);
        }
    }

    pub fn map(&self, from: Version, p: Pos, a: Assoc) -> Option<Pos> {
        let since = self.since_index(from)?;
        Some(
            self.entries
                .range(since..)
                .fold(p, |p, (_, changes)| changes.map(p, a)),
        )
    }

    /// Follows the character past insertions at `p`. `Some(None)` means it was replaced or deleted.
    /// `None` means the log does not cover `from`.
    pub fn map_char(&self, from: Version, p: Pos) -> Option<Option<Pos>> {
        let since = self.since_index(from)?;
        Some(self.entries.range(since..).try_fold(p, |p, (_, changes)| {
            (!changes.replaces(p)).then(|| changes.map(p, Assoc::After))
        }))
    }

    /// Follows the gap at `p` until an edit touches it, including either end of a replacement.
    /// Returns `None` then or when the log no longer covers `from`. Check each change because
    /// composing an insertion and its deletion loses both.
    pub fn map_gap(&self, from: Version, p: Pos) -> Option<Pos> {
        self.steps_since(from)?.try_fold(p, |p, changes| {
            let edits = changes.edits();
            let i = edits.partition_point(|e| e.at.end < p);
            if edits.get(i).is_some_and(|e| e.at.start <= p) {
                return None;
            }
            Some(changes.map(p, Assoc::Before))
        })
    }

    pub fn since(&self, from: Version) -> Option<ChangeSet> {
        let since = self.since_index(from)?;
        let mut entries = self.entries.range(since..).map(|(_, changes)| changes);
        let first = match entries.next() {
            Some(first) => ChangeSet::clone(first),
            None => ChangeSet::empty(self.newest?.1),
        };
        Some(entries.fold(first, |composed, next| composed.compose(next)))
    }

    /// Oldest first. Mapping each step preserves boundaries that composition can erase.
    pub fn steps_since(&self, from: Version) -> Option<impl Iterator<Item = &ChangeSet>> {
        let since = self.since_index(from)?;
        Some(self.entries.range(since..).map(|(_, changes)| &**changes))
    }

    pub fn oldest(&self) -> Option<Version> {
        match self.entries.front() {
            Some((version, _)) => Some(Version(version.0.saturating_sub(1))),
            None => self.newest.map(|(version, _)| version),
        }
    }

    fn since_index(&self, from: Version) -> Option<usize> {
        let (oldest, (newest, _)) = (self.oldest()?, self.newest?);
        (oldest <= from && from <= newest).then(|| self.entries.partition_point(|(v, _)| *v <= from))
    }
}

fn weight(changes: &ChangeSet) -> usize {
    changes
        .edits()
        .iter()
        .map(|e| e.text.len() + mem::size_of::<Edit>())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(len: usize, at: Pos, text: &str) -> Arc<ChangeSet> {
        let mut b = ChangeSet::builder(len);
        b.insert(at, text);
        Arc::new(b.build())
    }

    #[test]
    fn positions_map_through_the_recorded_commits() {
        let mut log = ChangeLog::new();
        assert_eq!(log.map(Version(3), 0, Assoc::Before), None);
        log.record(Version(4), insert(10, 0, "ab"));
        log.record(Version(5), insert(12, 5, "xyz"));
        assert_eq!(log.oldest(), Some(Version(3)));
        assert_eq!(log.map(Version(3), 6, Assoc::Before), Some(11));
        assert_eq!(log.map(Version(4), 6, Assoc::Before), Some(9));
        assert_eq!(log.map(Version(5), 6, Assoc::Before), Some(6));
        assert_eq!(log.map(Version(2), 6, Assoc::Before), None, "older than the log");
        assert_eq!(
            log.map(Version(6), 6, Assoc::Before),
            None,
            "newer than the buffer"
        );
        let composed = log.since(Version(3)).unwrap();
        assert_eq!((composed.len_before(), composed.len_after()), (10, 15));
        assert!(log.since(Version(5)).unwrap().is_empty());
        let steps = |from| {
            Some(
                log.steps_since(from)?
                    .map(|c| c.edits().len())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(steps(Version(3)), Some(vec![1, 1]), "one by one");
        assert_eq!(steps(Version(5)), Some(Vec::new()));
        assert_eq!(steps(Version(2)), None, "older than the log");
    }

    #[test]
    fn a_gap_follows_edits_elsewhere_but_remembers_a_temporary_insert() {
        let mut log = ChangeLog::new();
        log.record(Version(1), insert(4, 0, "ab"));
        assert_eq!(log.map_gap(Version(0), 2), Some(4));
        log.record(Version(2), insert(6, 4, "x"));
        let mut remove = ChangeSet::builder(7);
        remove.delete(4..5);
        log.record(Version(3), Arc::new(remove.build()));
        assert!(log.since(Version(1)).unwrap().is_empty());
        assert_eq!(log.map_gap(Version(0), 2), None);
        assert_eq!(log.map_gap(Version(0), 3), Some(5));
        assert_eq!(log.map_gap(Version(2), 4), None);
        assert_eq!(log.map_gap(Version(2), 5), None);
    }

    #[test]
    fn a_character_maps_until_an_edit_replaces_it() {
        let mut log = ChangeLog::new();
        log.record(Version(1), insert(6, 2, "xy"));
        assert_eq!(
            log.map_char(Version(0), 2),
            Some(Some(4)),
            "past the text inserted at it"
        );
        let mut rename = ChangeSet::builder(8);
        rename.replace(4..6, "bb");
        log.record(Version(2), Arc::new(rename.build()));
        assert_eq!(log.map_char(Version(0), 1), Some(Some(1)));
        assert_eq!(log.map_char(Version(1), 4), Some(None), "replaced");
        assert_eq!(log.map_char(Version(0), 3), Some(None), "moved, then replaced");
        assert_eq!(
            log.map_char(Version(0), 4),
            Some(Some(6)),
            "after the replacement"
        );
        assert_eq!(log.map_char(Version(3), 0), None, "newer than the buffer");
    }

    #[test]
    fn the_newest_commit_stays_whatever_its_size() {
        let mut log = ChangeLog::new();
        let big = "x".repeat(MAX_BYTES + 1);
        log.record(Version(1), insert(3, 0, &big));
        assert_eq!(
            log.oldest(),
            Some(Version(0)),
            "the newest commit stays over the limit"
        );
        assert_eq!(log.map(Version(0), 2, Assoc::Before), Some(2 + big.len()));
        assert_eq!(log.since(Version(1)), Some(ChangeSet::empty(big.len() + 3)));
        assert_eq!(
            log.since(Version(0)).map(|c| (c.len_before(), c.len_after())),
            Some((3, big.len() + 3)),
            "a load's next part maps from the version before it"
        );
        assert_eq!(log.since(Version(2)), None, "newer than the buffer");
        log.record(Version(2), insert(big.len() + 3, 0, "y"));
        assert_eq!(log.oldest(), Some(Version(1)), "the next commit drops it");
        assert_eq!(log.since(Version(0)), None, "older than the log");
    }
}
