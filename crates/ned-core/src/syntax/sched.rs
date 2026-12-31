// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Schedule parses and checkpoint scans for marked buffers. Each buffer has at most one
//! whole-file job. Its serial identifies the state that started it, and its composed change
//! tracks edits until the result arrives.

use std::mem;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, CancelToken, Cancelled, LanguageId, Pos, SubId, UnitId, ViewId};
use ned_lang::parse::{ChunkOutput, ParseError, ParseMode, ParseOutput};
use ned_lang::syntax::Overrides;
use ned_lang::{Parsed, run_parse};
use ned_text::TxMap;
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::Notify;

use super::barrier::MAX_PREDICTED;
use super::chunks::{self, RENEWAL};
use super::composed::{Composed, Step};
use super::fontify;
use super::languages;
use super::semantic;
use super::state::{
    Blocked, Job, ParseInput, SyntaxState, WHOLE_TREE_MAX_BYTES, physical_memory, state, state_mut,
    whole_tree_max,
};
use crate::buffer::BufferFlags;
use crate::command::{CmdError, CommandEnd, PostInvocationHook};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::event::bus::{Scope, Subscription};
use crate::event::kinds::EventKind;
use crate::option::opt;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::task::TaskScope;
use crate::value::{Callback, Value};

/// At this many edits, skip the idle wait for a whole-file reparse.
pub const EAGER_EDITS: usize = 5_000;

#[derive(Debug, Default)]
pub(crate) struct Schedule {
    dirty: FxHashSet<BufferId>,
    preparing: FxHashSet<LanguageId>,
    pub(crate) jobs: u64,
    watches: FxHashMap<BufferId, SubId>,
    unit: Option<UnitId>,
    /// Registry size and face revision at the last capture resolution.
    faces: (usize, u64),
}

/// Wake the fresh-tree barrier on preparation, parse and checkpoint results.
#[derive(Debug, Default)]
pub(crate) struct Landings(pub(crate) Rc<Notify>);

pub(crate) fn landings(ed: &mut Editor) -> Rc<Notify> {
    Rc::clone(&ed.ext.get_or_default::<Landings>().0)
}

pub(crate) fn mark(ed: &mut Editor, b: BufferId) {
    ed.ext.get_or_default::<Schedule>().dirty.insert(b);
}

pub(crate) fn marked(ed: &Editor, b: BufferId) -> bool {
    ed.ext.get::<Schedule>().is_some_and(|s| s.dirty.contains(&b))
}

pub fn refresh(cx: &mut Cx<'_>, b: BufferId) {
    refresh_with(cx, b, false);
}

/// A command waiting for a fresh tree bypasses the idle delay for heavy reparses.
pub fn refresh_waiting(cx: &mut Cx<'_>, b: BufferId) {
    refresh_with(cx, b, true);
}

/// Checks the current mode and size before the barrier commits a nested edit.
/// The change log can only be read once it includes that edit.
pub(super) fn can_parse(cx: &mut Cx<'_>, b: BufferId) -> bool {
    cx.editor().flush(b);
    attach_telling(cx, b);
    unblock(cx.editor(), b);
    state(cx.editor(), b).is_some_and(|s| s.blocked().is_none())
}

pub(crate) fn catch_up(cx: &mut Cx<'_>, b: BufferId) {
    attach_telling(cx, b);
    sync_noting(cx, b);
    resolve_faces(cx.editor(), b);
    unblock(cx.editor(), b);
    if needs_prepare(cx.editor(), b) {
        start_prepare(cx, b);
    }
}

fn refresh_with(cx: &mut Cx<'_>, b: BufferId, waiting: bool) {
    catch_up(cx, b);
    let ed = cx.editor();
    if state(ed, b).is_some() {
        let views = chunks::shown(ed, b);
        fontify::schedule(cx, b, &views);
        chunks::schedule(cx, b, &views);
        start_parse(cx, b, waiting, views);
    }
    watch_views(cx.editor(), b);
}

