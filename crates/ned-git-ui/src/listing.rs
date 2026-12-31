// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Batches contain complete records, but only the final `Ok(None)` confirms Git succeeded.
use std::sync::Arc;

use ned_base::Prio;
use ned_base::{BatchLimits, BatchSource, CancelToken, Merge, batch_channel};
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink};
use ned_core::{AsyncCx, CmdError};
use ned_git::{
    GitError, RepoHandle,
    cli::Invocation,
    repo::{StreamDecoder, StreamHandle, StreamQuery},
};
use tokio::sync::Notify;

struct Query(Invocation, u8);

impl StreamQuery for Query {
    type Batch = Records;

    fn invocation(&self) -> Invocation {
        self.0.clone()
    }

    fn decoder(&self) -> Box<dyn StreamDecoder<Records>> {
        Box::new(Decoder {
            separator: self.1,
            refs: self.0.args().iter().any(|arg| arg == crate::refs::FORMAT),
            tail: Vec::new(),
        })
    }
}

#[derive(Debug)]
struct Records(Vec<Vec<u8>>);

impl Merge for Records {
    fn weight(&self) -> usize {
        self.0.len()
    }
    fn merge(&mut self, mut later: Self) {
        self.0.append(&mut later.0);
    }
}

const RECORD_LIMIT: usize = 64 * 1024;

struct Decoder {
    separator: u8,
    refs: bool,
    tail: Vec<u8>,
}

impl StreamDecoder<Records> for Decoder {
    fn push(&mut self, bytes: &[u8]) -> Result<Option<Records>, GitError> {
        let mut records = Vec::new();
        for part in bytes.split_inclusive(|b| *b == self.separator) {
            let record = part.strip_suffix(&[self.separator]);
            let bytes = record.unwrap_or(part);
            let remaining = RECORD_LIMIT - self.tail.len();
            // Only the last field of refs::FORMAT is display text. Its parser rejects a row
            // missing any earlier field. Never turn a long path or tag into another name.
            if bytes.len() > remaining && !self.refs {
                return Err(GitError::Parse {
                    command: "listing".into(),
                    message: "oversized record".into(),
                });
            }
            self.tail.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
            if record.is_some() {
                records.push(std::mem::take(&mut self.tail));
            }
        }
        Ok((!records.is_empty()).then_some(Records(records)))
    }

    fn finish(self: Box<Self>) -> Result<Option<Records>, GitError> {
        if self.tail.is_empty() {
            Ok(None)
        } else {
            Err(GitError::Parse {
                command: "listing".into(),
                message: "incomplete final record".into(),
            })
        }
    }
}

pub(crate) struct Listing {
    handle: Option<StreamHandle>,
    source: BatchSource<Records>,
    wake: Arc<Notify>,
}

impl Listing {
    pub(crate) fn new(repo: &RepoHandle, args: &[&str], separator: u8, cancel: CancelToken) -> Self {
        Self::start(repo, Invocation::read(args.iter().copied()), separator, cancel)
    }

    pub(crate) fn start(repo: &RepoHandle, inv: Invocation, separator: u8, cancel: CancelToken) -> Self {
        let wake = Arc::new(Notify::new());
        let woken = Arc::clone(&wake);
        let (sink, source) = batch_channel(BatchLimits::ITEMS, Arc::new(move || woken.notify_one()));
        let handle = repo.stream(Query(inv, separator), sink, cancel);
        Self {
            handle: Some(handle),
            source,
            wake,
        }
    }

    /// Parse at most one candidate per record on the pool. Even a single read can contain more
    /// short records than the channel's merge limit, so split it before publishing any rows.
    pub(crate) async fn candidates(
        mut self,
        core: &AsyncCx,
        sink: &CandidateSink,
        cancel: &CancelToken,
        parse: impl Fn(&[Vec<u8>]) -> Vec<Candidate> + Clone + Send + 'static,
    ) -> Result<(), CmdError> {
        while !cancel.is_cancelled() {
            let Some(records) = self.next().await? else { break };
            let parse = parse.clone();
            let sink = sink.clone();
            let active = core
                .services()
                .cpu
                .run(Prio::Interactive, cancel.clone(), move |cancel| {
                    for chunk in records.chunks(BatchLimits::ITEMS.max_weight) {
                        if cancel.is_cancelled() {
                            return false;
                        }
                        let rows = parse(chunk);
                        if !rows.is_empty() && sink.push_blocking(CandidateBatch(rows)).is_err() {
                            return false;
                        }
                    }
                    true
                })
                .await;
            if !matches!(active, Ok(true)) {
                break;
            }
        }
        Ok(())
    }

    pub(crate) async fn next(&mut self) -> Result<Option<Vec<Vec<u8>>>, CmdError> {
        loop {
            if let Some(mut batch) = self.source.take() {
                return Ok(Some(std::mem::take(&mut batch.0)));
            }
            if self.source.is_finished() {
                if let Some(handle) = self.handle.take() {
                    handle.finished().await.map_err(crate::sections::git_error)?;
                }
                return Ok(None);
            }
            self.wake.notified().await;
        }
    }
}

impl Drop for Listing {
    fn drop(&mut self) {
        if let Some(handle) = &self.handle {
            handle.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_subject_is_bounded_across_chunks_and_the_next_ref_survives() {
        let mut decoder = Query(Invocation::read(["for-each-ref", crate::refs::FORMAT]), b'\n').decoder();
        let start = b"*\0refs/heads/main\0main\0abcd\0ab\0\0Long ";
        assert!(decoder.push(start).unwrap().is_none());
        for _ in 0..32 {
            assert!(decoder.push(&[b'x'; 4096]).unwrap().is_none());
        }
        let records = decoder
            .push(b"end\n \0refs/tags/v1\0v1\0cdef\0cd\0\0Next\n")
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(records.len(), 2);
        assert!(records[0].starts_with(start) && records[0].len() <= 64 * 1024);
        assert_eq!(records[1], b" \0refs/tags/v1\0v1\0cdef\0cd\0\0Next");
        assert!(decoder.finish().unwrap().is_none());
    }

    #[test]
    fn a_split_record_is_emitted_only_when_complete_and_partial_eof_fails() {
        let mut d = Box::new(Decoder {
            separator: 0,
            refs: false,
            tail: Vec::new(),
        });
        assert_eq!(d.push(b"a\0b").unwrap().unwrap().0, [b"a"]);
        assert_eq!(d.push(b"c\0x").unwrap().unwrap().0, [b"bc"]);
        assert!(d.finish().is_err());
    }
}
