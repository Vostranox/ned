// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A separate thread watches draw steps because the compositor can block present indefinitely.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ned_base::{Role, spawn_named};
use ned_render::Presented;
use winit::window::WindowId;

pub(crate) const HELD_FOR: Duration = Duration::from_secs(2);

pub(crate) const SLOW_STEP: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    Occluded,
    NoSurface,
    Layout,
    /// The compositor sent no frame callback in time.
    NoRedraw,
    Unpresented(Presented),
}

#[derive(Debug, Default)]
pub(crate) struct Held {
    since: Option<Instant>,
    draws: u32,
    said: bool,
}

impl Held {
    pub(crate) fn hold(&mut self, id: WindowId, gate: Gate, now: Instant) -> bool {
        let since = *self.since.get_or_insert(now);
        self.draws += 1;
        let held = now.saturating_duration_since(since);
        if self.said || held < HELD_FOR {
            return false;
        }
        self.said = true;
        let draws = self.draws;
        if gate == Gate::Occluded {
            tracing::info!(target: "ned_ui", window = ?id, ?gate, ?held, draws, "a window shows no new frame");
        } else {
            tracing::warn!(target: "ned_ui", window = ?id, ?gate, ?held, draws, "a window shows no new frame");
        }
        true
    }

    pub(crate) fn release(&mut self, id: WindowId, now: Instant) -> bool {
        let Held { since, said, .. } = std::mem::take(self);
        if let Some(since) = since.filter(|_| said) {
            let held = now.saturating_duration_since(since);
            tracing::info!(target: "ned_ui", window = ?id, ?held, "a window shows frames again");
        }
        said
    }
}

pub(crate) struct DrawWatch {
    watched: Arc<Watched>,
}

#[derive(Debug, Default)]
struct Watched {
    step: Mutex<Step>,
    wake: Condvar,
}

#[derive(Debug, Default)]
struct Step {
    now: Option<(&'static str, Instant)>,
    /// Only the end of a step already reported by the watcher needs saving.
    reported: bool,
    ended: Option<(&'static str, Duration)>,
    /// The watch waits for a step without a timeout: the next one wakes it.
    idle: bool,
    stop: bool,
}

impl Step {
    fn end(&mut self, now: Instant) {
        if let Some((name, start)) = self.now.take()
            && std::mem::take(&mut self.reported)
        {
            self.ended = Some((name, now.saturating_duration_since(start)));
        }
    }
}

impl DrawWatch {
    pub(crate) fn start() -> Option<DrawWatch> {
        let watched = Arc::new(Watched::default());
        let on = Arc::clone(&watched);
        let thread = spawn_named("ned-draw-watch".to_owned(), Role::Watch, move || {
            watch(&on, SLOW_STEP, &mut say);
        });
        match thread {
            Ok(_) => Some(DrawWatch { watched }),
            Err(err) => {
                tracing::warn!(target: "ned_ui", %err, "no ned-draw-watch: a frame that holds the UI thread goes unsaid");
                None
            }
        }
    }

    pub(crate) fn enter(&self, step: &'static str) {
        let mut state = self.watched.lock();
        let now = Instant::now();
        state.end(now);
        state.now = Some((step, now));
        if std::mem::take(&mut state.idle) {
            self.watched.wake.notify_one();
        }
    }

    pub(crate) fn leave(&self) {
        self.watched.lock().end(Instant::now());
    }
}

impl Drop for DrawWatch {
    fn drop(&mut self) {
        self.watched.lock().stop = true;
        self.watched.wake.notify_one();
    }
}

impl Watched {
    fn lock(&self) -> MutexGuard<'_, Step> {
        self.step.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn say(step: &'static str, held: Duration, ended: bool) {
    if ended {
        tracing::warn!(target: "ned_ui", step, ?held, "the UI thread went on drawing frames");
    } else {
        tracing::warn!(target: "ned_ui", step, ?held, "a step of drawing a frame holds the UI thread");
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "ned-draw-watch is its own thread: it waits for the UI thread's steps, never on the UI thread"
)]
fn watch(watched: &Watched, slow: Duration, say: &mut dyn FnMut(&'static str, Duration, bool)) {
    let mut step = watched.lock();
    loop {
        if let Some((name, held)) = step.ended.take() {
            say(name, held, true);
        }
        if step.stop {
            return;
        }
        let wait = match step.now {
            Some((name, since)) => {
                let held = since.elapsed();
                if held < slow {
                    slow - held
                } else {
                    if !step.reported {
                        say(name, held, false);
                        step.reported = true;
                    }
                    slow
                }
            }
            None => {
                step.idle = true;
                step = watched.wake.wait(step).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
        };
        step = watched
            .wake
            .wait_timeout(step, wait)
            .map_or_else(|e| e.into_inner().0, |(step, _)| step);
    }
}
