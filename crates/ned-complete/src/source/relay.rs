// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Merge streams in source order. Later parts leave batches in their bounded streams
//! until the preceding part wakes them.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BatchLimits, TryPushError};
use ned_core::Cx;
use ned_core::runtime::{BatchApply, CoreSender, Progress, StreamStep, WakeKey};
use ned_match::Pattern;

use super::{CandidateBatch, CandidateSink, hand_over, take_handed};

#[derive(Clone, Debug, Default)]
pub(crate) struct PartTags {
    pub(crate) group: Option<Arc<str>>,
    pub(crate) narrow: Option<char>,
}

struct Merge {
    out: CandidateSink,
    next: usize,
    streams: Vec<u64>,
    core: CoreSender,
}

pub(crate) fn open(cx: &mut Cx<'_>, out: CandidateSink, tags: Vec<PartTags>) -> Vec<CandidateSink> {
    let core = cx.services().core.clone();
    let streams: Vec<_> = tags
        .iter()
        .map(|_| BatchApply::new(&core, "complete.relay", BatchLimits::ITEMS, hand_over))
        .collect();
    let merge = Rc::new(RefCell::new(Merge {
        out,
        next: 0,
        streams: streams.iter().map(|(_, apply)| apply.id()).collect(),
        core,
    }));
    streams
        .into_iter()
        .zip(tags)
        .enumerate()
        .map(|(index, ((sink, apply), tags))| {
            cx.attach_stream(PartStream {
                inner: apply,
                index,
                tags,
                held: None,
                merge: Rc::clone(&merge),
            });
            sink
        })
        .collect()
}

struct PartStream {
    inner: BatchApply<CandidateBatch>,
    index: usize,
    tags: PartTags,
    held: Option<CandidateBatch>,
    merge: Rc<RefCell<Merge>>,
}

impl PartStream {
    fn tag(&self, batch: &mut CandidateBatch) {
        for candidate in &mut batch.0 {
            if candidate.group.is_none() {
                candidate.group.clone_from(&self.tags.group);
            }
            candidate.narrow = candidate.narrow.or(self.tags.narrow);
        }
    }
}

impl StreamStep for PartStream {
    fn id(&self) -> u64 {
        self.inner.id()
    }

    fn origin(&self) -> &'static str {
        "complete.relay"
    }

    fn step(&mut self, cx: &mut Cx<'_>) -> Progress {
        let mut merge = self.merge.borrow_mut();
        if merge.out.is_closed() {
            for &stream in &merge.streams[merge.next..] {
                merge.core.wake(WakeKey::Stream(stream));
            }
            merge.next = merge.streams.len();
            return Progress::Done;
        }
        if self.index != merge.next {
            return Progress::Done;
        }
        let progress = if self.held.is_none() {
            let progress = self.inner.step(cx);
            self.held = take_handed(cx).map(|mut batch| {
                self.tag(&mut batch);
                batch
            });
            progress
        } else {
            // Input may already have arrived while the previous batch waited for room.
            Progress::More
        };
        if let Some(batch) = self.held.take() {
            match merge.out.try_push(batch) {
                Ok(()) => {}
                Err(TryPushError::Full(batch)) => {
                    self.held = Some(batch);
                    return Progress::More;
                }
                Err(TryPushError::Closed(_)) => return Progress::More,
            }
        }
        if self.inner.is_finished() {
            merge.next += 1;
            if let Some(&stream) = merge.streams.get(merge.next) {
                // The next part may already have received its last batch while waiting its turn.
                merge.core.wake(WakeKey::Stream(stream));
            }
        }
        progress
    }

    fn is_idle(&self) -> bool {
        self.index != self.merge.borrow().next || (self.inner.is_idle() && self.held.is_none())
    }

    // The producer can close after a step checks for the end. Keep this stream until a step
    // has actually woken its successor.
    fn is_finished(&self) -> bool {
        self.index < self.merge.borrow().next
    }
}

pub(crate) fn filtered(cx: &mut Cx<'_>, out: CandidateSink, filter: &str) -> CandidateSink {
    if filter.trim().is_empty() {
        return out;
    }
    let pattern = Pattern::compile(filter, &crate::input::pattern_config(cx.editor()));
    if pattern.has_annotation_components() {
        // A later keyed revision can supply or remove the only annotation in the list.
        let (sink, rows) = super::collect::start(cx, "complete.filter", false);
        cx.spawn(
            ned_core::runtime::task::TaskScope::Detached,
            "complete.filter",
            move |_| {
                Box::pin(async move {
                    let Ok(rows) = rows.await else { return };
                    let annotated = rows.iter().any(|row| row.annotation.is_some());
                    let mut rows = rows.into_iter();
                    loop {
                        let batch: Vec<_> = rows.by_ref().take(BatchLimits::ITEMS.max_weight).collect();
                        if batch.is_empty() {
                            break;
                        }
                        let kept = matching(&pattern, batch, annotated);
                        if !kept.is_empty() && out.push(CandidateBatch(kept)).await.is_err() {
                            break;
                        }
                    }
                    out.close();
                })
            },
        );
        return sink;
    }
    let core = cx.services().core.clone();
    let (sink, apply) = BatchApply::new(&core, "complete.filter", BatchLimits::ITEMS, hand_over);
    cx.attach_stream(FilterStream {
        inner: apply,
        out: Some(out),
        pattern,
        held: VecDeque::new(),
    });
    sink
}

