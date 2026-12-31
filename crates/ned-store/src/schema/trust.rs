// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A changed file is undecided until its new contents have been reviewed.
//! Keep one decision per root and file. A new review replaces the decision for the old hash.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::StoreError;
use crate::document::DocSchema;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Trusted,
    Denied,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustEntry {
    /// The project's canonical root.
    pub root: PathBuf,
    pub file: PathBuf,
    /// The SHA-256 of what was reviewed, in hex.
    pub sha256: String,
    pub decision: Decision,
    pub decided: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trust {
    #[serde(default)]
    pub entries: Vec<TrustEntry>,
    /// Decisions at or before a root's last revocation must not return from a stale editor.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    revoked: BTreeMap<PathBuf, u64>,
}

impl Trust {
    pub fn decision(&self, root: &Path, file: &Path, sha256: &str) -> Option<Decision> {
        self.entries
            .iter()
            .find(|e| e.root == root && e.file == file && e.sha256 == sha256)
            .map(|e| e.decision)
    }

    pub fn decide(&mut self, mut entry: TrustEntry) -> u64 {
        // A fresh decision can follow a revocation in the same second.
        if let Some(at) = self.revoked.get(&entry.root) {
            entry.decided = entry.decided.max(at.saturating_add(1));
        }
        self.entries
            .retain(|e| (&e.root, &e.file) != (&entry.root, &entry.file));
        let decided = entry.decided;
        self.entries.push(entry);
        decided
    }

    pub fn revoke(&mut self, root: &Path, now: u64) -> usize {
        let before = self.entries.len();
        let at = self.revoked.entry(root.to_owned()).or_default();
        *at = (*at).max(now);
        self.entries.retain(|e| {
            if e.root != root {
                return true;
            }
            *at = (*at).max(e.decided);
            false
        });
        before - self.entries.len()
    }
}

impl DocSchema for Trust {
    const FORMAT: &'static str = "ned.trust";
    const VERSION: u32 = 1;
    const SAVE_DELAY: Duration = Duration::ZERO;

    fn merge(mut mine: Self, theirs: Self) -> Self {
        for (root, at) in theirs.revoked {
            let latest = mine.revoked.entry(root).or_default();
            *latest = (*latest).max(at);
        }
        mine.entries
            .retain(|e| mine.revoked.get(&e.root).is_none_or(|at| *at < e.decided));
        for entry in theirs.entries {
            if mine
                .revoked
                .get(&entry.root)
                .is_some_and(|at| *at >= entry.decided)
            {
                continue;
            }
            let newer = mine
                .entries
                .iter()
                .find(|e| (&e.root, &e.file) == (&entry.root, &entry.file))
                .is_none_or(|e| e.decided < entry.decided);
            if newer {
                mine.decide(entry);
            }
        }
        mine
    }

    fn migrate(v: serde_json::Value, from: u32) -> Result<Self, StoreError> {
        crate::migrate::from_value(v, from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(file: &str, sha: &str, decision: Decision, decided: u64) -> TrustEntry {
        TrustEntry {
            root: PathBuf::from("/p"),
            file: PathBuf::from(file),
            sha256: sha.to_owned(),
            decision,
            decided,
        }
    }

    #[test]
    fn a_same_second_revocation_wins_until_a_fresh_decision() {
        let mut a = Trust::default();
        a.decide(entry("lua", "aa", Decision::Trusted, 10));
        let stale = a.clone();
        assert_eq!(a.revoke(Path::new("/p"), 10), 1);
        for merged in [
            Trust::merge(a.clone(), stale.clone()),
            Trust::merge(stale, a.clone()),
        ] {
            assert!(merged.entries.is_empty());
        }
        let mut renewed = a.clone();
        assert_eq!(renewed.decide(entry("lua", "aa", Decision::Denied, 10)), 11);
        assert_eq!(Trust::merge(a, renewed).entries[0].decision, Decision::Denied);
    }

    #[test]
    fn decisions_are_pinned_to_content_and_the_newest_wins() {
        let mut mine = Trust::default();
        mine.decide(entry(".ned/project.lua", "aa", Decision::Trusted, 1));
        let lua = Path::new(".ned/project.lua");
        assert_eq!(mine.decision(Path::new("/p"), lua, "aa"), Some(Decision::Trusted));
        assert_eq!(mine.decision(Path::new("/p"), lua, "bb"), None, "changed content");
        let mut theirs = Trust::default();
        theirs.decide(entry(".ned/project.lua", "aa", Decision::Denied, 2));
        theirs.decide(entry(".ned/project.toml", "cc", Decision::Trusted, 1));
        let merged = Trust::merge(mine, theirs);
        assert_eq!(
            merged.decision(Path::new("/p"), lua, "aa"),
            Some(Decision::Denied)
        );
        assert_eq!(merged.entries.len(), 2);
    }
}
