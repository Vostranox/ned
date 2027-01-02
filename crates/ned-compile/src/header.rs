// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! A compilation header stays in the buffer text so saved logs include it.
//! Keep timing through shutdown until the last output batch arrives.

use std::ops::Range;
use std::path::Path;
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, FaceId};
use ned_core::Cx;
use ned_core::files::visit::abbreviate;
use ned_core::keymap::describe::KeyNames;
use ned_core::runtime::TaskScope;

use crate::buffer::{self, OutputFaces};
use crate::run;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Running(Duration),
    Stopping(Duration),
    Finished(Duration),
    /// The shell ended a command without reporting its status.
    FinishedUnknown,
    Exited(i32, Duration),
    Killed,
    Signaled(i32, Duration),
    NotStarted,
    /// Restoring a buffer must never run its command.
    NotRun,
}

impl State {
    pub fn signaled(signal: i32, elapsed: Duration) -> State {
        // SIGHUP, SIGINT, SIGKILL, SIGTERM.
        if matches!(signal, 1 | 2 | 9 | 15) {
            State::Killed
        } else {
            State::Signaled(signal, elapsed)
        }
    }

    /// The flag indicates success, failure or an unknown outcome.
    /// Clear the status on exit because the footer reports the outcome.
    fn status(self) -> (String, Option<bool>) {
        match self {
            State::Running(d) => (format!("{SEPARATOR}● running {}", duration(d)), None),
            State::Stopping(d) => (format!("{SEPARATOR}● stopping {}", duration(d)), None),
            State::Finished(_) => (String::new(), Some(true)),
            State::FinishedUnknown => (String::new(), None),
            State::Exited(..) | State::Killed | State::Signaled(..) => (String::new(), Some(false)),
            State::NotStarted => (format!("{SEPARATOR}✗ failed to start"), Some(false)),
            State::NotRun => (format!("{SEPARATOR}○ restored, not run"), None),
        }
    }
}

const SEPARATOR: &str = ned_core::list::header::GAP;

/// Return the status byte range within the single-line header.
pub fn line(command: &str, dir: &Path, state: State) -> (String, Range<usize>) {
    let mut line = format!("'{}' in {}", command.replace('\n', "\\n"), abbreviate(dir));
    let start = line.len();
    line.push_str(&state.status().0);
    let end = line.len();
    (line, start..end)
}

/// The offset is where [`show`] rewrites the status.
pub(crate) fn text(command: &str, dir: &Path, state: State) -> (String, usize) {
    let (mut text, status) = line(command, dir, state);
    text.push_str("\n\n");
    (text, status.start)
}

pub(crate) fn show(cx: &mut Cx<'_>, b: BufferId, from: usize, state: State) {
    let Some(faces) = buffer::faces(cx.editor()) else {
        return;
    };
    let (mut status, _) = state.status();
    if state == State::NotRun {
        // The restored buffer now has a mode and a request, so its conditional keys can resolve.
        let ed = cx.editor();
        ed.flush(b);
        let key = KeyNames::new(ed, b).hint_in(buffer::COMPILATION_MAP, "compile.recompile", &["g"]);
        status.push_str(&format!(": {key} runs it"));
    }
    buffer::rewrite_header(cx, b, from, &status, Some(face(&faces, state)));
}

fn face(faces: &OutputFaces, state: State) -> FaceId {
    match state.status().1 {
        Some(true) => faces.success,
        Some(false) => faces.failure,
        None => faces.dimmed,
    }
}

pub(crate) fn follow(cx: &mut Cx<'_>, b: BufferId, generation: u64, started: Instant) {
    cx.spawn(
        TaskScope::Detached,
        "compilation header",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                loop {
                    let elapsed = core.services().clock.now().saturating_duration_since(started);
                    core.sleep_until(started + next_change(elapsed)).await;
                    if core.update(|cx| run::tick(cx, b, generation)).ok() != Some(true) {
                        return;
                    }
                }
            })
        },
    );
}

/// Match the precision of `duration` so the timer wakes only when the displayed time changes.
fn next_change(elapsed: Duration) -> Duration {
    let step = if elapsed < Duration::from_secs(10) {
        Duration::from_millis(100)
    } else if elapsed >= Duration::from_secs(3600) {
        Duration::from_secs(60)
    } else {
        Duration::from_secs(1)
    };
    let steps = elapsed.as_nanos() / step.as_nanos() + 1;
    step * u32::try_from(steps).unwrap_or(u32::MAX)
}

pub fn duration(d: Duration) -> String {
    let secs = d.as_secs();
    match secs {
        0..10 => format!("{}.{} s", secs, d.subsec_millis() / 100),
        10..60 => format!("{secs} s"),
        60..3600 => format!("{} min {} s", secs / 60, secs % 60),
        _ => format!("{} h {} min", secs / 3600, secs / 60 % 60),
    }
}