/// Watch viewport changes while the painter needs chunks or denser syntax checkpoints.
/// Scrolling can bypass command hooks. Each visible-range event costs a turn of the loop.
fn watch_views(ed: &mut Editor, b: BufferId) {
    let wanted = state(ed, b).is_some_and(|s| {
        (s.chunks_allowed() && chunks::needs_chunks(s))
            || (s.synced_text().len() > fontify::SPARSE_ABOVE
                && s.def().fontify.syntactic
                && s.whole().is_none())
    });
    let schedule = ed.ext.get_or_default::<Schedule>();
    match (wanted, schedule.watches.get(&b).copied()) {
        (true, None) => {
            // The bus already dropped subscriptions for killed buffers.
            schedule
                .watches
                .retain(|watched, _| ed.buffers.get(*watched).is_some());
            let owner = *schedule.unit.get_or_insert_with(|| ed.units.open("syntax views"));
            let id = ed.subscribe(Subscription {
                id: SubId::default(),
                kind: EventKind::ViewVisibleRange,
                priority: 0,
                scope: Scope::Buffer(b),
                once: false,
                is_async: false,
                callback: Callback::Rust(Rc::new(on_buffer_event)),
                owner,
            });
            ed.ext.get_or_default::<Schedule>().watches.insert(b, id);
        }
        (false, Some(id)) => {
            schedule.watches.remove(&b);
            ed.reg.subscriptions.remove(id);
        }
        _ => {}
    }
}

fn attach_telling(cx: &mut Cx<'_>, b: BufferId) {
    if let Some(language) = attach(cx.editor(), b) {
        languages::used(cx, language);
    }
}

/// Keep the state across modes of the same language. Return only newly attached languages.
fn attach(ed: &mut Editor, b: BufferId) -> Option<LanguageId> {
    let buffer = ed.buffers.get(b)?;
    let major = buffer.major;
    let current = buffer.ext.get::<SyntaxState>().map(|s| (s.mode(), s.language()));
    if current.is_some_and(|(mode, _)| mode == major) {
        return None;
    }
    let def = languages::mode_language(ed, major).and_then(|id| languages::languages(ed).get(id));
    match (current, def) {
        (Some((_, language)), Some(def)) if language == def.id => {
            if let Some(state) = state_mut(ed, b) {
                state.set_mode(major);
            }
        }
        (_, Some(def)) => {
            let (text, version) = (buffer.text().clone(), buffer.version());
            let id = def.id;
            let fresh = SyntaxState::new(def, major, &text, version);
            if current.is_some() {
                forget(ed, b);
            }
            ed.buffers.get_mut(b)?.ext.insert(fresh);
            return Some(id);
        }
        (Some(_), None) => forget(ed, b),
        (None, None) => {}
    }
    None
}

pub(crate) fn detach(ed: &mut Editor, b: BufferId) {
    forget(ed, b);
    mark(ed, b);
}

/// Free trees off the core so killing a highlighted buffer need not wait for them.
pub(crate) fn forget(ed: &mut Editor, b: BufferId) {
    if let Some(buf) = ed.buffers.get_mut(b)
        && buf.ext.remove::<SyntaxState>().is_some()
    {
        wake_barriers(ed);
    }
}

fn wake_barriers(ed: &Editor) {
    if let Some(landings) = ed.ext.get::<Landings>() {
        landings.0.notify_waiters();
    }
}

pub fn sync(ed: &mut Editor, b: BufferId) {
    semantic::sync(ed, b);
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let loading = buffer.flags.contains(BufferFlags::LOADING);
    let Some(state) = buffer.ext.get::<SyntaxState>() else {
        return;
    };
    let (synced, version) = (state.synced(), buffer.version());
    if synced == version && state.loading == loading {
        return;
    }
    let since = buffer.changes().since(synced);
    let text = buffer.text().clone();
    let Some(state) = state_mut(ed, b) else {
        return;
    };
    state.loading = loading;
    let caught = state.sync(&text, version, since);
    let stats = fontify::stats_mut(ed);
    stats.checkpoints_kept += caught.followed.kept as u64;
    stats.checkpoints_dropped += caught.followed.dropped as u64;
    stats.synthetic += u64::from(caught.synthetic);
    let given_up = caught.given_up.is_some();
    reap(caught.given_up, caught.dropped);
    if given_up {
        super::matching::overrides_changed(ed, b, 0);
    }
}

