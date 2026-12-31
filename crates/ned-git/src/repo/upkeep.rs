// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Read-only status and diff leave stale index stat data in place, so Git can hash
//! unchanged files on every refresh. Check after a quiet period and take `index.lock`
//! only when needed. `apply --cached` leaves patched entries' stat data empty.

use std::time::{Duration, Instant};

/// Allow time for a commit to follow `git add`.
pub const QUIET: Duration = Duration::from_secs(2);

/// Limit refreshes when a tool keeps touching files.
pub(crate) const EVERY: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(crate) struct Upkeep {
    quiet: Option<Duration>,
    due: bool,
    changed_at: Instant,
    checking: bool,
    /// The index changed during the outstanding check, even if the clock did not tick.
    superseded: bool,
    refreshed_at: Option<Instant>,
}

impl Upkeep {
    pub fn new(quiet: Option<Duration>, now: Instant) -> Self {
        Self {
            quiet,
            due: false,
            changed_at: now,
            checking: false,
            superseded: false,
            refreshed_at: None,
        }
    }

    pub fn touched(&mut self, now: Instant) {
        self.changed_at = now;
        self.superseded = self.checking;
    }

    pub fn read_status(&mut self) {
        self.due = self.quiet.is_some();
    }

    pub fn deadline(&self) -> Option<Instant> {
        let quiet = self.quiet?;
        (self.due && !self.checking).then(|| self.changed_at + quiet)
    }

    /// The actor starts checks only while idle.
    pub fn start(&mut self, now: Instant) -> bool {
        let due = self.deadline().is_some_and(|at| now >= at);
        if due {
            self.due = false;
            self.checking = true;
        }
        due
    }

    pub fn checking(&self) -> bool {
        self.checking
    }

    /// Returns whether to queue an index refresh.
    pub fn checked(&mut self, stale: bool, now: Instant) -> bool {
        self.checking = false;
        if std::mem::take(&mut self.superseded) {
            self.due = true;
            return false;
        }
        let refresh = stale && self.refreshed_at.is_none_or(|at| now.duration_since(at) >= EVERY);
        if refresh {
            self.refreshed_at = Some(now);
        }
        refresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_superseded_by_a_write_waits_for_quiet_again() {
        let now = Instant::now();
        let mut upkeep = Upkeep::new(Some(QUIET), now);
        upkeep.read_status();
        assert!(upkeep.start(now + QUIET));
        upkeep.touched(now + QUIET);
        assert!(!upkeep.checked(true, now + QUIET));
        assert!(!upkeep.start(now + QUIET));
        assert!(upkeep.start(now + QUIET + QUIET));
        assert!(upkeep.checked(true, now + QUIET + QUIET));
    }
}
