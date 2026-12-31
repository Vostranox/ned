// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Apply streamed batches on the core's service lane with a 2 ms budget per call.
//! A resumable applier retains its batch credit until done, providing backpressure.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::{BatchLimits, BatchSink, BatchSource, InFlight, Merge, batch_channel};

use super::inbox::{CoreSender, WakeKey};
use crate::cx::Cx;
use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Progress {
    /// The applier finished the batch, returning its credit, or the stream has no more work ready.
    Done,
    /// More work can run in the same turn while the service budget lasts.
    More,
}

pub type Applier<T> = fn(&mut Cx<'_>, &mut T) -> Progress;

pub struct BatchApply<T: Merge + Send + 'static> {
    id: u64,
    source: BatchSource<T>,
    origin: &'static str,
    apply: Applier<T>,
    current: Option<InFlight<T>>,
}

impl<T: Merge + Send + 'static> fmt::Debug for BatchApply<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchApply")
            .field("id", &self.id)
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

/// Stream IDs double as wake keys and must be unique across the process.
static NEXT_STREAM: AtomicU64 = AtomicU64::new(1);

impl<T: Merge + Send + 'static> BatchApply<T> {
    pub fn new(
        core: &CoreSender,
        origin: &'static str,
        limits: BatchLimits,
        apply: Applier<T>,
    ) -> (BatchSink<T>, Self) {
        let id = NEXT_STREAM.fetch_add(1, Ordering::Relaxed);
        let waker = core.clone();
        let (sink, source) = batch_channel(limits, Arc::new(move || waker.wake(WakeKey::Stream(id))));
        let apply = Self {
            id,
            source,
            origin,
            apply,
            current: None,
        };
        (sink, apply)
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// The loop catches panics around each step, including calls into the applier.
    pub fn step(&mut self, cx: &mut Cx<'_>) -> Progress {
        if self.current.is_none() {
            self.current = self.source.take();
        }
        let Some(batch) = self.current.as_mut() else {
            return Progress::Done;
        };
        match (self.apply)(cx, batch) {
            Progress::Done => {
                // Dropping the batch returns its credit, so the producer may push again.
                self.current = None;
                if self.source.has_pending() {
                    Progress::More
                } else {
                    Progress::Done
                }
            }
            Progress::More => Progress::More,
        }
    }

    pub fn is_idle(&self) -> bool {
        self.current.is_none() && self.source.is_idle()
    }

    pub fn is_finished(&self) -> bool {
        self.current.is_none() && self.source.is_finished()
    }
}

pub trait StreamStep {
    fn id(&self) -> u64;
    fn origin(&self) -> &'static str;
    fn step(&mut self, cx: &mut Cx<'_>) -> Progress;
    /// An idle stream may still receive batches.
    fn is_idle(&self) -> bool;
    /// The loop drops finished streams without another step. A producer can end between
    /// steps, so notify any waiter before reporting completion.
    fn is_finished(&self) -> bool;

    /// Return true only when waiting on another thread so the headless harness can sleep.
    fn waits_elsewhere(&self) -> bool {
        false
    }
}

impl<T: Merge + Send + 'static> StreamStep for BatchApply<T> {
    fn id(&self) -> u64 {
        BatchApply::id(self)
    }

    fn origin(&self) -> &'static str {
        self.origin
    }

    fn step(&mut self, cx: &mut Cx<'_>) -> Progress {
        BatchApply::step(self, cx)
    }

    fn is_idle(&self) -> bool {
        BatchApply::is_idle(self)
    }

    fn is_finished(&self) -> bool {
        BatchApply::is_finished(self)
    }
}

#[derive(Default)]
pub(crate) struct Streams {
    attached: RefCell<BTreeMap<u64, Box<dyn StreamStep>>>,
    ready: RefCell<Vec<u64>>,
    stepping: Cell<bool>,
}

impl fmt::Debug for Streams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Streams")
            .field("attached", &self.attached.borrow().len())
            .field("ready", &self.ready.borrow())
            .finish()
    }
}

/// A stream is busy until its step returns or unwinds.
pub(crate) struct Stepping<'a>(&'a Cell<bool>);

impl Drop for Stepping<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl Streams {
    /// Attaches `stream` and marks it ready in case its producer already pushed a batch.
    pub(crate) fn attach(&self, stream: Box<dyn StreamStep>) {
        let id = stream.id();
        self.attached.borrow_mut().insert(id, stream);
        self.mark_ready(id);
    }

    pub(crate) fn mark_ready(&self, id: u64) {
        let mut ready = self.ready.borrow_mut();
        if !ready.contains(&id) {
            ready.push(id);
        }
    }

    pub(crate) fn has_ready(&self) -> bool {
        !self.ready.borrow().is_empty()
    }

    /// Takes the next stream with work out of the registry, for one step outside the registry's borrow.
    pub(crate) fn take_ready(&self) -> Option<(Box<dyn StreamStep>, Stepping<'_>)> {
        loop {
            let id = {
                let mut ready = self.ready.borrow_mut();
                if ready.is_empty() {
                    return None;
                }
                ready.remove(0)
            };
            if let Some(stream) = self.attached.borrow_mut().remove(&id) {
                self.stepping.set(true);
                return Some((stream, Stepping(&self.stepping)));
            }
        }
    }

    pub(crate) fn put_back(&self, stream: Box<dyn StreamStep>, progress: Progress) {
        if stream.is_finished() {
            return;
        }
        let id = stream.id();
        self.attached.borrow_mut().insert(id, stream);
        if progress == Progress::More {
            self.mark_ready(id);
        }
    }

    pub(crate) fn wait_elsewhere(&self) -> bool {
        !self.stepping.get()
            && self.ready.borrow().is_empty()
            && self
                .attached
                .borrow()
                .values()
                .all(|s| s.is_idle() || s.waits_elsewhere())
    }

    pub(crate) fn is_idle(&self) -> bool {
        !self.stepping.get()
            && self.ready.borrow().is_empty()
            && self.attached.borrow().values().all(|s| s.is_idle())
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