fn matching(pattern: &Pattern, rows: Vec<super::Candidate>, annotated: bool) -> Vec<super::Candidate> {
    let keep = ned_match::filter(pattern, rows.iter().map(|c| &*c.text));
    let mut candidates = rows.into_iter().map(Some).collect::<Vec<_>>();
    keep.into_iter()
        .filter_map(|i| candidates.get_mut(i as usize).and_then(Option::take))
        .filter(|candidate| !annotated || pattern.matches_annotation(candidate.annotation.as_deref()))
        .collect()
}

struct FilterStream {
    inner: BatchApply<CandidateBatch>,
    out: Option<CandidateSink>,
    pattern: Pattern,
    held: VecDeque<CandidateBatch>,
}

impl FilterStream {
    fn flush(&mut self) -> bool {
        while let Some(batch) = self.held.pop_front() {
            let Some(out) = &self.out else {
                self.held.clear();
                return true;
            };
            match out.try_push(batch) {
                Ok(()) => {}
                Err(TryPushError::Full(batch)) => {
                    self.held.push_front(batch);
                    return false;
                }
                Err(TryPushError::Closed(_)) => {
                    self.out = None;
                    self.held.clear();
                }
            }
        }
        true
    }
}

impl StreamStep for FilterStream {
    fn id(&self) -> u64 {
        self.inner.id()
    }

    fn origin(&self) -> &'static str {
        "complete.filter"
    }

    fn step(&mut self, cx: &mut Cx<'_>) -> Progress {
        let progress = self.inner.step(cx);
        if let Some(batch) = take_handed(cx) {
            let kept = matching(&self.pattern, batch.0, false);
            if !kept.is_empty() {
                self.held.push_back(CandidateBatch(kept));
            }
        }
        let flushed = self.flush();
        if self.inner.is_finished() && self.held.is_empty() {
            // Dropping the last sink tells the caller there are no more matches.
            self.out = None;
        }
        match (flushed, progress) {
            (false, _) | (true, Progress::More) => Progress::More,
            (true, Progress::Done) => Progress::Done,
        }
    }

    fn is_idle(&self) -> bool {
        self.inner.is_idle() && self.held.is_empty()
    }

    fn is_finished(&self) -> bool {
        self.inner.is_finished() && self.held.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use ned_core::runtime::service_lane;

    use super::*;

    #[test]
    fn later_parts_stop_taking_input_until_the_first_finishes() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let (sinks, mut rows) = h.update(|cx| {
            let (out, rows) = super::super::collect::start(cx, "test", false);
            (open(cx, out, vec![PartTags::default(); 2]), rows)
        });
        let row = |name| super::super::Candidate::new(name);
        let full = CandidateBatch(vec![row("later"); BatchLimits::ITEMS.max_weight]);
        assert!(sinks[1].try_push(full).is_ok());
        h.settle();
        assert!(matches!(
            sinks[1].try_push(CandidateBatch(vec![row("overflow")])),
            Err(TryPushError::Full(_))
        ));
        assert!(sinks[0].try_push(CandidateBatch(vec![row("first")])).is_ok());
        drop(sinks);
        h.settle();
        let rows = rows.try_recv().expect("both streams finished");
        assert_eq!(rows.len(), BatchLimits::ITEMS.max_weight + 1);
        assert_eq!(&*rows[0].text, "first");
        assert_eq!(&*rows[1].text, "later");
    }

    #[test]
    fn a_part_finishes_once_its_step_saw_the_end() {
        let (core, _lane) = service_lane();
        let (out, _session) = BatchApply::new(&core, "session", BatchLimits::ITEMS, hand_over);
        let (sink, inner) = BatchApply::new(&core, "part", BatchLimits::ITEMS, hand_over);
        let merge = Merge {
            out,
            next: 0,
            streams: vec![inner.id()],
            core,
        };
        let part = PartStream {
            inner,
            index: 0,
            held: None,
            tags: PartTags::default(),
            merge: Rc::new(RefCell::new(merge)),
        };
        sink.close();
        assert!(!part.is_finished(), "the merge still waits for the part");
    }
}
