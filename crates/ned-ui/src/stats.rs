// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Key-to-present ends at the first presented snapshot whose `input_seq` includes the key.
//! Key-to-screen also includes the delay until the display shows it.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ned_base::InputSeq;
use ned_base::budget::{self, SpanId};
use ned_platform::gui::presentation::Shown;
use ned_render::FrameStats;

/// Bound the backlog in case the core never answers.
const PENDING_KEYS: usize = 256;

/// Presentation feedback may never arrive for some frames.
const PENDING_FRAMES: usize = 64;

#[derive(Debug)]
struct OnTheWay {
    window: u64,
    frame: u64,
    presented: Instant,
    /// When each key was sent, and whether it was handed on from an earlier frame that got no time.
    keys: Vec<(Instant, bool)>,
}

#[derive(Debug, Default)]
pub struct UiStats {
    pub frames: u64,
    /// From the process start to the first frame.
    pub first_frame: Option<Duration>,
    pub last_prepare: FrameStats,
    pub last_key_to_present: Option<Duration>,
    keys: VecDeque<(InputSeq, Instant)>,
    on_the_way: VecDeque<OnTheWay>,
    carried: Vec<(u64, Vec<(Instant, bool)>)>,
    last_shown: Vec<(u64, Instant)>,
    /// Keys timed with a later frame than their own ([`UiStats::shown`]), each counted once.
    pub keys_carried: u64,
    pub keys_discarded: u64,
}

impl UiStats {
    /// Surface frame numbers start over when a new target replaces this one.
    pub(crate) fn retire(&mut self, window: u64) {
        self.on_the_way.retain(|frame| frame.window != window);
        self.carried.retain(|(id, _)| *id != window);
        self.last_shown.retain(|(id, _)| *id != window);
    }

    pub fn key_sent(&mut self, seq: InputSeq, at: Instant) {
        if self.keys.len() == PENDING_KEYS {
            self.keys.pop_front();
        }
        self.keys.push_back((seq, at));
    }

    pub fn awaits_key(&self) -> bool {
        !self.keys.is_empty()
    }

    /// `timed` pairs the window and frame numbers for presentation feedback.
    pub fn presented(&mut self, input_seq: InputSeq, now: Instant, timed: Option<(u64, u64)>) {
        self.frames += 1;
        let mut keys = Vec::new();
        while let Some(&(seq, at)) = self.keys.front() {
            if seq > input_seq {
                break;
            }
            self.last_key_to_present = Some(now.saturating_duration_since(at));
            keys.push((at, false));
            self.keys.pop_front();
        }
        if let Some((window, frame)) = timed {
            if let Some(i) = self.carried.iter().position(|(w, _)| *w == window) {
                let (_, mut older) = self.carried.swap_remove(i);
                older.append(&mut keys);
                keys = older;
            }
            if self.on_the_way.len() == PENDING_FRAMES
                && let Some(dropped) = self.on_the_way.pop_front()
            {
                self.carry(dropped.window, dropped.keys);
            }
            self.keys_discarded += trim(&mut keys);
            self.on_the_way.push_back(OnTheWay {
                window,
                frame,
                presented: now,
                keys,
            });
        }
    }

    /// When a frame lacks a timestamp, the next timed frame in that window gives an upper
    /// bound on key latency. Dropping those samples would exclude slow keys.
    pub fn shown(&mut self, window: u64, shown: &Shown) {
        let Some(index) = self
            .on_the_way
            .iter()
            .position(|f| f.window == window && f.frame == shown.frame)
        else {
            return;
        };
        let Some(frame) = self.on_the_way.remove(index) else {
            return;
        };
        let Some(at) = shown.at else {
            self.carry(window, frame.keys);
            return;
        };
        match self.last_shown.iter_mut().find(|(w, _)| *w == window) {
            Some((_, last)) => {
                budget::record(SpanId::UiShownGap, at.saturating_duration_since(*last));
                *last = at;
            }
            None => self.last_shown.push((window, at)),
        }
        budget::record(SpanId::UiScanout, at.saturating_duration_since(frame.presented));
        for (key, _) in frame.keys {
            budget::record(SpanId::KeyToScanout, at.saturating_duration_since(key));
        }
    }

    fn carry(&mut self, window: u64, mut keys: Vec<(Instant, bool)>) {
        if keys.is_empty() {
            return;
        }
        for (_, carried) in keys.iter_mut().filter(|(_, carried)| !*carried) {
            *carried = true;
            self.keys_carried += 1;
            budget::record(SpanId::KeyCarried, Duration::ZERO);
        }
        if let Some(next) = self.on_the_way.iter_mut().find(|f| f.window == window) {
            keys.append(&mut next.keys);
            self.keys_discarded += trim(&mut keys);
            next.keys = keys;
        } else if let Some((_, waiting)) = self.carried.iter_mut().find(|(w, _)| *w == window) {
            waiting.append(&mut keys);
            self.keys_discarded += trim(waiting);
        } else {
            self.carried.push((window, keys));
        }
    }
}

fn trim(keys: &mut Vec<(Instant, bool)>) -> u64 {
    let dropped = keys.len().saturating_sub(PENDING_KEYS);
    keys.drain(..dropped);
    dropped as u64
}
