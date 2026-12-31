// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Fontification checkpoints for syntactic highlighting and chunk boundaries.
//! A jump into a sparse region can require a denser scan to stay within the painter's byte budget.

use std::ops::Range;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, CancelToken, Pos, Version};
use ned_lang::syntax::ppss::{CHECKPOINT_SPAN, SPARSE_SPAN};
use ned_lang::syntax::{FontCheckpoints, PpssCache, Syntax};
use ned_text::ChangeSet;

use super::barrier::MAX_PREDICTED;
use super::chunks::{Shown, VIEWPORT_MARGIN};
use super::sched::{self, Schedule};
use super::state::{NO_OVERRIDES, state, state_mut};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::runtime::task::TaskScope;

/// The most the core scans from a fontification checkpoint for one frame or one window boundary, in bytes.
/// Chunk boundary searches can add slack.
pub const FONTIFY_SCAN: Pos = 4 * 1024;

/// Above this size the checkpoints away from the views are sparse, one per [`SPARSE_SPAN`].
pub const SPARSE_ABOVE: usize = 40 * 1024 * 1024;

#[derive(Debug, Default)]
pub struct Fontification {
    /// Fontification ignores tree overrides.
    pub(crate) cache: PpssCache,
    pub(crate) builder: Option<(u64, CancelToken)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FontifyStats {
    pub builds: u64,
    pub builds_landed: u64,
    /// Bytes scanned by builders whose results reached the cache merge, including rejected merges.
    pub checkpoint_bytes: u64,
    pub checkpoints_kept: u64,
    pub checkpoints_dropped: u64,
    pub chunk_requests: u64,
    pub chunk_window_bytes: u64,
    /// Total parser input across chunk jobs, including context and closing lines.
    pub chunk_input_bytes: u64,
    pub chunks_landed: u64,
    pub chunks_rejected: u64,
    pub chunks_cancelled: u64,
    /// Chunk parses stopped at twice their predicted time.
    pub chunks_stopped: u64,
    pub full_jobs: u64,
    pub full_landed: u64,
    pub full_incremental: u64,
    /// Catch-ups without a usable change log.
    pub synthetic: u64,
}

pub fn stats(ed: &Editor) -> FontifyStats {
    ed.ext.get::<FontifyStats>().copied().unwrap_or_default()
}

pub(crate) fn stats_mut(ed: &mut Editor) -> &mut FontifyStats {
    ed.ext.get_or_default::<FontifyStats>()
}

pub(crate) fn schedule(cx: &mut Cx<'_>, b: BufferId, views: &[Shown]) {
    let ed = cx.editor();
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let (text, version) = (buffer.text().clone(), buffer.version());
    let Some(state) = state(ed, b).filter(|s| wants_checkpoints(s, text.len())) else {
        return;
    };
    let cache = state.fontification();
    // Sparse checkpoints near the visible rows may leave the chunk start out of reach.
    let padding = VIEWPORT_MARGIN + FONTIFY_SCAN;
    let waiting: Vec<&Shown> = views
        .iter()
        .filter(|v| {
            [v.range.start.saturating_sub(VIEWPORT_MARGIN), v.range.start]
                .into_iter()
                .any(|p| p > FONTIFY_SCAN && !cache.covers(p, FONTIFY_SCAN))
        })
        .collect();
    let reach = cache.reach();
    let short = reach.is_none_or(|reach| reach + SPARSE_SPAN.max(CHECKPOINT_SPAN) < text.len());
    // Incoming parts would invalidate the scan before it finishes.
    let wanted = text.len() > FONTIFY_SCAN
        && !state.loading
        && state.fontify.builder.is_none()
        && state.synced() == version
        && (short || !waiting.is_empty());
    if !wanted {
        return;
    }
    let first_view = waiting
        .iter()
        .map(|v| v.range.start.saturating_sub(padding))
        .min();
    let from = match (short, reach) {
        (true, Some(reach)) => first_view.map_or(reach, |v| v.min(reach)),
        (true, None) => 0,
        (false, _) => first_view.unwrap_or(0),
    };
    let seed = cache.seed(from).filter(|(at, _)| *at > 0);
    let end = if short {
        text.len()
    } else {
        waiting
            .iter()
            .map(|v| v.range.end + padding)
            .max()
            .unwrap_or(text.len())
    };
    let prio = if waiting.is_empty() {
        Prio::Background
    } else {
        Prio::Interactive
    };
    let def = Arc::clone(state.def());
    let schedule = ed.ext.get_or_default::<Schedule>();
    schedule.jobs += 1;
    let serial = schedule.jobs;
    let Some(state) = state_mut(ed, b) else {
        return;
    };
    let cancel = CancelToken::detached();
    state.fontify.builder = Some((serial, cancel.clone()));
    stats_mut(ed).builds += 1;
    let sparse = (text.len() > SPARSE_ABOVE).then_some(SPARSE_SPAN);
    let mut dense: Vec<Range<Pos>> = views
        .iter()
        .map(|v| v.range.start.saturating_sub(padding)..v.range.end + padding)
        .collect();
    dense.sort_by_key(|r| r.start);
    let sv = cx.services().clone();
    cx.spawn(
        TaskScope::Detached,
        "syntax checkpoints",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                let checkpoints = sv
                    .cpu
                    .run(prio, cancel, move |tok| {
                        let syntax = Syntax::fontifying(&text, &def.syntax.syntax, &NO_OVERRIDES, None);
                        syntax.build_checkpoints(seed, end, sparse, &dense, tok)
                    })
                    .await
                    .ok()
                    .flatten();
                let built = Built {
                    b,
                    serial,
                    version,
                    checkpoints,
                };
                let _ = core.update(|cx| finished(cx.editor(), built));
            })
        },
    );
}

