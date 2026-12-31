// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::backend::TermSize;

/// Bound the lock hold for a read. Stop at storage page boundaries too,
/// so at most one compressed page needs restoring.
pub const PAGE_ROWS: u32 = 256;

/// The exclusive end of a page read. It can precede `rows.start` if the screen has shrunk.
pub(crate) fn page_end(rows: &Range<u32>, total_rows: u32) -> u32 {
    rows.end.min(total_rows).min(rows.start.saturating_add(PAGE_ROWS))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Compression {
    Unsupported,
    /// A verification pass may still be due after the last page.
    Pending,
    Complete,
}

/// Only changes in these counters are meaningful.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CompressionActivity {
    /// Changes when output, scrolling, an erase or a resize changed the scrollback.
    pub output: u64,
    /// Reads may have restored compressed pages.
    pub reads: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchStatus {
    Running,
    /// It needs another step to see new terminal contents.
    FeedRequired,
    /// Caught up with the terminal, or no search runs.
    Complete,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RowFacts {
    /// The row continues on the next one (soft wrap).
    pub soft_wrapped: bool,
    /// The last cell fills a gap before a wide character and contributes no space to the text.
    pub wide_wrapped: bool,
    /// The row continues the previous one.
    pub wrap_continuation: bool,
    pub prompt: PromptRow,
    pub hyperlink: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PromptRow {
    #[default]
    None,
    /// Prompt navigation skips these rows when `wrap_continuation` is set.
    Prompt,
    Continuation,
}

/// Keep only the latest size to skip intermediate reflows.
#[derive(Debug, Default)]
pub struct ResizeSlot(AtomicU64);

impl ResizeSlot {
    /// Requests `size`, replacing a request not taken yet. Cell sizes above 65 535 pixels are clamped.
    pub fn post(&self, size: TermSize) {
        let px = |v: u32| u64::from(u16::try_from(v).unwrap_or(u16::MAX));
        let packed = u64::from(size.cols)
            | u64::from(size.rows) << 16
            | px(size.cell_width) << 32
            | px(size.cell_height) << 48;
        self.0.store(packed, Ordering::Release);
    }

    pub fn take(&self) -> Option<TermSize> {
        let packed = self.0.swap(0, Ordering::AcqRel);
        (packed != 0).then(|| {
            let field = |at: u32| (packed >> at) as u16;
            TermSize::new(field(0), field(16), u32::from(field(32)), u32::from(field(48)))
        })
    }

    pub fn is_pending(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }
}

/// Compress during continuous output. After reads alone, wait for a quiet period
/// to avoid recompressing the same pages while browsing history.
/// libghostty only compresses on request, so wake at [`Self::next_step`] even after output stops.
#[derive(Clone, Debug, Default)]
pub struct CompressionPacer {
    seen: Option<CompressionActivity>,
    pending: bool,
    reads_settle: Option<Instant>,
    unsupported: bool,
    last_step: Option<Instant>,
}

impl CompressionPacer {
    pub const INTERVAL: Duration = Duration::from_millis(4);

    pub const READ_QUIET: Duration = Duration::from_secs(1);

    /// The time budget per wakeup, measured on the real clock. A step can finish past the deadline.
    /// One page can use the whole budget, but a pass over compressed pages can finish in one wakeup.
    pub const STEP_BUDGET: Duration = Duration::from_micros(250);

    pub fn due(&mut self, activity: CompressionActivity, now: Instant) -> bool {
        match self.seen {
            Some(seen) if seen == activity => {}
            Some(seen) if seen.output == activity.output => self.reads_settle = Some(now + Self::READ_QUIET),
            _ => self.pending = true,
        }
        self.seen = Some(activity);
        if self.reads_settle.is_some_and(|settle| now >= settle) {
            self.reads_settle = None;
            self.pending = true;
        }
        self.pending
            && !self.unsupported
            && self
                .last_step
                .is_none_or(|last| now.duration_since(last) >= Self::INTERVAL)
    }

    pub fn step(&mut self, now: Instant, step: impl FnMut() -> Compression) -> Compression {
        let started = Instant::now();
        self.step_until(now, step, || started.elapsed())
    }

    fn step_until(
        &mut self,
        now: Instant,
        mut step: impl FnMut() -> Compression,
        mut elapsed: impl FnMut() -> Duration,
    ) -> Compression {
        let result = loop {
            let result = step();
            if result != Compression::Pending || elapsed() >= Self::STEP_BUDGET {
                break result;
            }
        };
        self.stepped(result, now);
        result
    }

    /// `Unsupported` disables further attempts for the lifetime of this pacer.
    pub fn stepped(&mut self, result: Compression, now: Instant) {
        self.last_step = Some(now);
        self.pending = result == Compression::Pending;
        self.unsupported |= result == Compression::Unsupported;
    }

    pub fn next_step(&self) -> Option<Instant> {
        if self.unsupported {
            None
        } else if self.pending {
            Some(
                self.last_step
                    .map_or_else(Instant::now, |last| last + Self::INTERVAL),
            )
        } else {
            self.reads_settle
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(n: u64) -> CompressionActivity {
        CompressionActivity { output: n, reads: 0 }
    }

    #[test]
    fn compression_follows_activity_at_a_bounded_rate() {
        let mut pacer = CompressionPacer::default();
        let start = Instant::now();
        assert!(pacer.due(output(1), start));
        pacer.stepped(Compression::Pending, start);
        assert!(
            !pacer.due(output(2), start + Duration::from_millis(1)),
            "too soon after a step"
        );
        assert!(pacer.due(output(2), start + CompressionPacer::INTERVAL));
        pacer.stepped(Compression::Complete, start + CompressionPacer::INTERVAL);
        assert!(
            !pacer.due(output(2), start + Duration::from_secs(1)),
            "nothing new since the pass ended"
        );
        assert_eq!(pacer.next_step(), None);
        assert!(pacer.due(output(3), start + Duration::from_secs(1)));
        pacer.stepped(Compression::Pending, start + Duration::from_secs(1));
        assert_eq!(
            pacer.next_step(),
            Some(start + Duration::from_secs(1) + CompressionPacer::INTERVAL)
        );
        pacer.stepped(Compression::Unsupported, start + Duration::from_secs(2));
        assert!(
            !pacer.due(output(4), start + Duration::from_secs(3)),
            "unsupported stays off"
        );
        assert_eq!(pacer.next_step(), None);
    }
}
