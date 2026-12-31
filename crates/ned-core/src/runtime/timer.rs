// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua timers share the editor clock but run in separate tasks.

use std::time::{Duration, Instant};

use ned_base::TimerId;
use slotmap::SlotMap;

use crate::registry::{RegisterError, Registrar};
use crate::value::Callback;

#[derive(Debug)]
struct Timer {
    due: Instant,
    repeat: Option<Duration>,
    callback: Callback,
    kind: Kind,
}

#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Ordinary,
    Poll,
    Redraw,
}

#[derive(Debug, Default)]
pub struct Timers {
    timers: SlotMap<TimerId, Timer>,
    redraws_paused: bool,
}

impl Timers {
    /// Clamp repeats to at least 1 ms so a zero period cannot spin the loop.
    pub fn add(&mut self, due: Instant, repeat: Option<Duration>, callback: Callback) -> TimerId {
        let repeat = repeat.map(|r| r.max(Duration::from_millis(1)));
        self.insert(due, repeat, callback, Kind::Ordinary)
    }

    /// A check that rearms itself even when nothing changes. Like a redraw, it
    /// can wait until a window is visible again.
    pub fn add_poll(&mut self, due: Instant, callback: Callback) -> TimerId {
        self.insert(due, None, callback, Kind::Poll)
    }

    /// A one-shot update of an elapsed time or age. When all windows hide, it waits
    /// until a window can show the new text.
    pub fn add_redraw(&mut self, due: Instant, callback: Callback) -> TimerId {
        self.insert(due, None, callback, Kind::Redraw)
    }

    fn insert(&mut self, due: Instant, repeat: Option<Duration>, callback: Callback, kind: Kind) -> TimerId {
        self.timers.insert(Timer {
            due,
            repeat,
            callback,
            kind,
        })
    }

    pub(crate) fn pause_redraws(&mut self, paused: bool) {
        self.redraws_paused = paused;
    }

    fn active(&self, t: &Timer) -> bool {
        t.kind == Kind::Ordinary || !self.redraws_paused
    }

    pub fn cancel(&mut self, id: TimerId) {
        self.timers.remove(id);
    }

    pub fn next_due(&self) -> Option<Instant> {
        self.timers
            .values()
            .filter(|t| self.active(t))
            .map(|t| t.due)
            .min()
    }

    /// The manual clock must see ordinary work even when a poll or redraw is due first.
    pub(crate) fn deadlines(&self) -> (Option<Instant>, Option<Instant>) {
        let (mut ordinary, mut recurring) = (None, None);
        for t in self.timers.values().filter(|t| self.active(t)) {
            let next = match t.kind {
                Kind::Ordinary => &mut ordinary,
                Kind::Poll | Kind::Redraw => &mut recurring,
            };
            *next = Some(next.map_or(t.due, |at: Instant| at.min(t.due)));
        }
        (ordinary, recurring)
    }

    pub fn armed(&self) -> bool {
        !self.timers.is_empty()
    }

    /// Skip missed periods instead of replaying them.
    pub(crate) fn take_due(&mut self, now: Instant) -> Vec<(TimerId, Callback)> {
        let mut due: Vec<(Instant, TimerId)> = self
            .timers
            .iter()
            .filter(|(_, t)| t.due <= now && self.active(t))
            .map(|(id, t)| (t.due, id))
            .collect();
        due.sort();
        let mut out = Vec::with_capacity(due.len());
        for (_, id) in due {
            let Some(timer) = self.timers.get_mut(id) else {
                continue;
            };
            out.push((id, timer.callback.clone()));
            match timer.repeat {
                Some(period) => {
                    while timer.due <= now {
                        timer.due += period;
                    }
                }
                None => {
                    self.timers.remove(id);
                }
            }
        }
        out
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;
    use crate::value::Value;

    fn callback() -> Callback {
        Callback::Rust(Rc::new(|_, _| Ok(Value::Nil)))
    }

    #[test]
    fn hidden_windows_defer_polls_but_not_output_checks() {
        let now = Instant::now();
        let mut timers = Timers::default();
        let poll = timers.add_poll(now, callback());
        timers.pause_redraws(true);
        let output = timers.add(now, None, callback());
        assert_eq!(timers.deadlines(), (Some(now), None));
        assert_eq!(timers.take_due(now)[0].0, output);
        assert_eq!(timers.next_due(), None);
        timers.pause_redraws(false);
        assert_eq!(timers.take_due(now)[0].0, poll);
        assert!(!timers.armed());
    }

    #[test]
    fn due_timers_run_in_order_and_repeating_ones_come_back() {
        let start = Instant::now();
        let mut timers = Timers::default();
        assert!(!timers.armed());
        let late = timers.add(start + Duration::from_millis(20), None, callback());
        let early = timers.add(
            start + Duration::from_millis(10),
            Some(Duration::from_millis(10)),
            callback(),
        );
        assert_eq!(timers.next_due(), Some(start + Duration::from_millis(10)));

        let ran: Vec<TimerId> = timers
            .take_due(start + Duration::from_millis(25))
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ran, [early, late]);
        assert_eq!(timers.next_due(), Some(start + Duration::from_millis(30)));
        timers.cancel(early);
        assert!(!timers.armed());
        assert!(timers.take_due(start + Duration::from_secs(1)).is_empty());
    }
}
