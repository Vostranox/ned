// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Batch terminal output without waiting for the PTY lock. After a bypassed key,
//! allow a burst of frames so split shells can echo promptly. A held repaint may
//! end early when the prompt arrives or synchronized output ends.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ned_base::defer_drop;
use ned_display::TermHandle;

/// How long after a bypassed key a terminal's output is drawn at once.
pub const INTERACTIVE_WINDOW: Duration = Duration::from_millis(32);

/// Minimum gap between output frames outside the interactive burst.
pub const OUTPUT_INTERVAL: Duration = Duration::from_millis(16);

/// The interactive frames allowed per [`OUTPUT_INTERVAL`].
pub const INTERACTIVE_BUDGET: u32 = 16;

/// The PTY actor and all snapshots must use the same shared address.
pub fn term_key(term: &TermHandle) -> usize {
    Arc::as_ptr(term).cast::<()>() as usize
}

#[derive(Debug, Default)]
pub(crate) struct TermWakes {
    keys: Mutex<Vec<usize>>,
    queued: AtomicBool,
}

impl TermWakes {
    /// Returns whether the caller must wake the UI.
    pub fn note(&self, key: usize) -> bool {
        {
            let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        !self.queued.swap(true, Ordering::SeqCst)
    }

    pub fn take(&self, out: &mut Vec<usize>) {
        // Re-armed before the keys are taken: a note in between is taken now, or it wakes the UI again.
        self.queued.store(false, Ordering::SeqCst);
        out.append(&mut self.keys.lock().unwrap_or_else(PoisonError::into_inner));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    Now,
    At(Instant),
    Idle,
}

#[derive(Default)]
pub struct TermScheduler {
    shown: Vec<TermHandle>,
    pending: Vec<usize>,
    interactive: Vec<(usize, Instant)>,
    last_frame: Option<Instant>,
    budget: Option<(Instant, u32)>,
}

impl std::fmt::Debug for TermScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TermScheduler")
            .field("shown", &self.shown.len())
            .field("pending", &self.pending)
            .field("interactive", &self.interactive)
            .finish_non_exhaustive()
    }
}

impl TermScheduler {
    pub fn new() -> TermScheduler {
        TermScheduler::default()
    }

    /// Defer drops because a handle may be the last reference to a closed terminal.
    pub fn show<'t, I>(&mut self, terms: I)
    where
        I: IntoIterator<Item = &'t TermHandle>,
        I::IntoIter: Clone,
    {
        let terms = terms.into_iter();
        for gone in self
            .shown
            .extract_if(.., |s| !terms.clone().any(|t| Arc::ptr_eq(s, t)))
        {
            defer_drop(gone);
        }
        for term in terms {
            if !self.shown.iter().any(|s| Arc::ptr_eq(s, term)) {
                self.shown.push(Arc::clone(term));
                // A previously hidden terminal may have entered a hold without waking the UI.
                if term.redraw_deadline().is_some() {
                    self.pending.push(term_key(term));
                }
            }
        }
        let shown = &self.shown;
        self.pending
            .retain(|key| shown.iter().any(|t| term_key(t) == *key));
    }

    pub fn is_shown(&self, key: usize) -> bool {
        self.term(key).is_some()
    }

    pub fn dirty(&mut self, key: usize, now: Instant) -> Wake {
        if !self.is_shown(key) {
            return Wake::Idle;
        }
        if !self.pending.contains(&key) {
            self.pending.push(key);
        }
        self.next(now)
    }