fn resolve_faces(ed: &mut Editor, b: BufferId) {
    let layer = ed.buffers.get(b).and_then(|buf| buf.ext.get::<semantic::Layer>());
    if state(ed, b).is_none_or(|s| s.faces.is_current(ed)) && layer.is_none_or(|s| s.faces.is_current(ed)) {
        return;
    }
    let table = super::decorator::faces(ed);
    if let Some(layer) = ed
        .buffers
        .get_mut(b)
        .and_then(|buf| buf.ext.get_mut::<semantic::Layer>())
    {
        layer.faces = table.clone();
        layer.epoch = super::state::next_epoch();
    }
    if let Some(state) = state_mut(ed, b) {
        state.faces = table;
        state.repaint();
    }
}

/// Theme changes can add or remove captures even in buffers no edit marks.
fn reface(ed: &mut Editor) {
    let now = (ed.reg.faces.len(), crate::face::changes(ed));
    let schedule = ed.ext.get_or_default::<Schedule>();
    if schedule.faces == now {
        return;
    }
    schedule.faces = now;
    let buffers: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(_, buffer)| {
            buffer.ext.get::<SyntaxState>().is_some() || buffer.ext.get::<semantic::Layer>().is_some()
        })
        .map(|(b, _)| b)
        .collect();
    for b in buffers {
        resolve_faces(ed, b);
    }
}

/// Recheck the size limit in both directions as the text changes.
fn unblock(ed: &mut Editor, b: BufferId) {
    let Some(state) = state(ed, b) else {
        return;
    };
    if state.def().grammar.is_none() {
        return;
    }
    let ratio = state.def().fontify.tree_bytes_per_byte;
    let limit = opt(ed, WHOLE_TREE_MAX_BYTES, b, ViewId::default());
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let len = buffer.text().len();
    let bytes_per_line = len / buffer.text().line_count().max(1) as usize;
    let max = whole_tree_max(limit, ratio, physical_memory(), bytes_per_line);
    let Some(state) = buffer.ext.get_mut::<SyntaxState>() else {
        return;
    };
    state.whole_max = max;
    match state.blocked {
        Some(Blocked::TooLarge) if len <= max => state.blocked = None,
        None if len > max => {
            state.blocked = Some(Blocked::TooLarge);
            if let Some(old) = state.give_up_whole() {
                reap(Some(old), Vec::new());
                super::matching::overrides_changed(ed, b, 0);
            }
            wake_barriers(ed);
        }
        _ => {}
    }
}

/// Also adopts prewarmed results.
fn needs_prepare(ed: &mut Editor, b: BufferId) -> bool {
    let Some(state) = state(ed, b) else {
        return false;
    };
    if state.prepared().is_some() || matches!(state.blocked(), Some(Blocked::NoGrammar | Blocked::Failed(_)))
    {
        return false;
    }
    let def = Arc::clone(state.def());
    let ready = ed
        .ext
        .get_mut::<languages::LanguageService>()
        .and_then(|svc| svc.adopt(&def).cloned());
    match ready {
        Some(prepared) => {
            if let Some(state) = state_mut(ed, b) {
                state.set_prepared(prepared);
            }
            false
        }
        None => true,
    }
}

/// All buffers waiting for the same language share one preparation.
fn start_prepare(cx: &mut Cx<'_>, b: BufferId) {
    let Some(id) = state(cx.editor(), b).map(SyntaxState::language) else {
        return;
    };
    let visible = cx.editor().view_showing(b).is_some();
    if !cx.editor().ext.get_or_default::<Schedule>().preparing.insert(id) {
        return;
    }
    let prio = if visible {
        Prio::Interactive
    } else {
        Prio::Background
    };
    cx.spawn(
        TaskScope::Detached,
        "syntax prepare",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                let _ = languages::prepare_at(&core, id, prio).await;
                let _ = core.update(|cx| prepared(cx.editor(), id));
            })
        },
    );
}

