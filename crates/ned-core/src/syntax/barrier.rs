// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Commands skip expensive parses so the scheduler can wait for a pause in typing.
//! A foreground command holds the input gate while waiting to preserve key order.

use std::pin::pin;
use std::time::{Duration, Instant};

use futures_util::future::{Either, select};
use ned_base::{BufferId, Version, ViewId};

use super::state::{Blocked, SyntaxState, state};
use super::{chunks, sched};
use crate::command::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::edit::TxOwner;
use crate::edit::commit::commit_buffer;
use crate::editor::Editor;
use crate::option::opt;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::HighlightHold;
use crate::view::frame::FIRST_FRAME_DEADLINE_MS;

/// A command holds up typed keys for at most this long while waiting for a tree.
pub const MAX_WAIT: Duration = Duration::from_millis(30);

/// Above this estimate, leave parsing to the scheduler.
pub const MAX_PREDICTED: Duration = Duration::from_millis(8);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BarrierStats {
    pub calls: u64,
    pub fresh: u64,
    pub waited: u64,
    pub timeouts: u64,
    pub skipped: u64,
    pub wait_us: u64,
}

pub fn stats(ed: &Editor) -> BarrierStats {
    ed.ext.get::<BarrierStats>().copied().unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Fresh,
    Waited,
    Timeout,
    Skipped,
}

/// Returns the buffer version even if the tree is still stale after a timeout
/// or a slow prediction. Check [`SyntaxState::is_fresh`] before relying on it.
pub async fn await_fresh(core: &AsyncCx, buffer: BufferId) -> Result<Version, CmdError> {
    let started = Instant::now();
    let deadline = core.services().clock.now() + MAX_WAIT;
    let (version, outcome) = wait(core, buffer, Some(deadline), true).await?;
    if let Some(outcome) = outcome {
        core.update(|cx| count(cx.editor(), outcome, started.elapsed()))?;
    }
    Ok(version)
}

/// Wait without a deadline until the tree is fresh or parsing is impossible.
/// Use this for whole-tree work such as tags. For a keypress, use [`await_fresh`].
pub async fn await_tree(core: &AsyncCx, buffer: BufferId) -> Result<Version, CmdError> {
    wait(core, buffer, None, false).await.map(|(version, _)| version)
}

async fn wait(
    core: &AsyncCx,
    buffer: BufferId,
    deadline: Option<Instant>,
    predict: bool,
) -> Result<(Version, Option<Outcome>), CmdError> {
    let cancel = super::state::command_token(core);
    let mut waited = false;
    loop {
        let landings = core.update(|cx| {
            // Only a parser needs a new version. Otherwise the caller can still roll back.
            if let Some(tx) = cx.editor().buffers.get(buffer).and_then(|b| b.open_tx())
                && tx.owner() != TxOwner::Explicit
                && !tx.applied().is_empty()
                && sched::can_parse(cx, buffer)
            {
                commit_buffer(cx, buffer);
            }
            sched::catch_up(cx, buffer);
            sched::landings(cx.editor())
        })?;
        let mut landed = pin!(landings.notified());
        landed.as_mut().enable();
        match core.read(|r| look(r.editor(), buffer, predict))? {
            Look::Gone => return Err(CmdError::user("No such buffer")),
            Look::NoTree(version) => return Ok((version, None)),
            Look::Fresh(version) => {
                let outcome = if waited { Outcome::Waited } else { Outcome::Fresh };
                return Ok((version, Some(outcome)));
            }
            Look::TooSlow(version) => return Ok((version, Some(Outcome::Skipped))),
            Look::Wait => {}
        };
        core.update(|cx| sched::refresh_waiting(cx, buffer))?;
        cancel.check()?;
        let cancelled = pin!(cancel.cancelled());
        let woken = select(landed, cancelled);
        match deadline {
            Some(deadline) => {
                if let Either::Right(_) = select(woken, pin!(core.sleep_until(deadline))).await {
                    let version = core
                        .read(|r| r.editor().buffers.get(buffer).map(|b| b.version()))?
                        .ok_or_else(|| CmdError::user("No such buffer"))?;
                    return Ok((version, Some(Outcome::Timeout)));
                }
            }
            None => {
                woken.await;
            }
        }
        cancel.check()?;
        waited = true;
    }
}

enum Look {
    Gone,
    NoTree(Version),
    Fresh(Version),
    TooSlow(Version),
    Wait,
}

fn look(ed: &Editor, buffer: BufferId, predict: bool) -> Look {
    let Some(b) = ed.buffers.get(buffer) else {
        return Look::Gone;
    };
    let version = b.version();
    let Some(state) = state(ed, buffer) else {
        return Look::NoTree(version);
    };
    if state.blocked().is_some() {
        return Look::NoTree(version);
    }
    if state.is_fresh(version) {
        return Look::Fresh(version);
    }
    if predict && predicted(state, b.text().len()) > MAX_PREDICTED {
        return Look::TooSlow(version);
    }
    Look::Wait
}

fn predicted(state: &SyntaxState, len: usize) -> Duration {
    state.predicted(len)
}

