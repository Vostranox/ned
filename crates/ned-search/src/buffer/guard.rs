// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A halted rope cursor presents a false end of text, so discard any match from that call.
//! Backtracking searches can only stop between engine calls.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use ned_base::CancelToken;
use regex_cursor::{Cursor, RopeyCursor};

use crate::regex::RegexError;

/// Each call typically covers a rope chunk (about 1 KiB) or a line.
const CALLS_PER_LOOK: u32 = 8;

/// Leave larger backtracking searches to the CPU pool because they cannot be interrupted.
const SYNC_FANCY_BYTES: usize = 8 << 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Halt {
    Deadline,
    Cancelled,
    /// An earlier segment of a parallel search found a match, so this segment's result is moot.
    Outrun,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    Halted(Halt),
    Regex(RegexError),
}

impl From<Halt> for Stop {
    fn from(halt: Halt) -> Self {
        Stop::Halted(halt)
    }
}

impl From<RegexError> for Stop {
    fn from(e: RegexError) -> Self {
        Stop::Regex(e)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Guard<'a> {
    deadline: Option<Instant>,
    cancel: Option<&'a CancelToken>,
    /// The best segment of a parallel search so far, and this guard's segment.
    outrun: Option<(&'a AtomicUsize, usize)>,
    calls: Cell<u32>,
    halted: Cell<Option<Halt>>,
}

impl<'a> Guard<'a> {
    pub(crate) fn none() -> Self {
        Guard::default()
    }

    pub(crate) fn until(deadline: Option<Instant>) -> Self {
        Guard {
            deadline,
            ..Guard::default()
        }
    }

    pub(crate) fn token(cancel: &'a CancelToken) -> Self {
        Guard {
            cancel: Some(cancel),
            ..Guard::default()
        }
    }

    pub(crate) fn outrun_by(self, best: &'a AtomicUsize, segment: usize) -> Self {
        Guard {
            outrun: Some((best, segment)),
            ..self
        }
    }

    /// Checks are sampled. Once halted, the guard stays halted.
    pub(crate) fn halted(&self) -> bool {
        if self.halted.get().is_some() {
            return true;
        }
        let calls = self.calls.get();
        self.calls.set((calls + 1) % CALLS_PER_LOOK);
        calls == 0 && self.look()
    }

    fn look(&self) -> bool {
        let halt = if self.cancel.is_some_and(CancelToken::is_cancelled) {
            Some(Halt::Cancelled)
        } else if self
            .outrun
            .is_some_and(|(best, segment)| best.load(Ordering::Relaxed) < segment)
        {
            Some(Halt::Outrun)
        } else if self.deadline.is_some_and(|d| Instant::now() >= d) {
            Some(Halt::Deadline)
        } else {
            None
        };
        self.halted.set(halt);
        halt.is_some()
    }

    pub(crate) fn checkpoint(&self) -> Result<(), Halt> {
        if self.halted() { self.status() } else { Ok(()) }
    }

    /// Reports the last check without polling again.
    pub(crate) fn status(&self) -> Result<(), Halt> {
        self.halted.get().map_or(Ok(()), Err)
    }

    pub(crate) fn allow(&self, bytes: usize) -> Result<(), Halt> {
        if self.deadline.is_some() && bytes > SYNC_FANCY_BYTES {
            self.halted.set(Some(Halt::Deadline));
        }
        self.checkpoint()
    }
}

pub(crate) struct GuardedCursor<'r, 'g> {
    inner: RopeyCursor<'r>,
    guard: &'g Guard<'g>,
}

impl<'r, 'g> GuardedCursor<'r, 'g> {
    pub(crate) fn new(inner: RopeyCursor<'r>, guard: &'g Guard<'g>) -> Self {
        GuardedCursor { inner, guard }
    }
}

impl Cursor for GuardedCursor<'_, '_> {
    fn chunk(&self) -> &[u8] {
        self.inner.chunk()
    }

    fn utf8_aware(&self) -> bool {
        self.inner.utf8_aware()
    }

    fn advance(&mut self) -> bool {
        !self.guard.halted() && self.inner.advance()
    }

    // The engines assume a cursor can always go back to text they saw, so only `advance` stops.
    fn backtrack(&mut self) -> bool {
        self.inner.backtrack()
    }

    fn total_bytes(&self) -> Option<usize> {
        self.inner.total_bytes()
    }

    fn offset(&self) -> usize {
        self.inner.offset()
    }
}