fn prepared(ed: &mut Editor, id: LanguageId) {
    ed.ext.get_or_default::<Schedule>().preparing.remove(&id);
    // A redefinition between preparation and delivery invalidates the service's cached result.
    let svc = ed.ext.get::<languages::LanguageService>();
    let ready = svc.and_then(|svc| svc.prepared(id)).cloned();
    let failed = svc.and_then(|svc| svc.failure(id)).cloned();
    let has_grammar = languages::languages(ed)
        .get(id)
        .is_some_and(|def| def.grammar.is_some());
    if has_grammar {
        wake_awaiting(ed, id);
    }
    let buffers: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(_, buffer)| {
            buffer
                .ext
                .get::<SyntaxState>()
                .is_some_and(|s| s.language() == id && s.prepared().is_none())
        })
        .map(|(b, _)| b)
        .collect();
    for b in buffers {
        let Some(state) = state_mut(ed, b) else {
            continue;
        };
        if let Some(prepared) = &ready {
            state.set_prepared(prepared.clone());
        } else if !has_grammar {
            state.blocked = Some(Blocked::NoGrammar);
        } else if let Some(reason) = &failed {
            state.blocked = Some(Blocked::Failed(Arc::clone(reason)));
        }
        mark(ed, b);
    }
    landings(ed).notify_waiters();
}

/// `from` is the first override difference in the job's text. `edited` counts inserted bytes.
pub(crate) struct Landed {
    out: ParseOutput,
    overrides: Overrides,
    from: Option<Pos>,
    edited: usize,
}

pub(crate) type FullOutcome = Result<Result<Landed, ParseError>, Cancelled>;

pub(crate) type ChunkOutcome = Result<Result<ChunkOutput, ParseError>, Cancelled>;

fn due(cx: &mut Cx<'_>, b: BufferId, waiting: bool) -> Option<Prio> {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let visible = ed.view_showing(b).is_some();
    let len = ed.buffers.get(b)?.text().len();
    let state = state(ed, b)?;
    if !state.wants_parse() || state.job.is_some() {
        return None;
    }
    let heavy = state.predicted(len) > MAX_PREDICTED;
    let light = if visible {
        Prio::Interactive
    } else {
        Prio::Background
    };
    let Some(whole) = state.whole() else {
        // A viewport chunk covers the wait for the first heavy parse.
        return Some(if heavy { Prio::Background } else { light });
    };
    if !heavy || waiting {
        return Some(light);
    }
    // Chunks and syntax corrections cover visible edits while a heavy reparse waits for idle time.
    let quiet = state
        .edited
        .is_none_or(|at| now.saturating_duration_since(at) >= RENEWAL);
    if quiet || whole.change.edits() >= EAGER_EDITS || state.reparse {
        return Some(Prio::Background);
    }
    if let Some(deadline) = state.edited.map(|at| at + RENEWAL) {
        wake_at(cx, b, deadline);
    }
    None
}

/// An earlier wake-up suffices because its refresh arms the next deadline.
pub(crate) fn wake_at(cx: &mut Cx<'_>, b: BufferId, deadline: std::time::Instant) {
    match state_mut(cx.editor(), b) {
        Some(state) if state.wake.is_none_or(|armed| deadline < armed) => state.wake = Some(deadline),
        _ => return,
    }
    cx.spawn(
        TaskScope::Detached,
        "syntax idle",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                core.sleep_until(deadline).await;
                let _ = core.update(|cx| {
                    let ed = cx.editor();
                    if let Some(state) = state_mut(ed, b)
                        && state.wake == Some(deadline)
                    {
                        state.wake = None;
                    }
                    mark(ed, b);
                });
            })
        },
    );
}

