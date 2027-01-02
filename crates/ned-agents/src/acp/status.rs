// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The stop hint depends on whether the prompt is empty, even while the agent is working.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use ned_base::{BufferId, SessionId};
use ned_core::files::visit::abbreviate;
use ned_core::keymap::describe::KeyNames;
use ned_core::{Cx, Editor, TaskHandle, TaskScope};
use ned_display::Icon;

use super::session::{self, Phase};
use super::{buffer, input, permission};
use crate::{context, hub};

pub(super) struct Clock {
    timer: TaskHandle,
    last_text: Option<Instant>,
    seconds: u64,
}

impl Drop for Clock {
    fn drop(&mut self) {
        self.timer.cancel();
    }
}

pub(super) fn received(cx: &mut Cx<'_>, id: SessionId) {
    let now = cx.services().clock.now();
    if let Some(clock) = hub::acp_link(cx.editor(), id).and_then(|link| link.turn.as_mut()?.clock.as_mut())
        && clock.last_text.replace(now).is_none()
    {
        refresh(cx, id);
    }
}

fn start_clock(cx: &mut Cx<'_>, id: SessionId) {
    if hub::acp_ref(cx.editor(), id)
        .and_then(|link| link.turn.as_ref())
        .is_none_or(|turn| turn.clock.is_some())
    {
        return;
    }
    let since = cx.services().clock.now();
    let timer = cx.spawn(TaskScope::Detached, "agents.wait", move |core| {
        Box::pin(async move {
            let tick = Duration::from_secs(1);
            loop {
                core.sleep_until(core.services().clock.now() + tick).await;
                let current = core.update(|cx| {
                    let now = cx.services().clock.now();
                    let clock = hub::acp_link(cx.editor(), id)?.turn.as_mut()?.clock.as_mut()?;
                    if clock
                        .last_text
                        .is_none_or(|at| now.saturating_duration_since(at) >= tick)
                    {
                        clock.last_text = None;
                        clock.seconds = now.saturating_duration_since(since).as_secs();
                        refresh(cx, id);
                    }
                    Some(())
                });
                if !matches!(current, Ok(Some(()))) {
                    break;
                }
            }
        })
    });
    if let Some(turn) = hub::acp_link(cx.editor(), id).and_then(|link| link.turn.as_mut()) {
        turn.clock = Some(Clock {
            timer,
            last_text: None,
            seconds: 0,
        });
    }
}

pub(super) struct NextStep {
    install: Option<String>,
    hint: Option<&'static str>,
}

pub(super) fn stopped(cx: &mut Cx<'_>, b: BufferId, install: Option<String>, login: Option<&'static str>) {
    let hint = login.or_else(|| super::sessions::retry_hint(cx.editor(), b));
    if let Some(buf) = cx.editor().buffers.get_mut(b) {
        buf.ext.insert(NextStep { install, hint });
    }
    refresh_thread(cx, b);
}

fn stopped_lines(ed: &Editor, b: BufferId) -> String {
    let mut out = String::new();
    if let Some(step) = ed.buffers.get(b).and_then(|buf| buf.ext.get::<NextStep>()) {
        // The executable name is user text. Only substitute keys in ned's own hints.
        if let Some(install) = &step.install {
            let _ = writeln!(out, "{}", buffer::shown(install));
        }
        if let Some(hint) = step.hint {
            let _ = writeln!(out, "{}", KeyNames::new(ed, b).substitute(hint));
        }
    }
    attachments(ed, b, &mut out);
    out
}

pub(crate) fn refresh_thread(cx: &mut Cx<'_>, b: BufferId) {
    if let Some(id) = hub::session_in(cx.editor(), b) {
        refresh(cx, id);
    } else {
        let lines = stopped_lines(cx.editor(), b);
        buffer::set_status(cx, b, &lines);
    }
}

pub(crate) fn refresh(cx: &mut Cx<'_>, id: SessionId) {
    start_clock(cx, id);
    let ed = cx.editor();
    let Some(b) = session::buffer_of(ed, id) else {
        return;
    };
    ed.flush(b);
    input::mode_line(ed, b, id);
    let lines = lines(ed, b, id).unwrap_or_default();
    buffer::set_status(cx, b, &lines);
}

fn lines(ed: &Editor, b: BufferId, id: SessionId) -> Option<String> {
    let link = hub::acp_ref(ed, id)?;
    let label = &link.adapter.label;
    if link.phase != Phase::Ended && hub::was_killed(ed, id) {
        return Some(format!("{label} is stopping.\n"));
    }
    let mut out = String::new();
    if link.phase == Phase::Starting {
        let line = buffer::shown(&link.adapter.command_line());
        let cwd = buffer::shown(&abbreviate(&buffer::thread(ed, b)?.cwd));
        let _ = writeln!(out, "Starting {line} in {cwd}");
    }
    if link.phase == Phase::Ended {
        return Some(stopped_lines(ed, b));
    }
    let question = super::elicitation::open(ed, id);
    if matches!(link.phase, Phase::LoggingIn | Phase::LoginTerminal(_)) {
        if link.awaiting_login() {
            let answer = KeyNames::new(ed, b).key("agents.answer");
            let _ = writeln!(out, "Waiting for {label} login ({answer} to answer).");
        } else {
            let _ = writeln!(out, "Waiting for {label} login.");
        }
    } else if let Some(review) = link.reviews.first() {
        let _ = writeln!(out, "{label} waits for your review of {}.", review.name);
    } else if let Some(turn) = &link.turn
        && permission::open(ed, id).is_none()
        && question.is_none()
    {
        if turn.stop_timed_out {
            let kill = KeyNames::new(ed, b).key("agents.kill");
            let _ = writeln!(out, "{label} has not stopped ({kill} to end the session).");
        } else if turn.cancelled {
            let _ = writeln!(out, "{label} is stopping.");
        } else if let Some(clock) = &turn.clock
            && clock.last_text.is_none()
        {
            let stop = KeyNames::new(ed, b).key("agents.cancel");
            let work = if turn.preparing.is_some() {
                "taking a checkpoint"
            } else {
                "working"
            };
            let when = if input::empty_draft(ed, b) {
                " with an empty prompt"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "{}  {label} is {work} ({stop} to stop{when})  {} s",
                Icon::SPINNER.glyph,
                clock.seconds
            );
        }
    }
    if let Some(next) = &link.next {
        let _ = write!(out, "Queued: {}", buffer::first_line(&next.text));
        if let Some(names) = context::attachment_names(&next.attached) {
            let _ = write!(out, " (attached: {names})");
        }
        out.push('\n');
    }
    attachments(ed, b, &mut out);
    super::options::status(link, &mut out);
    if let Some(question) = question {
        out.push_str(&question.text);
    }
    Some(out)
}

fn attachments(ed: &Editor, b: BufferId, out: &mut String) {
    if let Some(names) = context::attachment_names(context::attached(ed, b)) {
        let _ = writeln!(out, "Attached: {names}");
    }
}
