// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Collect a source into one result. Completion at point must stay busy between batches
//! so `settle` waits for the whole prompt listing. Export refreshes can idle between batches.

use ned_base::BatchLimits;
use ned_core::Cx;
use ned_core::runtime::{BatchApply, Progress, StreamStep};
use tokio::sync::oneshot;

use super::{Candidate, CandidateBatch, CandidateSink, hand_over, take_handed};

pub(crate) struct Collect {
    inner: BatchApply<CandidateBatch>,
    origin: &'static str,
    wait_whole: bool,
    collected: Vec<Candidate>,
    keys: rustc_hash::FxHashMap<std::sync::Arc<str>, usize>,
    done: Option<oneshot::Sender<Vec<Candidate>>>,
}

pub(crate) fn start(
    cx: &mut Cx<'_>,
    origin: &'static str,
    wait_whole: bool,
) -> (CandidateSink, oneshot::Receiver<Vec<Candidate>>) {
    let core = cx.services().core.clone();
    let (sink, inner) = BatchApply::new(&core, origin, BatchLimits::ITEMS, hand_over);
    let (collect, finished) = Collect::new(inner, origin, wait_whole);
    cx.attach_stream(collect);
    (sink, finished)
}

impl Collect {
    fn new(
        inner: BatchApply<CandidateBatch>,
        origin: &'static str,
        wait_whole: bool,
    ) -> (Collect, oneshot::Receiver<Vec<Candidate>>) {
        let (done, finished) = oneshot::channel();
        let collect = Collect {
            inner,
            origin,
            wait_whole,
            collected: Vec::new(),
            keys: Default::default(),
            done: Some(done),
        };
        (collect, finished)
    }
}

impl StreamStep for Collect {
    fn id(&self) -> u64 {
        self.inner.id()
    }

    fn origin(&self) -> &'static str {
        self.origin
    }

    fn step(&mut self, cx: &mut Cx<'_>) -> Progress {
        let progress = self.inner.step(cx);
        if let Some(batch) = take_handed(cx) {
            batch.append_to(&mut self.collected, &mut self.keys);
        }
        if self.inner.is_finished()
            && let Some(done) = self.done.take()
        {
            // A newer refresh or cancellation may have dropped the receiver.
            let _ = done.send(std::mem::take(&mut self.collected));
        }
        progress
    }

    fn is_idle(&self) -> bool {
        if self.wait_whole {
            self.is_finished()
        } else {
            self.inner.is_idle()
        }
    }

    /// A producer can close between steps. The core must step once more to send the result.
    fn is_finished(&self) -> bool {
        self.inner.is_finished() && self.done.is_none()
    }
}