fn wants_checkpoints(state: &super::state::SyntaxState, len: usize) -> bool {
    let fontify = &state.def().fontify;
    let heavy = state.blocked().is_some() || state.predicted(len) > MAX_PREDICTED;
    fontify.syntactic || (fontify.uses_checkpoints() && heavy)
}

pub(crate) struct Built {
    b: BufferId,
    serial: u64,
    version: Version,
    checkpoints: Option<FontCheckpoints>,
}

fn finished(ed: &mut Editor, built: Built) {
    if sched::held(ed).checkpoints {
        sched::queue_checkpoints(ed, built);
    } else {
        land(ed, built);
    }
}

/// Mark the buffer even after cancellation or lost change history so the scheduler retries.
pub(crate) fn land(ed: &mut Editor, built: Built) {
    let Built {
        b,
        serial,
        version,
        checkpoints: built,
    } = built;
    sched::sync(ed, b);
    let since = ed.buffers.get(b).and_then(|buffer| {
        let changes = if buffer.version() == version {
            Some(ChangeSet::empty(buffer.text().len()))
        } else {
            buffer.changes().since(version)
        };
        changes.map(|changes| (buffer.text().clone(), changes))
    });
    let Some(state) = state_mut(ed, b) else {
        return;
    };
    if state.fontify.builder.as_ref().is_none_or(|(s, _)| *s != serial) {
        return;
    }
    state.fontify.builder = None;
    let (Some(built), Some((text, changes))) = (built, since) else {
        sched::mark(ed, b);
        return;
    };
    let syntax = Syntax::fontifying(
        &text,
        &state.def().syntax.syntax,
        &NO_OVERRIDES,
        Some(&state.fontify.cache),
    );
    let scanned = built.scanned() as u64;
    let merged = state.fontify.cache.merge(built, &syntax, &changes);
    if merged {
        state.repaint();
    }
    let stats = stats_mut(ed);
    stats.checkpoint_bytes += scanned;
    stats.builds_landed += u64::from(merged);
    sched::mark(ed, b);
    sched::landings(ed).notify_waiters();
}