fn start_parse(cx: &mut Cx<'_>, b: BufferId, waiting: bool, views: Vec<chunks::Shown>) {
    let Some(prio) = due(cx, b, waiting) else {
        return;
    };
    let sv = cx.services().clone();
    let ed = cx.editor();
    let all = Arc::clone(languages::languages(ed));
    let resolver = Arc::new(languages::service(ed, &sv).resolver(all));
    let schedule = ed.ext.get_or_default::<Schedule>();
    schedule.jobs += 1;
    let serial = schedule.jobs;
    let Some(state) = state_mut(ed, b) else {
        return;
    };
    let Some(mut input) = state.job_input(resolver) else {
        return;
    };
    input.job.viewports = views.into_iter().map(|v| v.range).collect();
    let cancel = CancelToken::detached();
    state.job = Some(Job {
        serial,
        change: Composed::new(input.job.text.clone(), input.job.version),
        cancel: cancel.clone(),
    });
    // Clear now so landing this job cannot erase a reparse requested while it runs.
    state.reparse = false;
    fontify::stats_mut(ed).full_jobs += 1;
    cx.spawn(
        TaskScope::Detached,
        "syntax parse",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                let outcome = sv.cpu.run(prio, cancel, move |tok| run_job(input, tok)).await;
                let _ = core.update(|cx| land(cx, b, serial, outcome));
            })
        },
    );
}

fn run_job(input: ParseInput, tok: &CancelToken) -> Result<Landed, ParseError> {
    let ParseInput { job, overrides } = input;
    let edited = if job.previous.is_some() {
        inserted_bytes(&job.edits)
    } else {
        0
    };
    let out = run_parse(job, tok)?;
    let (overrides, from) = match overrides {
        None => (Overrides::new(), None),
        Some((kind, previous, maps)) => {
            let previous = previous.moved_through(&maps);
            let tree = &out.parsed.tree;
            let new = match out.mode {
                ParseMode::Incremental => kind.recompute(tree.root(), tree.text(), &previous, &out.changed),
                ParseMode::Full => kind.compute(tree.root(), tree.text()),
            };
            let from = previous.first_difference(&new);
            (new, from)
        }
    };
    Ok(Landed {
        out,
        overrides,
        from,
        edited,
    })
}

fn inserted_bytes(maps: &[Arc<TxMap>]) -> usize {
    maps.iter()
        .flat_map(|map| map.edits())
        .map(|edit| edit.new_end - edit.start)
        .sum()
}

/// Even on failure, mark the buffer and wake the barrier.
pub(crate) fn land(cx: &mut Cx<'_>, b: BufferId, serial: u64, outcome: FullOutcome) {
    let ed = cx.editor();
    let ours = state(ed, b)
        .and_then(|s| s.job.as_ref())
        .is_some_and(|job| job.serial == serial);
    if !ours {
        return;
    }
    if held(ed).full {
        ed.ext.get_or_default::<Hold>().full.push((b, serial, outcome));
        return;
    }
    sync(ed, b);
    let mut pending = Vec::new();
    let mut overrides_from = None;
    let mut landed = false;
    let mut incremental = false;
    if let Some(state) = state_mut(ed, b)
        && let Some(job) = state.job.take()
    {
        match outcome {
            Ok(Ok(Landed {
                out,
                overrides,
                from,
                edited,
            })) => {
                let len = out.parsed.tree.text().len();
                state.predict.record(out.mode, out.took, len, edited);
                incremental = out.mode == ParseMode::Incremental;
                pending = out.pending;
                let swap = state.land(out.parsed, overrides, from, job.change);
                reap(swap.old, swap.chunks);
                overrides_from = swap.overrides_from;
                landed = true;
            }
            Ok(Err(ParseError::TooLarge { .. })) => state.blocked = Some(Blocked::TooLarge),
            Ok(Err(err @ ParseError::Language { .. })) => {
                state.blocked = Some(Blocked::Failed(Arc::from(err.to_string())));
            }
            Ok(Err(_)) | Err(Cancelled) => {}
        }
    }
    if landed {
        let stats = fontify::stats_mut(ed);
        stats.full_landed += 1;
        stats.full_incremental += u64::from(incremental);
    }
    if let Some(pos) = overrides_from {
        super::matching::overrides_changed(ed, b, pos);
    }
    prepare_injected(cx, b, &pending);
    let ed = cx.editor();
    mark(ed, b);
    landings(ed).notify_waiters();
}

pub(super) fn reap(old: Option<Parsed>, chunks: Vec<chunks::ChunkTree>) {
    if let Some(old) = old {
        ned_base::defer_drop(old);
    }
    for chunk in chunks {
        ned_base::defer_drop(chunk.parsed);
    }
}

