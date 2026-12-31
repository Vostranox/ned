// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! ACP grants apply only to the exact folder and are independent of project trust.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::StoreError;
use crate::document::DocSchema;

pub const DOCUMENT: &str = "acp-trust";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpTrust {
    /// Canonical paths mapped to Unix seconds.
    #[serde(default)]
    folders: BTreeMap<String, u64>,
    /// Keep revocation times so stale editors cannot restore an older grant on merge.
    #[serde(default)]
    forgotten: BTreeMap<String, u64>,
}

impl AcpTrust {
    pub fn trusts(&self, folder: &str) -> bool {
        self.folders.contains_key(folder)
    }

    /// A new grant must win even if it follows a revocation in the same second.
    pub fn trust(&mut self, folder: &str, now: u64) {
        let at = self
            .forgotten
            .get(folder)
            .map_or(now, |at| now.max(at.saturating_add(1)));
        self.folders.insert(folder.to_owned(), at);
    }

    pub fn forget(&mut self, folder: &str, now: u64) -> bool {
        let grant = self.folders.remove(folder);
        let at = self.forgotten.entry(folder.to_owned()).or_default();
        *at = (*at).max(now).max(grant.unwrap_or_default());
        grant.is_some()
    }
}

impl DocSchema for AcpTrust {
    const FORMAT: &'static str = "ned.acp_trust";
    const VERSION: u32 = 1;
    const SAVE_DELAY: Duration = Duration::ZERO;

    fn merge(mut mine: Self, theirs: Self) -> Self {
        for (folder, at) in theirs.forgotten {
            let latest = mine.forgotten.entry(folder).or_default();
            *latest = (*latest).max(at);
        }
        for (folder, at) in theirs.folders {
            let kept = mine.folders.entry(folder).or_insert(at);
            *kept = (*kept).max(at);
        }
        let forgotten = &mine.forgotten;
        mine.folders
            .retain(|folder, at| forgotten.get(folder).is_none_or(|gone| *gone < *at));
        mine
    }

    fn migrate(v: serde_json::Value, from: u32) -> Result<Self, StoreError> {
        crate::migrate::from_value(v, from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trusted_folder_is_kept_until_it_is_forgotten() {
        let mut trust = AcpTrust::default();
        assert!(!trust.trusts("/p"));
        trust.trust("/p", 10);
        assert!(trust.trusts("/p"));
        assert!(!trust.trusts("/p/sub"), "a folder covers itself only");
        assert!(trust.forget("/p", 11));
        assert!(!trust.trusts("/p"));
        assert!(!trust.forget("/p", 12), "nothing left to forget");
    }

    #[test]
    fn a_forget_wins_over_an_older_yes_from_another_instance() {
        let mut stale = AcpTrust::default();
        stale.trust("/p", 10);
        let mut current = stale.clone();
        current.forget("/p", 10);
        for merged in [
            AcpTrust::merge(current.clone(), stale.clone()),
            AcpTrust::merge(stale.clone(), current.clone()),
        ] {
            assert!(!merged.trusts("/p"), "{merged:?}");
        }
        current.trust("/p", 10);
        assert!(current.trusts("/p"), "a yes after the forget, in the same second");
        let stale = AcpTrust::merge(stale, current.clone());
        assert!(stale.trusts("/p"));
        current.forget("/p", 10);
        assert!(!AcpTrust::merge(stale, current).trusts("/p"));
    }

    #[test]
    fn instances_keep_each_others_folders() {
        let mut mine = AcpTrust::default();
        mine.trust("/a", 1);
        let mut theirs = AcpTrust::default();
        theirs.trust("/b", 2);
        let merged = AcpTrust::merge(mine, theirs);
        assert!(merged.trusts("/a") && merged.trusts("/b"));
    }
}
