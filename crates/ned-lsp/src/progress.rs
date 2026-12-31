// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lsp_types::{
    NumberOrString, ProgressParams, ProgressParamsValue, WorkDoneProgress, WorkDoneProgressBegin,
    WorkDoneProgressReport,
};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressKind {
    Begin,
    Report,
    End,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    pub token: NumberOrString,
    pub title: String,
    pub message: Option<String>,
    pub percentage: Option<u32>,
    pub cancellable: bool,
    pub kind: ProgressKind,
}

impl Progress {
    /// Work-done reports identify indexing by title. The protocol has no indexing operation kind.
    fn is_indexing(&self) -> bool {
        self.title
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word.eq_ignore_ascii_case("indexing"))
    }
}

/// Rendering must never wait for a token lookup, a large payload clone or a
/// disconnect clearing the table. Only the service touches the full records.
#[derive(Debug, Default)]
pub(crate) struct ProgressTable {
    records: Mutex<Records>,
    snapshot: Mutex<Snapshot>,
}

#[derive(Debug, Default)]
struct Snapshot {
    count: usize,
    current: Option<CurrentWork>,
}

#[derive(Clone, Debug)]
pub struct CurrentWork {
    pub label: Arc<str>,
    pub indexing: bool,
    pub percentage: Option<u32>,
}

#[derive(Debug, Default)]
struct Records {
    next: u64,
    /// Creation order includes tokens that have not begun yet.
    tokens: FxHashMap<NumberOrString, u64>,
    active: BTreeMap<u64, Progress>,
    /// Prefer the first indexing token without scanning all records on each report.
    indexing: BTreeSet<u64>,
}

impl ProgressTable {
    pub(crate) fn create(&self, token: NumberOrString) {
        self.records.lock().create(token);
    }

    pub(crate) fn update(&self, params: ProgressParams) -> Option<Progress> {
        let mut records = self.records.lock();
        let event = records.update(params)?;
        let current = records.current();
        *self.snapshot.lock() = Snapshot {
            count: records.active.len(),
            current,
        };
        Some(event)
    }

    pub(crate) fn busy(&self) -> bool {
        self.snapshot.lock().count != 0
    }

    pub(crate) fn current(&self) -> Option<CurrentWork> {
        self.snapshot.lock().current.clone()
    }

    pub(crate) fn active(&self) -> Vec<Progress> {
        self.records.lock().active.values().cloned().collect()
    }

    pub(crate) fn clear(&self) {
        let mut records = self.records.lock();
        let retired = std::mem::take(&mut *records);
        *self.snapshot.lock() = Snapshot::default();
        drop(records);
        drop(retired);
    }
}

impl Progress {
    /// Limit both strings so a long server message cannot inflate the display snapshot.
    fn label(&self) -> Arc<str> {
        let mut text = crate::log::cut(&self.title, 256).to_owned();
        if let Some(message) = self.message.as_deref().filter(|s| !s.is_empty()) {
            text.push(' ');
            text.push_str(crate::log::cut(message, 256));
        }
        if let Some(pct) = self.percentage {
            text.push_str(&format!(" {pct}%"));
        }
        Arc::from(text)
    }
}

impl Records {
    fn current(&self) -> Option<CurrentWork> {
        let indexing = self.indexing.first();
        let id = indexing.or_else(|| self.active.keys().next())?;
        let item = self.active.get(id)?;
        Some(CurrentWork {
            label: item.label(),
            indexing: indexing.is_some(),
            percentage: item.percentage,
        })
    }

    fn create(&mut self, token: NumberOrString) -> u64 {
        *self.tokens.entry(token).or_insert_with(|| {
            self.next += 1;
            self.next
        })
    }

    fn update(&mut self, params: ProgressParams) -> Option<Progress> {
        let ProgressParamsValue::WorkDone(progress) = params.value;
        match progress {
            WorkDoneProgress::Begin(WorkDoneProgressBegin {
                title,
                cancellable,
                message,
                percentage,
            }) => {
                let id = self.create(params.token.clone());
                let item = Progress {
                    token: params.token,
                    title,
                    message,
                    percentage,
                    cancellable: cancellable.unwrap_or(false),
                    kind: ProgressKind::Begin,
                };
                if item.is_indexing() {
                    self.indexing.insert(id);
                } else {
                    self.indexing.remove(&id);
                }
                if item.title.is_empty() {
                    self.active.remove(&id);
                } else {
                    self.active.insert(id, item.clone());
                }
                Some(item)
            }
            WorkDoneProgress::Report(WorkDoneProgressReport {
                cancellable,
                message,
                percentage,
            }) => {
                let item = self.active.get_mut(self.tokens.get(&params.token)?)?;
                item.kind = ProgressKind::Report;
                if let Some(cancellable) = cancellable {
                    item.cancellable = cancellable;
                }
                if message.is_some() {
                    item.message = message;
                }
                if percentage.is_some() {
                    item.percentage = percentage;
                }
                Some(item.clone())
            }
            WorkDoneProgress::End(end) => {
                let id = self.tokens.remove(&params.token)?;
                self.indexing.remove(&id);
                let mut item = self.active.remove(&id)?;
                item.kind = ProgressKind::End;
                if end.message.is_some() {
                    item.message = end.message;
                }
                Some(item)
            }
        }
    }
}