    pub fn typed(&mut self, term: &TermHandle, now: Instant) {
        let key = term_key(term);
        let until = now + INTERACTIVE_WINDOW;
        match self.interactive.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = until,
            None => self.interactive.push((key, until)),
        }
    }

    pub fn next(&mut self, now: Instant) -> Wake {
        self.interactive.retain(|(_, until)| *until > now);
        let earliest = self
            .pending
            .iter()
            .filter_map(|key| self.ready_at(*key, now))
            .min();
        match earliest {
            None => Wake::Idle,
            Some(at) if at <= now => Wake::Now,
            Some(at) => Wake::At(at),
        }
    }

    /// Consume due output even if a window cannot draw, or the event loop will spin.
    /// The terminal keeps its rows until the next draw.
    pub fn take_due(&mut self, now: Instant, due: &mut Vec<usize>) {
        due.clear();
        self.interactive.retain(|(_, until)| *until > now);
        due.extend(
            self.pending
                .iter()
                .copied()
                .filter(|key| self.ready_at(*key, now).is_some_and(|at| at <= now)),
        );
        if due.is_empty() {
            return;
        }
        self.pending.retain(|key| !due.contains(key));
        let interactive = due.iter().any(|key| self.interactive_for(*key, now));
        self.output_drawn(now, interactive);
    }

    /// An early draw consumes pending output. Redraw other windows showing the same terminals.
    pub fn drawn<'t>(&mut self, now: Instant, terms: impl IntoIterator<Item = &'t TermHandle>) -> Vec<usize> {
        let mut drew = Vec::new();
        let mut interactive = false;
        for term in terms {
            let key = term_key(term);
            if term.redraw_deadline().is_some_and(|until| until > now) {
                continue;
            }
            if let Some(index) = self.pending.iter().position(|k| *k == key) {
                self.pending.swap_remove(index);
                drew.push(key);
                interactive |= self.interactive_for(key, now);
            }
        }
        if !drew.is_empty() {
            self.output_drawn(now, interactive);
        }
        drew
    }

    fn output_drawn(&mut self, now: Instant, interactive: bool) {
        if interactive {
            self.budget = match self.budget {
                Some((start, count)) if now < start + OUTPUT_INTERVAL => Some((start, count + 1)),
                _ => Some((now, 1)),
            };
        }
        self.last_frame = Some(now);
    }

    fn term(&self, key: usize) -> Option<&TermHandle> {
        self.shown.iter().find(|t| term_key(t) == key)
    }

    fn interactive_for(&self, key: usize, now: Instant) -> bool {
        self.interactive
            .iter()
            .any(|(k, until)| *k == key && *until > now)
    }

    fn budget_left(&self, now: Instant) -> bool {
        match self.budget {
            Some((start, count)) if now < start + OUTPUT_INTERVAL => count < INTERACTIVE_BUDGET,
            _ => true,
        }
    }

    fn ready_at(&self, key: usize, now: Instant) -> Option<Instant> {
        if let Some(until) = self.term(key)?.redraw_deadline().filter(|until| *until > now) {
            return Some(until);
        }
        if self.interactive_for(key, now) && self.budget_left(now) {
            return Some(now);
        }
        Some(
            self.last_frame
                .map_or(now, |last| (last + OUTPUT_INTERVAL).max(now)),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use ned_display::{KeyInput, TermRows, TermSource};

    use super::*;

    #[derive(Default)]
    struct Fake {
        hold: Mutex<Option<Instant>>,
    }

    impl TermSource for Fake {
        fn extract(&self, _out: &mut TermRows, _full: bool) -> ned_display::Extracted {
            ned_display::Extracted::Same
        }

        fn redraw_deadline(&self) -> Option<Instant> {
            *self.hold.lock().unwrap()
        }

        fn send_key(&self, _k: &KeyInput) -> bool {
            true
        }

        fn send_text(&self, _s: &str) {}
    }

    fn terminal() -> (Arc<Fake>, TermHandle) {
        let fake = Arc::new(Fake::default());
        let handle: TermHandle = fake.clone();
        (fake, handle)
    }

    fn due(terms: &mut TermScheduler, now: Instant) -> Vec<usize> {
        let mut due = Vec::new();
        terms.take_due(now, &mut due);
        due
    }

    #[test]
    fn an_early_draw_reports_the_last_update_for_the_other_window_showing_it() {
        let (_, term) = terminal();
        let key = term_key(&term);
        let mut terms = TermScheduler::new();
        terms.show([&term, &term]);
        let start = Instant::now();
        terms.dirty(key, start);
        assert_eq!(due(&mut terms, start), [key]);
        let now = start + Duration::from_millis(2);
        assert_eq!(terms.dirty(key, now), Wake::At(start + OUTPUT_INTERVAL));
        assert_eq!(terms.drawn(now, [&term]), [key]);
        assert!(terms.drawn(now, [&term]).is_empty(), "no redraw loop");
        assert_eq!(terms.next(now), Wake::Idle);
    }

    #[test]
    fn synchronized_output_is_held_at_most_150_ms() {
        let (fake, term) = terminal();
        let mut terms = TermScheduler::new();
        terms.show([&term]);
        let key = term_key(&term);
        let t0 = Instant::now();
        let until = t0 + Duration::from_millis(150);
        *fake.hold.lock().unwrap() = Some(until);
        assert_eq!(terms.dirty(key, t0), Wake::At(until));
        terms.drawn(t0 + Duration::from_millis(5), [&term]);
        assert_eq!(
            terms.next(t0 + Duration::from_millis(5)),
            Wake::At(until),
            "a frame drawn meanwhile keeps the old rows and the terminal pending"
        );
        assert_eq!(terms.next(until), Wake::Now, "then it is drawn anyway");
        *fake.hold.lock().unwrap() = None;
        let released = t0 + Duration::from_millis(50);
        let mut early = TermScheduler::new();
        early.show([&term]);
        assert_eq!(
            early.dirty(key, released),
            Wake::Now,
            "the end of the hold shows at once"
        );
    }

    #[test]
    fn waiting_for_a_prompt_does_not_delay_another_terminals_echo() {
        let (source, clearing) = terminal();
        let (_, echo) = terminal();
        let mut terms = TermScheduler::new();
        terms.show([&clearing, &echo]);
        let now = Instant::now();
        let until = now + Duration::from_millis(4);
        terms.typed(&clearing, now);
        terms.typed(&echo, now);
        *source.hold.lock().unwrap() = Some(until);
        assert_eq!(terms.dirty(term_key(&clearing), now), Wake::At(until));
        assert_eq!(terms.dirty(term_key(&echo), now), Wake::Now);
        assert_eq!(due(&mut terms, now), [term_key(&echo)]);
        *source.hold.lock().unwrap() = None;
        let prompt = now + Duration::from_millis(1);
        assert_eq!(terms.dirty(term_key(&clearing), prompt), Wake::Now);
        assert_eq!(due(&mut terms, prompt), [term_key(&clearing)]);
    }

    #[test]
    fn terminals_shown_twice_are_one_and_those_that_leave_are_let_go() {
        let (fake, term) = terminal();
        let (_, other) = terminal();
        let mut terms = TermScheduler::new();
        terms.show([&term, &term, &other]);
        assert_eq!(terms.shown.len(), 2);
        assert!(terms.is_shown(term_key(&term)));
        let weak = Arc::downgrade(&fake);
        let key = term_key(&term);
        drop((fake, term));
        terms.show([&other]);
        assert!(!terms.is_shown(key));
        ned_base::reaper::barrier();
        assert!(weak.upgrade().is_none(), "dropped on ned-reaper");
    }
}
