// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Chained undo resumes before the last step visited. After a break, undo starts at the
//! newest step and can undo an undo. Redo removes the steps it reverts.
//! Each step starts where the preceding one ended.
//! Pruning raises the floor so surviving step indices stay valid.

use std::collections::VecDeque;
use std::mem::size_of;

use super::NodeIx;

pub(crate) const STEP_BYTES: usize = size_of::<Step>();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub(crate) from: NodeIx,
    pub(crate) to: NodeIx,
    pub(crate) kind: StepKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepKind {
    /// Merging into the tip adds no step.
    Commit,
    Undo {
        /// The index of the oldest step the undo walked back to; the chain continues before it.
        resume: usize,
    },
    /// A buffer undo that walked to the parent without starting a log-based undo chain.
    BufferUndo,
    /// Region undo creates a node that redo can revert and plain undo treats as a change.
    Region,
    Goto,
}

impl StepKind {
    pub(crate) fn undoes(self) -> bool {
        matches!(
            self,
            StepKind::Undo { .. } | StepKind::BufferUndo | StepKind::Region
        )
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Log {
    steps: VecDeque<Step>,
    floor: usize,
}

impl Log {
    pub(crate) fn end(&self) -> usize {
        self.floor + self.steps.len()
    }

    pub(crate) fn floor(&self) -> usize {
        self.floor
    }

    pub(crate) fn get(&self, i: usize) -> Option<Step> {
        self.steps.get(i.checked_sub(self.floor)?).copied()
    }

    pub(crate) fn len(&self) -> usize {
        self.steps.len()
    }

    pub(crate) fn bytes(&self) -> usize {
        self.steps.len() * STEP_BYTES
    }

    pub(crate) fn last(&self) -> Option<Step> {
        self.steps.back().copied()
    }

    pub(crate) fn push(&mut self, step: Step) {
        self.steps.push_back(step);
    }

    pub(crate) fn truncate(&mut self, end: usize) {
        self.steps.truncate(end.saturating_sub(self.floor));
    }

    pub(crate) fn raise_floor(&mut self, floor: usize) {
        let drop = floor.saturating_sub(self.floor).min(self.steps.len());
        self.steps.drain(..drop);
        self.floor += drop;
    }

    pub(crate) fn oldest_first(&self) -> impl Iterator<Item = (usize, Step)> + '_ {
        let floor = self.floor;
        self.steps
            .iter()
            .enumerate()
            .map(move |(i, &step)| (floor + i, step))
    }
}
