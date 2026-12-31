// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::VecDeque;
use std::ptr::NonNull;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::runtime::ProtocolObject;
use objc2_metal::MTLDrawable;
use objc2_quartz_core::CACurrentMediaTime;
use raw_window_metal::DrawableReader;

use crate::gui::presentation::{HalSurface, Shown, given_up, instant_ago};

struct Pending {
    frame: u64,
    registered: Instant,
    time: Arc<OnceLock<Option<Instant>>>,
}

pub(crate) struct Stats {
    reader: DrawableReader,
    pending: VecDeque<Pending>,
}

impl Stats {
    /// Starts observing before wgpu acquires the first timed drawable.
    pub(crate) fn of(surface: &HalSurface) -> Option<Self> {
        Some(Self {
            reader: DrawableReader::new(&surface.render_layer().lock())?,
            pending: VecDeque::new(),
        })
    }

    #[allow(
        unsafe_code,
        reason = "Metal calls its copied block with the live presented drawable"
    )]
    pub(crate) fn presenting(&mut self, frame: u64) {
        let time = Arc::new(OnceLock::new());
        if let Some(drawable) = self.reader.current() {
            let result = Arc::clone(&time);
            let handler = RcBlock::new(move |drawable: NonNull<ProtocolObject<dyn MTLDrawable>>| {
                // SAFETY: Metal owns the drawable for the duration of its handler.
                let seconds = unsafe { drawable.as_ref() }.presentedTime();
                // Both timestamps are host time in seconds. Zero means the drawable was skipped.
                let at = if seconds > 0.0 {
                    Duration::try_from_secs_f64(CACurrentMediaTime() - seconds)
                        .ok()
                        .and_then(instant_ago)
                } else {
                    None
                };
                let _ = result.set(at);
            });
            // SAFETY: the block has MTLDrawablePresentedHandler's signature. Metal copies it before
            // returning. Its only capture owns the result slot even if the window closes meanwhile.
            unsafe { drawable.addPresentedHandler(RcBlock::as_ptr(&handler)) };
        } else {
            let _ = time.set(None);
        }
        self.pending.push_back(Pending {
            frame,
            registered: Instant::now(),
            time,
        });
    }

    pub(crate) fn waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn take(&mut self) -> Vec<Shown> {
        let now = Instant::now();
        let mut shown = Vec::new();
        // UiStats hands an untimed frame's keys to its successor. Deliver in submission order,
        // including when callbacks race or never arrive for an occluded window.
        while let Some(first) = self.pending.front() {
            let at = match first.time.get() {
                Some(time) => *time,
                None if given_up(first.registered, now) => None,
                None => break,
            };
            shown.push(Shown {
                frame: first.frame,
                at,
                refresh: None,
                direct: None,
            });
            self.pending.pop_front();
        }
        shown
    }
}
