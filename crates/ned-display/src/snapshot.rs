// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The core publishes at most one whole snapshot per batch.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use ned_base::{FrameId, InputSeq, InterruptReport, StageTimes};
use smallvec::SmallVec;

use crate::frame::FrameSnap;
use crate::hit::HoverSpan;
use crate::index::BufferIndex;
use crate::route::TermRoute;
use crate::style::StyleTable;

/// Only background batches wait for the UI to take the previous snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Urgency {
    Input,
    Background,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CorePhase {
    /// Before `startup.done`.
    #[default]
    Starting,
    Running,
    /// No further document changes are allowed.
    Exiting,
}

#[derive(Clone, Debug, Default)]
pub struct CoreStatus {
    pub phase: CorePhase,
    /// A contained panic happened; saving still works.
    pub tainted: bool,
    /// The command that holds the input gate, if one does.
    pub gate: Option<Arc<str>>,
    pub interrupt: Option<Arc<InterruptReport>>,
}

/// Keep the same receipt across replacement snapshots while the content stays visible.
/// A dropped snapshot never starts a reading interval.
#[derive(Clone, Debug)]
pub struct Presentation {
    pub frame: FrameId,
    at: Arc<OnceLock<Instant>>,
}

impl Presentation {
    pub fn new(frame: FrameId) -> Self {
        Self {
            frame,
            at: Arc::default(),
        }
    }

    pub fn shown(&self, now: Instant) {
        let _ = self.at.set(now);
    }

    pub fn first_shown(&self) -> Option<Instant> {
        self.at.get().copied()
    }
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub seq: u64,
    /// The newest input whose effects are included.
    pub input_seq: InputSeq,
    /// The newest input seen by the core. The terminal typing bypass waits for this sequence
    /// to catch up with the last input sent through the core.
    pub routed_seq: InputSeq,
    pub styles: Arc<StyleTable>,
    pub frames: SmallVec<[FrameSnap; 1]>,
    /// Send [`crate::UiMsg::QuestionShown`] when this frame shows the question or newly revealed choices.
    pub unseen_question: Option<(ned_base::FrameId, ned_base::PromptId)>,
    /// Mark only after a successful presentation of the corresponding frame.
    pub on_present: Vec<Presentation>,
    pub status: CoreStatus,
    pub term_route: Option<Arc<TermRoute>>,
    pub buffers: Arc<BufferIndex>,
    pub times: StageTimes,
    /// An intentionally frameless server keeps the UI loop and GPU resources alive.
    /// Otherwise an empty frame list means startup or exit.
    pub windowless: bool,
    pub hover: Option<HoverSpan>,
}
