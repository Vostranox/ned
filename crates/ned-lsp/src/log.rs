// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each server's log is bounded by bytes. Sequence numbers let readers resume after eviction.

use std::collections::VecDeque;
use std::time::SystemTime;

pub const LOG_CAPACITY: usize = 2 << 20;

/// Maximum text bytes before the truncation note.
pub const ENTRY_LIMIT: usize = 4 << 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LogKind {
    Sent,
    Received,
    Stderr,
    Event,
}

impl LogKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LogKind::Sent => "client",
            LogKind::Received => "server",
            LogKind::Stderr => "stderr",
            LogKind::Event => "event",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    /// `since` uses sequence numbers as offsets, so they must have no gaps.
    pub seq: u64,
    pub at: SystemTime,
    pub kind: LogKind,
    pub text: String,
}

const ENTRY_OVERHEAD: usize = std::mem::size_of::<LogEntry>();

#[derive(Debug)]
pub struct LogRing {
    entries: VecDeque<LogEntry>,
    bytes: usize,
    capacity: usize,
    next: u64,
}

impl Default for LogRing {
    fn default() -> Self {
        Self::new(LOG_CAPACITY)
    }
}

impl LogRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
            capacity,
            next: 0,
        }
    }

    pub fn push(&mut self, kind: LogKind, text: &str) {
        self.push_parts(kind, text, b"");
    }

    pub fn push_json(&mut self, kind: LogKind, head: &str, json: &[u8]) {
        self.push_parts(kind, head, json);
    }

    fn push_parts(&mut self, kind: LogKind, head: &str, tail: &[u8]) {
        let text = excerpt(head, tail);
        self.bytes += text.len() + ENTRY_OVERHEAD;
        self.entries.push_back(LogEntry {
            seq: self.next,
            at: SystemTime::now(),
            kind,
            text,
        });
        self.next += 1;
        while self.bytes > self.capacity
            && let Some(old) = self.entries.pop_front()
        {
            self.bytes -= old.text.len() + ENTRY_OVERHEAD;
        }
    }

    /// The entries numbered `seq` and later that are still kept, oldest first.
    pub fn since(&self, seq: u64) -> Vec<LogEntry> {
        let first = self.entries.front().map_or(self.next, |entry| entry.seq);
        let skip = usize::try_from(seq.saturating_sub(first)).unwrap_or(usize::MAX);
        self.entries.iter().skip(skip).cloned().collect()
    }

    pub fn next_seq(&self) -> u64 {
        self.next
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn excerpt(head: &str, tail: &[u8]) -> String {
    let full = head.len() + tail.len() + usize::from(!tail.is_empty());
    let mut text = String::with_capacity(full.min(ENTRY_LIMIT) + 24);
    text.push_str(cut(head, ENTRY_LIMIT));
    if !tail.is_empty() && text.len() < ENTRY_LIMIT {
        text.push(' ');
        let room = ENTRY_LIMIT - text.len();
        let tail = &tail[..tail.len().min(room)];
        text.push_str(cut(&String::from_utf8_lossy(tail), room));
    }
    if text.len() < full {
        text.push_str(&format!(" … ({full} bytes)"));
    }
    text
}

/// The longest prefix of `s` of at most `limit` bytes that ends on a character boundary.
pub(crate) fn cut(s: &str, limit: usize) -> &str {
    if s.len() <= limit {
        return s;
    }
    let mut end = limit;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_entries_are_cut_on_a_character_boundary() {
        let mut log = LogRing::default();
        let json = "é".repeat(ENTRY_LIMIT);
        log.push_json(
            LogKind::Received,
            "textDocument/publishDiagnostics",
            json.as_bytes(),
        );
        let entry = &log.since(0)[0];
        assert!(entry.text.starts_with("textDocument/publishDiagnostics é"));
        assert!(entry.text.len() <= ENTRY_LIMIT + 32, "{}", entry.text.len());
    }
}
