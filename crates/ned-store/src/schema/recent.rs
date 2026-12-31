// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Drop stale missing-file removals before writing so readers that ignore `seen` keep later visits.
//! Callers filter directories and `recent_files.exclude` before recording visits.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::journal::{Record, Seen};
use crate::service::JournalState;
use crate::{from_unix_seconds, unix_seconds};

pub const RECENT_LIMIT: usize = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecentOp {
    Forget,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RecentRecord {
    /// Absent for visits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<RecentOp>,
    /// The absolute path.
    #[serde(with = "stored_path")]
    pub p: PathBuf,
    #[serde(default, deserialize_with = "crate::timestamp")]
    pub t: u64,
    /// For a removal after a check: the time of the last visit the check saw. A later visit stays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<u64>,
}

/// Keep Unicode paths as strings, including literal backslashes. Only paths
/// that cannot be JSON strings use the recovery manifest's escaping.
mod stored_path {
    use std::path::{Path, PathBuf};

    use ned_platform::fs::rescue_format::{path_field, unfield_path};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Deserialize, Serialize)]
    #[serde(untagged)]
    enum Stored {
        Plain(PathBuf),
        Escaped { escaped: String },
    }

    pub(super) fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        match path.to_str() {
            Some(text) => serializer.serialize_str(text),
            None => Stored::Escaped {
                escaped: path_field(path),
            }
            .serialize(serializer),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
        Ok(match Stored::deserialize(deserializer)? {
            Stored::Plain(path) => path,
            Stored::Escaped { escaped } => unfield_path(&escaped),
        })
    }
}

impl RecentRecord {
    pub fn visit(path: &Path, at: SystemTime) -> Self {
        Self {
            op: None,
            p: path.to_path_buf(),
            t: unix_seconds(at),
            seen: None,
        }
    }

    pub fn forget(path: &Path) -> Self {
        Self {
            op: Some(RecentOp::Forget),
            p: path.to_path_buf(),
            t: unix_seconds(SystemTime::now()),
            seen: None,
        }
    }

    pub fn forget_seen(path: &Path, seen: SystemTime) -> Self {
        Self {
            seen: Some(unix_seconds(seen)),
            ..Self::forget(path)
        }
    }
}

impl Record for RecentRecord {
    const FORMAT: &'static str = "ned.recent_files";
    const VERSION: u32 = 1;
}

#[test]
fn a_non_unicode_visit_round_trips_with_the_following_visit() {
    let path = PathBuf::from(ned_platform::test_tools::not_unicode("notes", ".txt"));
    let records = [
        RecentRecord::visit(&path, SystemTime::now()),
        RecentRecord::visit(Path::new(r"C:\notes\x41;"), SystemTime::now()),
    ];
    let json = serde_json::to_vec(&records).unwrap();
    assert_eq!(
        serde_json::from_slice::<[RecentRecord; 2]>(&json).unwrap(),
        records
    );
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RecentFile {
    pub path: PathBuf,
    pub at: SystemTime,
}

/// Order by visit number so visits in the same second retain their replay order.
#[derive(Clone, Debug, Default)]
pub struct RecentFiles {
    by_visit: BTreeMap<u64, RecentFile>,
    index: HashMap<PathBuf, u64>,
}

/// Visit numbers are local and do not affect equality.
impl PartialEq for RecentFiles {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl Eq for RecentFiles {}

impl RecentFiles {
    /// The files, most recent first.
    pub fn iter(&self) -> impl Iterator<Item = &RecentFile> {
        self.by_visit.values().rev()
    }

    /// The current visit of `path`, for a background check that must preserve a later visit.
    pub fn visit_number(&self, path: &Path) -> Option<u64> {
        self.index.get(path).copied()
    }

    pub(crate) fn visited_at(&self, path: &Path) -> Option<SystemTime> {
        let visit = self.index.get(path)?;
        self.by_visit.get(visit).map(|file| file.at)
    }

    pub fn len(&self) -> usize {
        self.by_visit.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_visit.is_empty()
    }

    fn is_newest(&self, path: &Path, at: SystemTime) -> bool {
        self.by_visit
            .last_key_value()
            .is_some_and(|(_, newest)| newest.path == path && newest.at == at)
    }
}

impl JournalState for RecentFiles {
    type Record = RecentRecord;
    const FILE: &'static str = "recent-files.jsonl";

    fn apply(&mut self, record: RecentRecord) -> bool {
        if record.op == Some(RecentOp::Forget) {
            let Some(&visit) = self.index.get(&record.p) else {
                return false;
            };
            if let Some(seen) = record.seen
                && self
                    .by_visit
                    .get(&visit)
                    .is_some_and(|file| unix_seconds(file.at) > seen)
            {
                return false;
            }
            self.index.remove(&record.p);
            return self.by_visit.remove(&visit).is_some();
        }
        let Some(at) = from_unix_seconds(record.t) else {
            return false;
        };
        if self.is_newest(&record.p, at) {
            return false;
        }
        if let Some(visit) = self.index.get(&record.p) {
            self.by_visit.remove(visit);
        }
        // A check may still be in flight when a replacement is replayed into a fresh list.
        static NEXT_VISIT: AtomicU64 = AtomicU64::new(0);
        let visit = NEXT_VISIT.fetch_add(1, Ordering::Relaxed);
        self.index.insert(record.p.clone(), visit);
        self.by_visit.insert(visit, RecentFile { path: record.p, at });
        while self.by_visit.len() > RECENT_LIMIT {
            if let Some((_, oldest)) = self.by_visit.pop_first() {
                self.index.remove(&oldest.path);
            }
        }
        true
    }

    fn snapshot(&self) -> Vec<RecentRecord> {
        self.by_visit
            .values()
            .map(|file| RecentRecord::visit(&file.path, file.at))
            .collect()
    }

    fn live_records(&self) -> usize {
        self.by_visit.len()
    }

    fn drop_superseded(unwritten: &mut Vec<RecentRecord>, read: &[Seen<RecentRecord>]) {
        unwritten.retain(|removal| {
            let Some(seen) = removal.seen else {
                return true;
            };
            // Appended records are all newer than the check. After a reset the whole file follows,
            // the visit the check saw included, so only a later visit counts.
            let mut replaced = false;
            !read.iter().any(|event| match event {
                Seen::Reset => {
                    replaced = true;
                    false
                }
                Seen::Record(visit) => {
                    visit.op.is_none() && visit.p == removal.p && (!replaced || visit.t > seen)
                }
            })
        });
    }
}
