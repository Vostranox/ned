// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::journal::Record;
use crate::service::{HISTORY_LIMIT, HistoryValue, JournalState};
use crate::{from_unix_seconds, unix_seconds};

pub const COMMAND_HISTORY_LIMIT: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryOp {
    /// Removes every entry of the value from the history.
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HistoryRecord {
    /// A deletion. Absent for additions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<HistoryOp>,
    /// The history (`file`, `compile`, `command`, …).
    pub h: String,
    /// The value.
    pub v: String,
    #[serde(default, deserialize_with = "crate::timestamp")]
    pub t: u64,
    /// A snapshot entry made adjacent to an equal value by a deletion.
    #[serde(default, rename = "r", skip_serializing_if = "std::ops::Not::not")]
    pub repeat: bool,
}

impl HistoryRecord {
    pub fn add(h: &str, value: &HistoryValue) -> Self {
        Self {
            op: None,
            h: h.to_owned(),
            v: value.value.to_string(),
            t: unix_seconds(value.at),
            repeat: false,
        }
    }

    pub fn delete(h: &str, value: &str) -> Self {
        Self {
            op: Some(HistoryOp::Delete),
            h: h.to_owned(),
            v: value.to_owned(),
            t: unix_seconds(std::time::SystemTime::now()),
            repeat: false,
        }
    }
}

impl Record for HistoryRecord {
    const FORMAT: &'static str = "ned.history";
    const VERSION: u32 = 1;
}

pub fn limit_of(h: &str) -> usize {
    if h == "command" {
        COMMAND_HISTORY_LIMIT
    } else {
        HISTORY_LIMIT
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Histories {
    lists: HashMap<String, VecDeque<HistoryValue>>,
}

impl Histories {
    /// History `h`, newest first.
    pub fn get(&self, h: &str) -> Vec<HistoryValue> {
        self.lists
            .get(h)
            .map(|entries| entries.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn newest(&self, h: &str) -> Option<&HistoryValue> {
        self.lists.get(h).and_then(VecDeque::front)
    }

    pub fn len(&self) -> usize {
        self.lists.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lists.is_empty()
    }
}

impl JournalState for Histories {
    type Record = HistoryRecord;
    const FILE: &'static str = "history.jsonl";

    /// The service filters empty and ignored values before recording them.
    fn apply(&mut self, record: HistoryRecord) -> bool {
        match record.op {
            Some(HistoryOp::Delete) => {
                let Some(entries) = self.lists.get_mut(&record.h) else {
                    return false;
                };
                let before = entries.len();
                entries.retain(|entry| *entry.value != *record.v);
                if entries.is_empty() {
                    self.lists.remove(&record.h);
                }
                before != self.lists.get(&record.h).map_or(0, VecDeque::len)
            }
            None => {
                if !record.repeat
                    && self
                        .newest(&record.h)
                        .is_some_and(|newest| *newest.value == *record.v)
                {
                    return false;
                }
                let Some(at) = from_unix_seconds(record.t) else {
                    return false;
                };
                let limit = limit_of(&record.h);
                let entries = self.lists.entry(record.h).or_default();
                entries.push_front(HistoryValue {
                    value: Arc::from(record.v),
                    at,
                });
                entries.truncate(limit);
                true
            }
        }
    }

    fn snapshot(&self) -> Vec<HistoryRecord> {
        let mut names: Vec<&String> = self.lists.keys().collect();
        names.sort();
        names
            .into_iter()
            .flat_map(|h| {
                let mut previous = None;
                self.lists[h].iter().rev().map(move |entry| {
                    let mut record = HistoryRecord::add(h, entry);
                    record.repeat = previous.replace(&entry.value) == Some(&entry.value);
                    record
                })
            })
            .collect()
    }

    fn live_records(&self) -> usize {
        self.lists.values().map(VecDeque::len).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(histories: &mut Histories, h: &str, v: &str) -> bool {
        histories.apply(HistoryRecord::add(h, &HistoryValue::now(v)))
    }

    #[test]
    fn removing_the_middle_value_preserves_both_older_entries_through_compaction() {
        let mut history = Histories::default();
        for (t, value) in [(1, "a"), (2, "b"), (3, "a")] {
            let mut record = HistoryRecord::add("search", &HistoryValue::now(value));
            record.t = t;
            history.apply(record);
        }
        history.apply(HistoryRecord::delete("search", "b"));
        let lines = serde_json::to_value(history.snapshot()).unwrap();
        assert_eq!(
            lines,
            serde_json::json!([
                {"h": "search", "v": "a", "t": 1},
                {"h": "search", "v": "a", "t": 3, "r": true}
            ])
        );
        let mut replayed = Histories::default();
        for record in serde_json::from_value::<Vec<HistoryRecord>>(lines).unwrap() {
            replayed.apply(record);
        }
        assert!(!add(&mut replayed, "search", "a"));
        for state in [&history, &replayed] {
            let times: Vec<_> = state.get("search").iter().map(|e| unix_seconds(e.at)).collect();
            assert_eq!(times, [3, 1]);
        }
    }
}
