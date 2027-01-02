// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Keep only protocol names and numbers in bug reports. Messages, errors and stderr can all
//! contain credentials.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Deserialize;

use crate::conn::EndReason;

/// Limit parsing on the reader and writer tasks. Larger frames get only a byte count.
pub const ENTRY_LIMIT: usize = 4096;

pub const MAX_ENTRIES: usize = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    In,
    Out,
    Stderr,
    Event,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    /// Starts at 1 per connection. Gaps tell a reader how many entries it missed.
    pub seq: u64,
    /// Elapsed time since the log opened.
    pub at: Duration,
    pub direction: Direction,
    pub text: String,
    /// The bytes cut from the end of the text.
    pub cut: usize,
}

#[derive(Debug)]
pub struct TrafficLog {
    started: Instant,
    entries: Mutex<Entries>,
}

#[derive(Debug, Default)]
struct Entries {
    kept: VecDeque<LogEntry>,
    next: u64,
}

/// Status updates can include account details. Login and session requests can include the environment.
#[derive(Deserialize)]
struct Envelope {
    method: Option<String>,
    id: Option<serde_json::Value>,
    error: Option<ErrorCode>,
}

#[derive(Deserialize)]
struct ErrorCode {
    code: i64,
}

fn summary(direction: Direction, bytes: &[u8]) -> String {
    let Ok(message) = serde_json::from_slice::<Envelope>(bytes) else {
        return format!("message ({} bytes)", bytes.len());
    };
    let name = match message.method {
        Some(method) if direction == Direction::In => match method.as_str() {
            "_auth/status_update" | "auth/status_update" | "quota/status_update" => return method,
            "session/update"
            | "session/request_permission"
            | "elicitation/create"
            | "fs/read_text_file"
            | "fs/write_text_file"
            | "$/cancel_request" => method,
            _ => "unknown method".into(),
        },
        Some(method) => method,
        None => match message.error {
            Some(error) => format!("error {}", error.code),
            None => "result".into(),
        },
    };
    // String IDs can contain arbitrary adapter text.
    match message.id.and_then(|id| id.as_i64()) {
        Some(id) => format!("{id} {name}"),
        None => name,
    }
}

impl Default for TrafficLog {
    fn default() -> Self {
        Self::new()
    }
}

impl TrafficLog {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            entries: Mutex::new(Entries {
                kept: VecDeque::new(),
                next: 1,
            }),
        }
    }

    pub fn push(&self, direction: Direction, bytes: &[u8]) {
        if direction == Direction::Stderr {
            self.push_text(direction, format!("stderr ({} bytes)", bytes.len()), 0);
        } else if bytes.len() > ENTRY_LIMIT {
            self.large_message(direction, bytes.len());
        } else {
            self.push_text(direction, summary(direction, bytes), 0);
        }
    }

    /// Never log a raw prefix. It may stop in the middle of a secret, before the method name.
    pub(crate) fn large_message(&self, direction: Direction, len: usize) {
        self.push_text(direction, format!("message ({len} bytes)"), 0);
    }

    /// Use only ned's own text here. User and adapter text may contain secrets.
    pub fn event(&self, text: &str) {
        let end = floor_char_boundary(text, ENTRY_LIMIT);
        self.push_text(Direction::Event, text[..end].to_owned(), text.len() - end);
    }

    /// The full reason goes to the thread and can include stderr or the agent's login error.
    pub(crate) fn ended(&self, reason: &EndReason) {
        self.event(match reason {
            EndReason::Closed => "session closed",
            EndReason::CannotReopen => "no load or resume",
            EndReason::Refused(_) | EndReason::MissingSession => "start refused",
            EndReason::SettingTimedOut => "setting change timed out",
            EndReason::Lost(_) => "connection lost",
            EndReason::Exited(_) => "adapter exited",
        });
    }

    fn push_text(&self, direction: Direction, text: String, cut: usize) {
        let at = self.started.elapsed();
        let mut entries = self.entries.lock();
        let seq = entries.next;
        entries.next += 1;
        if entries.kept.len() == MAX_ENTRIES {
            entries.kept.pop_front();
        }
        entries.kept.push_back(LogEntry {
            seq,
            at,
            direction,
            text,
            cut,
        });
    }

    /// Pass 0 to read all retained entries.
    pub fn after(&self, seq: u64) -> Vec<LogEntry> {
        let entries = self.entries.lock();
        let first = entries.kept.front().map_or(0, |entry| entry.seq);
        let skip = usize::try_from(seq.saturating_add(1).saturating_sub(first)).unwrap_or(usize::MAX);
        entries.kept.iter().skip(skip).cloned().collect()
    }

    pub fn next_seq(&self) -> u64 {
        self.entries.lock().next
    }
}