/// For injections without a grammar, call [`languages::on_use`] once so a pack can load it.
pub(crate) fn prepare_injected(cx: &mut Cx<'_>, b: BufferId, names: &[Arc<str>]) {
    let ed = cx.editor();
    let languages = Arc::clone(languages::languages(ed));
    let (bare, ids): (Vec<LanguageId>, Vec<LanguageId>) = names
        .iter()
        .filter_map(|name| languages.for_injection(name))
        .partition(|id| languages.get(*id).is_some_and(|def| def.grammar.is_none()));
    let schedule = ed.ext.get_or_default::<Schedule>();
    let (ids, elsewhere): (Vec<LanguageId>, Vec<LanguageId>) =
        ids.into_iter().partition(|id| schedule.preparing.insert(*id));
    let mut told = Vec::new();
    if let Some(state) = state_mut(ed, b) {
        for id in bare {
            if !state.awaiting.contains(&id) {
                state.awaiting.push(id);
                told.push(id);
            }
        }
        for id in elsewhere {
            if !state.awaiting.contains(&id) {
                state.awaiting.push(id);
            }
        }
    }
    for id in told {
        languages::used(cx, id);
    }
    if ids.is_empty() {
        return;
    }
    cx.spawn(
        TaskScope::Detached,
        "syntax injections",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                for id in ids {
                    let outcome = languages::prepare_at(&core, id, Prio::Background).await;
                    if let Err(err) = &outcome {
                        tracing::debug!(target: "ned_core", "an injected language: {err}");
                    }
                    // Buffers that attached during preparation are waiting for this result too.
                    let _ = core.update(|cx| prepared(cx.editor(), id));
                }
                let _ = core.update(|cx| {
                    let ed = cx.editor();
                    if let Some(state) = state_mut(ed, b) {
                        state.reparse = true;
                        state.injection_epoch += 1;
                    }
                    mark(ed, b);
                });
            })
        },
    );
}

fn wake_awaiting(ed: &mut Editor, id: LanguageId) {
    let awaiting: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(_, buffer)| {
            buffer
                .ext
                .get::<SyntaxState>()
                .is_some_and(|s| s.awaiting.contains(&id))
        })
        .map(|(b, _)| b)
        .collect();
    for b in awaiting {
        if let Some(state) = state_mut(ed, b) {
            state.awaiting.retain(|&awaited| awaited != id);
            state.reparse = true;
            state.injection_epoch += 1;
        }
        mark(ed, b);
    }
}

#[derive(Default)]
pub(crate) struct Hold {
    flags: HoldFlags,
    full: Vec<(BufferId, u64, FullOutcome)>,
    chunks: Vec<(BufferId, u64, ChunkOutcome)>,
    checkpoints: Vec<fontify::Built>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HoldFlags {
    pub full: bool,
    pub chunks: bool,
    pub checkpoints: bool,
}

pub fn held(ed: &Editor) -> HoldFlags {
    ed.ext.get::<Hold>().map(|h| h.flags).unwrap_or_default()
}

pub(crate) fn queue_chunk(ed: &mut Editor, b: BufferId, serial: u64, outcome: ChunkOutcome) {
    ed.ext.get_or_default::<Hold>().chunks.push((b, serial, outcome));
}

pub(crate) fn queue_checkpoints(ed: &mut Editor, built: fontify::Built) {
    ed.ext.get_or_default::<Hold>().checkpoints.push(built);
}

/// Tests hold results to inspect a frame before they land. Release in arrival order within
/// each kind, checkpoints first, then chunks, then whole-file parses.
pub fn hold(cx: &mut Cx<'_>, flags: HoldFlags) {
    let hold = cx.editor().ext.get_or_default::<Hold>();
    hold.flags = flags;
    let built = if flags.checkpoints {
        Vec::new()
    } else {
        mem::take(&mut hold.checkpoints)
    };
    let full = if flags.full {
        Vec::new()
    } else {
        mem::take(&mut hold.full)
    };
    let queued = if flags.chunks {
        Vec::new()
    } else {
        mem::take(&mut hold.chunks)
    };
    for built in built {
        fontify::land(cx.editor(), built);
    }
    for (b, serial, outcome) in queued {
        chunks::land(cx, b, serial, outcome);
    }
    for (b, serial, outcome) in full {
        land(cx, b, serial, outcome);
    }
}

fn step(cx: &mut Cx<'_>) {
    reface(cx.editor());
    let dirty = mem::take(&mut cx.editor().ext.get_or_default::<Schedule>().dirty);
    for b in dirty {
        refresh(cx, b);
    }
}

fn on_buffer_event(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = args.first().and_then(Value::as_buffer) {
        mark(cx.editor(), b);
    }
    Ok(Value::Nil)
}

/// Sync after a command so the next command sees overrides for the text it reads.
struct CatchUp;

impl PostInvocationHook for CatchUp {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        attach_telling(cx, inv.buffer);
        sync_noting(cx, inv.buffer);
        if state(cx.editor(), inv.buffer).is_some_and(|s| s.whole().is_none()) {
            mark(cx.editor(), inv.buffer);
        }
    }
}

