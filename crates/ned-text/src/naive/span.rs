// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ops::Range;
use std::sync::Arc;

use ned_base::Pos;

use crate::change::ChangeSet;
use crate::span::{
    Inherit, SpanKeys, SpanOp, SpanPatch, SpanProps, apply_patch, guarded, is_bare, keys_of, overlay, same,
    select, surviving, unpatch,
};

type Run = (Range<Pos>, Arc<SpanProps>);

#[derive(Clone, Debug, Default)]
pub struct Spans {
    runs: Vec<Run>,
}

impl Spans {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn at(&self, p: Pos) -> Option<&SpanProps> {
        let i = self.runs.partition_point(|(r, _)| r.end <= p);
        self.runs
            .get(i)
            .filter(|(r, _)| r.start <= p)
            .map(|(_, props)| &**props)
    }

    pub fn runs(&self, r: Range<Pos>) -> impl Iterator<Item = (Range<Pos>, &SpanProps)> {
        self.slice(r).iter().map(|(run, props)| (run.clone(), &**props))
    }

    fn slice(&self, r: Range<Pos>) -> &[Run] {
        let first = self.runs.partition_point(|(run, _)| run.end <= r.start);
        let last = if r.is_empty() {
            self.runs.partition_point(|(run, _)| run.start <= r.start)
        } else {
            self.runs.partition_point(|(run, _)| run.start < r.end)
        };
        &self.runs[first..last.max(first)]
    }

    pub fn set(&mut self, r: Range<Pos>, patch: &SpanPatch) -> SpanOp {
        if r.is_empty() || patch.keys.is_empty() {
            return SpanOp::default();
        }
        self.split_at(r.start);
        self.split_at(r.end);
        let first = self.runs.partition_point(|(run, _)| run.end <= r.start);
        let last = self.runs.partition_point(|(run, _)| run.start < r.end);
        let mut inverse = Vec::new();
        let mut patched = Vec::new();
        let mut at = r.start;
        for (run, props) in self.runs.drain(first..last) {
            if at < run.start {
                inverse.push((at..run.start, unpatch(None, patch.keys)));
                patched.push((at..run.start, None));
            }
            inverse.push((run.clone(), unpatch(Some(&props), patch.keys)));
            at = run.end;
            patched.push((run, Some(props)));
        }
        if at < r.end {
            inverse.push((at..r.end, unpatch(None, patch.keys)));
            patched.push((at..r.end, None));
        }
        let new_runs = patched.into_iter().filter_map(|(range, old)| {
            let props = apply_patch(old.as_deref(), patch);
            (!is_bare(&props)).then(|| (range, Arc::new(props)))
        });
        self.runs.splice(first..first, new_runs);
        self.merge();
        SpanOp { patches: inverse }
    }

    pub fn restore(&mut self, op: &SpanOp) -> SpanOp {
        let inverses: Vec<SpanOp> = op
            .patches
            .iter()
            .map(|(range, patch)| self.set(range.clone(), patch))
            .collect();
        SpanOp {
            patches: inverses.into_iter().rev().flat_map(|op| op.patches).collect(),
        }
    }

    pub fn extract(&self, r: Range<Pos>, exclude: SpanKeys) -> Vec<(Range<Pos>, SpanProps)> {
        if r.is_empty() {
            return Vec::new();
        }
        self.runs(r.clone())
            .filter_map(|(run, props)| {
                let kept = select(props, keys_of(props) - exclude);
                let start = run.start.max(r.start) - r.start;
                let end = run.end.min(r.end) - r.start;
                (start < end && !is_bare(&kept)).then_some((start..end, kept))
            })
            .collect()
    }

    pub fn has_guards(&self) -> bool {
        self.runs.iter().any(|(_, p)| guarded(p))
    }

    /// Front-sticky properties win when both neighbours supply the same property.
    pub fn apply(&mut self, cs: &ChangeSet, inherit: Inherit) {
        if cs.is_empty() {
            return;
        }
        let mut mapped: Vec<Run> = Vec::with_capacity(self.runs.len());
        for (run, props) in self.runs.drain(..) {
            surviving(cs, run, |piece| mapped.push((piece, props.clone())));
        }
        self.runs = mapped;
        if inherit == Inherit::Sticky {
            for i in 0..cs.edits().len() {
                let inserted = cs.post_range(i);
                if !inserted.is_empty() {
                    self.inherit(inserted);
                }
            }
        }
        self.merge();
    }

    fn inherit(&mut self, inserted: Range<Pos>) {
        let before = inserted.start.checked_sub(1).and_then(|p| self.at(p));
        let after = self.at(inserted.end);
        let mut props = match (before, after) {
            (Some(before), _) => select(before, keys_of(before) - before.sticky.rear_nonsticky),
            (None, Some(after)) => select(after, SpanKeys::empty()),
            (None, None) => return,
        };
        if let Some(after) = after {
            props = overlay(props, after, keys_of(after) & after.sticky.front);
        }
        if !is_bare(&props) {
            let i = self.runs.partition_point(|(run, _)| run.end <= inserted.start);
            self.runs.insert(i, (inserted, Arc::new(props)));
        }
    }

    fn split_at(&mut self, p: Pos) {
        let i = self.runs.partition_point(|(run, _)| run.end <= p);
        if let Some((run, props)) = self.runs.get_mut(i)
            && run.start < p
        {
            let right = (p..run.end, Arc::clone(props));
            run.end = p;
            self.runs.insert(i + 1, right);
        }
    }

    fn merge(&mut self) {
        let mut merged: Vec<Run> = Vec::with_capacity(self.runs.len());
        for run in self.runs.drain(..) {
            match merged.last_mut() {
                Some(last) if last.0.end == run.0.start && same(&last.1, &run.1) => last.0.end = run.0.end,
                _ => merged.push(run),
            }
        }
        self.runs = merged;
    }
}
