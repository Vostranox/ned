// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned.input.feed` appends replayed keys to the input lane. Nested macros use `FrontQueue`
//! so they run before the rest of the enclosing replay.

use std::cell::RefCell;
use std::collections::VecDeque;

use ned_base::InputSeq;
use ned_display::{
    InputEvent, InputOrigin, KeyInput, KeyOrText, KeyParseError, KeyboardOpts, UiMsg, WeakInputSender,
    chord_of,
};

use crate::registry::{RegisterError, Registrar};

#[derive(Debug, thiserror::Error)]
pub enum FeedError {
    #[error("{0}")]
    Keys(#[from] KeyParseError),
    #[error("the input lane is closed")]
    Closed {
        /// How many presses reached the lane before it closed.
        delivered: usize,
    },
}

#[derive(Clone, Debug)]
pub struct InputFeed {
    lane: WeakInputSender,
}

impl InputFeed {
    /// A strong sender here would keep the editor's own input lane alive.
    pub fn new(lane: WeakInputSender) -> Self {
        Self { lane }
    }

    pub(crate) fn close_window(&self, frame: ned_base::FrameId, attachment: u64) {
        if let Some(lane) = self.lane.upgrade() {
            lane.send(UiMsg::Lifecycle(ned_display::LifecycleEvent::CloseRequested {
                frame,
                attachment,
            }));
        }
    }

    /// A bad description sends nothing. A closed lane can leave a partial replay.
    pub fn keys(&self, spec: &str) -> Result<usize, FeedError> {
        let opts = KeyboardOpts::default();
        let presses: Vec<(KeyInput, KeyOrText)> = KeyInput::try_spec(spec)?
            .into_iter()
            .filter_map(|key| chord_of(&key, &opts).map(|chord| (key, chord)))
            .collect();
        self.presses(&presses)
    }

    /// Replay the chords the dispatcher saw when recording the macro.
    pub fn presses(&self, presses: &[(KeyInput, KeyOrText)]) -> Result<usize, FeedError> {
        if presses.is_empty() {
            return Ok(0);
        }
        let lane = self.lane.upgrade().ok_or(FeedError::Closed { delivered: 0 })?;
        for (delivered, (key, chord)) in presses.iter().enumerate() {
            lane.try_send(replayed(key.clone(), chord.clone()))
                .map_err(|_| FeedError::Closed { delivered })?;
        }
        Ok(presses.len())
    }

    /// A single character can match a key binding. Longer text uses the printable slot.
    pub fn text(&self, text: &str) -> Result<(), FeedError> {
        let closed = FeedError::Closed { delivered: 0 };
        let lane = self.lane.upgrade().ok_or(FeedError::Closed { delivered: 0 })?;
        lane.try_send(replayed(
            KeyInput::text_only(text),
            KeyOrText::Text(Box::from(text)),
        ))
        .map_err(|_| closed)
    }
}

#[derive(Debug, Default)]
pub(crate) struct FrontQueue(RefCell<VecDeque<UiMsg>>);

impl FrontQueue {
    pub(crate) fn push_first(&self, inputs: impl DoubleEndedIterator<Item = (KeyInput, KeyOrText)>) {
        self.prepend(inputs.map(|(key, chord)| replayed(key, chord)));
    }

    pub(crate) fn prepend(&self, inputs: impl DoubleEndedIterator<Item = UiMsg>) {
        let mut front = self.0.borrow_mut();
        for msg in inputs.rev() {
            front.push_front(msg);
        }
    }

    pub(crate) fn take(&self) -> VecDeque<UiMsg> {
        self.0.take()
    }

    pub(crate) fn pop(&self) -> Option<UiMsg> {
        self.0.borrow_mut().pop_front()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }
}

/// Replayed input stays out of the UI's latency accounting.
fn replayed(key: KeyInput, chord: KeyOrText) -> UiMsg {
    UiMsg::Input(InputEvent::Key {
        seq: InputSeq::default(),
        key,
        chord,
        interrupt: None,
        bypassed: false,
        origin: InputOrigin::Replay,
    })
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_display::{KeyInput, KeyboardOpts, chord_of, input_lane};

    use super::{FeedError, InputFeed};

    fn presses(spec: &str) -> Vec<(KeyInput, ned_display::KeyOrText)> {
        let opts = KeyboardOpts::default();
        KeyInput::try_spec(spec)
            .expect("keys")
            .into_iter()
            .filter_map(|key| chord_of(&key, &opts).map(|chord| (key, chord)))
            .collect()
    }

    #[test]
    fn a_lane_closing_midway_reports_the_presses_delivered_and_the_tap_sees_each() {
        use std::sync::{Arc, Mutex};
        let (sender, lane) = input_lane();
        let lane = Arc::new(Mutex::new(Some(lane)));
        let seen = Arc::new(Mutex::new(0_usize));
        let (closing, counting) = (Arc::clone(&lane), Arc::clone(&seen));
        let sender = sender.tapped(Arc::new(move |_| {
            let mut seen = counting.lock().expect("unpoisoned");
            *seen += 1;
            if *seen == 2 {
                closing.lock().expect("unpoisoned").take();
            }
        }));
        let feed = InputFeed::new(sender.downgrade());
        assert!(matches!(
            feed.presses(&presses("a b c")),
            Err(FeedError::Closed { delivered: 1 })
        ));
        assert_eq!(
            *seen.lock().expect("unpoisoned"),
            2,
            "the tap saw the press that found the lane closed"
        );
        assert!(lane.lock().expect("unpoisoned").is_none());
    }
}