/// Whole-file reparses and chunk renewals measure idle time from the same edit.
fn sync_noting(cx: &mut Cx<'_>, b: BufferId) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let before = state(ed, b).map(SyntaxState::synced);
    sync(ed, b);
    if let Some(state) = state_mut(ed, b)
        && before.is_some_and(|v| v != state.synced())
    {
        // A pause at least as long as the hold ends it, even if the view moved away and requested
        // no edit chunks. The next burst must cancel jobs again before it holds them.
        if let (Some(at), Some(hold)) = (state.edited, state.edit_hold)
            && at + hold <= now
        {
            state.edit_hold = None;
            state.edit_superseded = 0;
        }
        state.edited = Some(now);
    }
}

/// For tools and tests without a CPU pool. Never run on the core of a running editor.
pub fn parse_blocking(
    ed: &mut Editor,
    b: BufferId,
    grammar_cache: Option<&std::path::Path>,
) -> Result<(), CmdError> {
    attach(ed, b);
    sync(ed, b);
    unblock(ed, b);
    let Some(def) = state(ed, b).map(|s| Arc::clone(s.def())) else {
        return Ok(());
    };
    if def.grammar.is_none() {
        return Ok(());
    }
    let tok = CancelToken::never();
    let all = Arc::clone(languages::languages(ed));
    let svc = languages::tool_service(ed, grammar_cache);
    let prepared = match svc.prepared(def.id) {
        Some(prepared) => prepared.clone(),
        None => {
            let prepared = languages::prepare_blocking(&def, svc.grammars(), svc.queries(), &tok)
                .map_err(|err| CmdError::user(err.to_string()))?;
            svc.insert_prepared(def.id, prepared.clone());
            prepared
        }
    };
    let resolver = Arc::new(svc.resolver(all));
    let Some(state) = state_mut(ed, b) else {
        return Ok(());
    };
    state.set_prepared(prepared);
    let Some(input) = state.job_input(resolver) else {
        return Ok(());
    };
    let (version, text) = (input.job.version, input.job.text.clone());
    let landed = run_job(input, &tok).map_err(|err| CmdError::user(err.to_string()))?;
    sync(ed, b);
    let mut change = Composed::new(text.clone(), version);
    if let Some(buffer) = ed.buffers.get(b)
        && let Some(since) = buffer.changes().since(version)
    {
        change.push(&Step::new(&since, &text, buffer.text()));
    }
    if let Some(state) = state_mut(ed, b) {
        let swap = state.land(landed.out.parsed, landed.overrides, landed.from, change);
        reap(swap.old, swap.chunks);
        if let Some(pos) = swap.overrides_from {
            super::matching::overrides_changed(ed, b, pos);
        }
    }
    Ok(())
}

type Subscriber = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.background("syntax", step);
    reg.post_invocation(Rc::new(CatchUp));
    let subscribers: [(EventKind, Subscriber); 2] = [
        (EventKind::BufferChanged, on_buffer_event),
        (EventKind::BufferModeChanged, on_buffer_event),
    ];
    for (kind, callback) in subscribers {
        reg.on(Subscription {
            id: Default::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(callback)),
            owner: reg.unit(),
        });
    }
    Ok(())
}