fn count(ed: &mut Editor, outcome: Outcome, took: Duration) {
    let stats = ed.ext.get_or_default::<BarrierStats>();
    stats.calls += 1;
    match outcome {
        Outcome::Fresh => stats.fresh += 1,
        Outcome::Waited => stats.waited += 1,
        Outcome::Timeout => stats.timeouts += 1,
        Outcome::Skipped => stats.skipped += 1,
    }
    stats.wait_us += u64::try_from(took.as_micros()).unwrap_or(u64::MAX);
}

/// Budget the remaining time on the services' clock even if the caller uses a different clock.
/// Visible chunks can prevent a flash of plain text without waiting for the whole file.
pub async fn await_first_highlight(core: &AsyncCx, left: Duration) {
    let deadline = core.services().clock.now() + left;
    let Ok(shown) = core.read(|r| shown_buffers(r.editor())) else {
        return;
    };
    await_highlights(core, shown, deadline).await;
}

fn shown_buffers(ed: &Editor) -> Vec<BufferId> {
    let mut shown: Vec<BufferId> = ed.views.values().map(|v| v.buffer).collect();
    shown.sort_unstable();
    shown.dedup();
    shown
}

#[derive(Debug)]
#[must_use = "release it once the files are in their windows"]
pub struct FirstFrame {
    hold: HighlightHold,
    deadline: Instant,
}

/// The hold expires at the first-frame deadline even if the caller never releases it.
pub fn hold_first_frame(cx: &mut Cx<'_>) -> FirstFrame {
    let ms = opt(
        cx.editor(),
        FIRST_FRAME_DEADLINE_MS,
        BufferId::default(),
        ViewId::default(),
    );
    let left = Duration::from_millis(u64::from(ms));
    FirstFrame {
        hold: cx.gate().hold_for_highlight(left),
        deadline: cx.services().clock.now() + left,
    }
}

/// Use the time left on the original hold. `None` includes all views.
pub async fn release_first_frame(core: &AsyncCx, held: FirstFrame, buffers: Option<Vec<BufferId>>) {
    let buffers = match buffers {
        Some(buffers) => buffers,
        None => core.read(|r| shown_buffers(r.editor())).unwrap_or_default(),
    };
    await_highlights(core, buffers, held.deadline).await;
    let _ = core.update(|cx| cx.gate().release_highlight(held.hold));
}

async fn await_highlights(core: &AsyncCx, shown: Vec<BufferId>, deadline: Instant) {
    if core.services().clock.now() >= deadline {
        return;
    }
    // A held first frame may precede the redisplay that measures its rows. Lay them out before
    // asking for chunks so the wait and the first published frame cover the same bytes.
    let _ = core.update(|cx| {
        let ed = cx.editor();
        if ed.views.values().any(|v| {
            shown.contains(&v.buffer)
                && ed
                    .buffers
                    .get(v.buffer)
                    .is_some_and(|b| v.visible.is_none_or(|s| s.version != b.version()))
        }) {
            let _ = crate::redisplay::shot::snapshot_now(cx);
        }
    });
    for buffer in shown {
        let now = core.services().clock.now();
        let Some(left) = deadline.checked_duration_since(now) else {
            return;
        };
        let _ = core.update(|cx| sched::refresh(cx, buffer));
        let fits = core
            .read(|r| first_highlight_fits(r.editor(), buffer, left))
            .unwrap_or(false);
        if !fits {
            continue;
        }
        loop {
            let Ok(landings) = core.update(|cx| sched::landings(cx.editor())) else {
                return;
            };
            let mut landed = pin!(landings.notified());
            landed.as_mut().enable();
            if core.read(|r| highlighted(r.editor(), buffer)).unwrap_or(true) {
                break;
            }
            if let Either::Right(_) = select(landed, pin!(core.sleep_until(deadline))).await {
                return;
            }
            let _ = core.update(|cx| sched::refresh(cx, buffer));
        }
    }
}

fn first_highlight_fits(ed: &Editor, b: BufferId, left: Duration) -> bool {
    let Some(state) = state(ed, b) else {
        return false;
    };
    if matches!(state.blocked(), Some(Blocked::NoGrammar | Blocked::Failed(_))) {
        return false;
    }
    let len = state.synced_text().len();
    let window = chunks::shown(ed, b)
        .iter()
        .map(|v| v.range.len() + 2 * chunks::VIEWPORT_MARGIN)
        .max()
        .unwrap_or(0);
    let prior = state.def().fontify.parse_ns_per_byte;
    let chunk = state.predict.window(window.min(len), prior) <= left;
    let whole = (state.blocked().is_none()).then(|| predicted(state, len));
    chunk || whole.is_some_and(|w| w <= left)
}

/// Treat missing or failed grammars as complete because no highlight can arrive.
fn highlighted(ed: &Editor, b: BufferId) -> bool {
    let Some(state) = state(ed, b) else {
        return true;
    };
    if matches!(state.blocked(), Some(Blocked::NoGrammar | Blocked::Failed(_))) || state.tree().is_some() {
        return true;
    }
    chunks::shown(ed, b).iter().all(|v| {
        chunks::retained_covers(state, &v.range) || state.chunks().iter().any(|c| c.covers(&v.range))
    })
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