fn floor_char_boundary(text: &str, max: usize) -> usize {
    if max >= text.len() {
        return text.len();
    }
    (0..=max).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_notifications_keep_only_the_method_even_when_params_come_first() {
        let log = TrafficLog::new();
        for method in ["_auth/status_update", "auth/status_update", "quota/status_update"] {
            let frame = format!(r#"{{"params":{{"email":"private","token":"secret"}},"method":"{method}"}}"#);
            log.push(Direction::In, frame.as_bytes());
            assert_eq!(log.after(0).last().expect("a notification").text, method);
        }
    }

    #[test]
    fn credentials_never_reach_the_log_even_in_a_partial_frame() {
        let log = TrafficLog::new();
        let frame = br#"{"id":1,"method":"session/new","params":{"env":[{"name":"KEY","value":"secret"}]}}"#;
        log.push(Direction::Out, frame);
        log.push(
            Direction::In,
            br#"{"id":1,"result":{"env":{"API_KEY":"secret"}}}"#,
        );
        log.push(
            Direction::In,
            br#"{"id":2,"error":{"code":-1,"message":"secret"}}"#,
        );
        log.push(Direction::In, &frame[..frame.len() - 1]);
        log.push(Direction::In, br#"{"method":"secret"}"#);
        log.push(
            Direction::In,
            br#"{"id":"secret","method":"session/request_permission"}"#,
        );
        log.push(Direction::Out, br#"{"id":"secret","result":{}}"#);
        log.push(Direction::Stderr, b"secret");
        let entries = log.after(0);
        assert_eq!(entries[0].text, "1 session/new");
        assert_eq!(entries[1].text, "1 result");
        assert_eq!(entries[2].text, "2 error -1");
        assert_eq!(entries[5].text, "session/request_permission");
        assert_eq!(entries[6].text, "result");
        assert!(entries.iter().all(|entry| !entry.text.contains("secret")));
    }

    #[test]
    fn an_event_is_cut_on_a_character_boundary() {
        let log = TrafficLog::new();
        let text = "é".repeat(ENTRY_LIMIT);
        log.event(&text);
        let entry = &log.after(0)[0];
        assert!(entry.text.len() <= ENTRY_LIMIT);
        assert_eq!(entry.text.len() + entry.cut, text.len());
    }

    #[test]
    fn the_log_keeps_the_newest_entries_and_their_numbers() {
        let log = TrafficLog::new();
        for n in 0..MAX_ENTRIES + 5 {
            log.event(&n.to_string());
        }
        let entries = log.after(0);
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert_eq!(entries[0].seq, 6, "the five oldest were dropped");
        assert_eq!(entries[0].text, "5");
        assert_eq!(log.next_seq(), (MAX_ENTRIES + 6) as u64);
        let later = log.after((MAX_ENTRIES + 3) as u64);
        assert_eq!(
            later.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            [(MAX_ENTRIES + 4) as u64, (MAX_ENTRIES + 5) as u64]
        );
        assert!(log.after(u64::MAX).is_empty());
    }
}
