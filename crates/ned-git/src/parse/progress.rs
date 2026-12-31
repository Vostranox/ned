// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git writes `--progress` to stderr, separating updates with `\r` and phases with `\n`.
//! One push can report several URLs, each starting a new `To <url>` section.

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub phase: String,
    pub percent: Option<u8>,
    pub current: u64,
    pub total: Option<u64>,
    pub bytes: Option<String>,
    pub rate: Option<String>,
    /// Resolving deltas can end with `completed with … local objects` instead of `done.`.
    pub done: bool,
    pub remote: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgressEvent {
    Progress(Progress),
    Url(String),
    Message(String),
}

#[derive(Debug, Default)]
pub struct ProgressParser {
    pending: Vec<u8>,
}

impl ProgressParser {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<ProgressEvent> {
        let scanned = self.pending.len();
        self.pending.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut start = 0;
        for end in memchr::memchr2_iter(b'\r', b'\n', chunk).map(|i| scanned + i) {
            let segment = &self.pending[start..end];
            start = end + 1;
            if let Some(event) = parse_segment(&String::from_utf8_lossy(segment)) {
                events.push(event);
            }
        }
        self.pending.drain(..start);
        events
    }

    pub fn finish(self) -> Option<ProgressEvent> {
        parse_segment(&String::from_utf8_lossy(&self.pending))
    }
}

pub fn parse_segment(segment: &str) -> Option<ProgressEvent> {
    let line = segment.trim_end();
    if line.is_empty() {
        return None;
    }
    if let Some(url) = line.strip_prefix("To ").or_else(|| line.strip_prefix("From ")) {
        return Some(ProgressEvent::Url(url.trim().to_owned()));
    }
    Some(match progress(line) {
        Some(progress) => ProgressEvent::Progress(progress),
        None => ProgressEvent::Message(line.to_owned()),
    })
}

fn progress(line: &str) -> Option<Progress> {
    let (remote, line) = match line.strip_prefix("remote: ") {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    let (phase, rest) = line.split_once(':')?;
    if phase.is_empty() || !phase.chars().all(|c| c.is_ascii_alphabetic() || c == ' ') {
        return None;
    }
    let rest = rest.trim_start();
    let (rest, done) = match rest.strip_suffix(", done.") {
        Some(rest) => (rest, true),
        None => (rest, false),
    };
    let mut progress = Progress {
        phase: phase.trim().to_owned(),
        done,
        remote,
        ..Progress::default()
    };
    match rest.split_once("% (") {
        Some((percent, counts)) => totals(&mut progress, percent, counts)?,
        None => progress.current = rest.trim().parse().ok()?,
    }
    Some(progress)
}

fn totals(progress: &mut Progress, percent: &str, counts: &str) -> Option<()> {
    progress.percent = Some(percent.trim().parse().ok()?);
    let (counts, transfer) = counts.split_once(')')?;
    let (current, total) = counts.split_once('/')?;
    progress.current = current.parse().ok()?;
    progress.total = Some(total.parse().ok()?);
    if let Some((bytes, rate)) = transfer.strip_prefix(", ").and_then(|s| s.split_once(" | ")) {
        progress.bytes = Some(bytes.trim().to_owned());
        progress.rate = Some(rate.trim().to_owned());
    } else if transfer.starts_with(", completed with ") {
        progress.done = true;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_split_anywhere_gives_the_same_updates() {
        let out = b"remote: Counting objects:  25% (1/4)\rremote: Counting objects: 100% (4/4), done.\nFrom ../origin\n";
        let whole = ProgressParser::default().push(out);
        let mut parser = ProgressParser::default();
        let pieces: Vec<ProgressEvent> = out.chunks(3).flat_map(|c| parser.push(c)).collect();
        assert_eq!(pieces, whole);
        assert_eq!(whole.len(), 3);
    }
}
