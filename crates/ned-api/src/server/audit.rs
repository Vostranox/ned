// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Log a digest of call parameters because they may contain secrets.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ned_core::Cx;
use ned_core::buffer::BufferSpec;
use ned_core::edit::open_tx::{Caps, EditError, Origin, TxRef};
use ned_core::prompt::messages::MESSAGES_LIMIT;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_rpc::RawJson;
use parking_lot::Mutex;

use super::policy::Caller;

pub const LOG_BUFFER: &str = "ned-api log";

const LOG_KIND: &str = "log";

const KEPT: usize = 256;

/// A looping agent could otherwise grow the log buffer without bound.
pub const LOG_LINES: usize = MESSAGES_LIMIT;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Seconds since the Unix epoch.
    pub at: u64,
    pub caller: String,
    /// May include the prompt subject, e.g. `command.run edit.undo`.
    pub method: String,
    pub digest: String,
    pub decision: String,
}

impl Entry {
    fn line(&self) -> String {
        let (h, m, s) = ((self.at / 3600) % 24, (self.at / 60) % 60, self.at % 60);
        format!(
            "{h:02}:{m:02}:{s:02} UTC  {}  {}  {}  {}\n",
            self.caller, self.method, self.digest, self.decision
        )
    }
}

#[derive(Debug)]
pub struct Audit {
    core: CoreSender,
    recent: Mutex<VecDeque<Entry>>,
}

impl Audit {
    pub fn new(core: CoreSender) -> Audit {
        Audit {
            core,
            recent: Mutex::new(VecDeque::with_capacity(KEPT)),
        }
    }

    pub fn record(&self, caller: &Caller, method: &str, params: Option<&RawJson>, decision: &str) {
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let entry = Entry {
            at,
            caller: caller.describe(),
            method: method.to_owned(),
            digest: digest(params),
            decision: decision.to_owned(),
        };
        let line: Arc<str> = Arc::from(entry.line());
        {
            let mut recent = self.recent.lock();
            if recent.len() == KEPT {
                recent.pop_front();
            }
            recent.push_back(entry);
        }
        self.core.apply("ned-api audit", move |cx| append(cx, &line));
    }

    /// The recent entries, oldest first.
    pub fn recent(&self) -> Vec<Entry> {
        self.recent.lock().iter().cloned().collect()
    }
}

fn digest(params: Option<&RawJson>) -> String {
    match params {
        Some(raw) if !raw.is_null() => {
            let mut hasher = DefaultHasher::new();
            raw.as_bytes().hash(&mut hasher);
            format!("{:016x}", hasher.finish())
        }
        _ => "-".to_owned(),
    }
}

fn append(cx: &mut Cx<'_>, line: &str) {
    let ed = cx.editor();
    let buffer = match ed.buffers.find(LOG_KIND, LOG_BUFFER) {
        Some(buffer) => buffer,
        None => ed.create_buffer(BufferSpec::log(LOG_BUFFER)),
    };
    let appended = cx
        .edit_with(buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| append_trimmed(&mut tx, line));
    if let Err(err) = appended {
        tracing::warn!(target: "ned_api", %err, "the audit log could not be appended");
    }
}

fn append_trimmed(tx: &mut TxRef<'_>, line: &str) -> Result<(), EditError> {
    let end = tx.text().map_or(0, |t| t.len());
    tx.insert(end, line)?;
    let lines = tx.text().map_or(0, |t| t.line_count() as usize);
    let Some(excess) = lines.checked_sub(LOG_LINES).filter(|n| *n > 0) else {
        return Ok(());
    };
    let first_kept = u32::try_from(excess).unwrap_or(u32::MAX);
    let cut = tx.text().map_or(0, |t| t.line_range(first_kept).start);
    tx.replace(0..cut, "")
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests_hide_the_parameters() {
        let raw = RawJson::encode(&serde_json::json!({ "answer": "hunter2" })).unwrap();
        let d = digest(Some(&raw));
        assert!(!d.contains("hunter2"));
    }
}
