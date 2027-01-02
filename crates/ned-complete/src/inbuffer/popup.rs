// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The in-buffer completion popup belongs to the window that started the request.
//! Its layout follows Zed's completion menu (`docs/legal/THIRD_PARTY.d/completion.md`).
//! Show the highest-priority provider with matches.
//! Keep the selected command as more providers answer for the same input.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use ned_base::{
    AnchorId, BatchLimits, BufferId, CancelToken, ColumnUnit, CommandId, FrameId, Pos, StateId, SubId,
    UnitId, Version, ViewId,
};
use ned_core::command::dispatch::run_nested;
use ned_core::command::kbd_macro;
use ned_core::command::lazy::load_lazy;
use ned_core::command::{
    Args, CmdFlags, CmdResult, CommandContext, CommandDef, Handler, Invocation, InvokeOrigin, StaticPlace,
};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::keymap::resolve::{self, Outcome};
use ned_core::keymap::transient::push_transient_for;
use ned_core::keymap::{Keep, LookupOpts, Transient, TransientId, pop_transient};
use ned_core::option::{TAB_WIDTH, opt};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{BatchApply, Progress, StreamStep, TaskScope};
use ned_core::syntax::snippet::SnippetFaces;
use ned_core::value::{Callback, Value};
use ned_core::{AsyncCx, CmdError, Cx, Editor, ReadCx};
use ned_match::{Case, Pattern};
use ned_text::{Anchor, Gravity, Selection};
use tokio::sync::oneshot;

use super::doc::{self, DocFaces};
use super::menu::{self, Menu, Row, RowLook, Rows};
use super::{Acceptance, CompletionProvider, CompletionRequest, current_range, trigger};
use crate::act::{self, Navigable, Step};
use crate::presenter::canvas::{Canvas, Surface, frame_cells};
use crate::presenter::ghost::{GHOST_FACE, GHOST_UNIQUE_FACE, Ghost};
use crate::presenter::popup::COUNT;
use crate::presenter::style;
use crate::source::{Candidate, CandidateBatch, hand_over, take_handed};

pub const POPUP_MAP: &str = "completion-popup";

pub const INLINE_MAP: &str = "completion-inline";

const DOC_CODE_FACE: &str = "markdown-inline-code";

/// Delay lower-priority matches so buffer words don't flash before clangd answers `d.`.
const HOLD: Duration = Duration::from_millis(500);

ned_core::declare_options! {
    /// The most rows the completion popup shows, in buffers (`complete.at_point`)
    /// and in prompts under `prompt.completion_ui = popup`; more candidates scroll, a thumb showing where.
    pub POPUP_MAX_ROWS: usize = "completion.popup_max_rows", default COUNT, scopes GLOBAL, flags PERSIST,
        type ned_core::option::OptType::Int { min: 1, max: 100 }, example 15;
    /// When the completion popup shows the candidates: `always`, as soon as the completion starts, or
    /// `typing`, from the first character typed or deleted after it on (as fd's and rg's prompts show
    /// nothing before the input); until then the keys are the buffer's or the prompt's, so `\<prompt>\[prompt.submit]` submits a
    /// prompt with the common prefix `\<prompt>\[complete.at_point]` inserted. The `inline` layout's is `prompt.inline_reveal`.
    pub POPUP_REVEAL: Reveal = "completion.popup_reveal", default Reveal::Always, scopes GLOBAL,
        flags PERSIST, example Reveal::Typing;
    /// Which keys insert from the completion popup: `tab_and_enter` preselects the
    /// first candidate and inserts it with `TAB` or `RET`; `tab_only` inserts with `TAB` alone, `RET`
    /// ending the completion and acting as without it (a newline); `tab_and_go` preselects nothing, `TAB`
    /// moves to the next candidate (past the last back to none) and `RET` inserts only once one is
    /// current. `C-RET` inserts under all three.
    pub KEYS: Scheme = "completion.keys", default Scheme::Enter, scopes GLOBAL, flags PERSIST,
        example Scheme::Go;
    /// When the completion popup shows the current candidate's documentation beside it.
    /// With `auto` (the default), it appears as soon as a candidate with documentation is current.
    /// With `toggle`, it waits for `\<completion-popup>\[completion.doc_toggle]`. Use the same command
    /// to show or hide it in either mode.
    pub POPUP_DOC: PopupDoc = "completion.popup_doc", default PopupDoc::Auto, scopes GLOBAL,
        flags PERSIST, example PopupDoc::Toggle;
    /// Whether the completion popup's rows start with their kind's tag before the label, which shows as code
    /// in its language's faces either way. Off by default.
    pub POPUP_KIND: bool = "completion.popup_kind", default false, scopes GLOBAL, flags PERSIST,
        example true;
}

ned_core::option_enum! {
    /// When the completion popup shows the candidates (`completion.popup_reveal`).
    enum Reveal {
        /// As soon as the completion starts.
        Always = "always",
        /// From the first character typed or deleted after it on.
        Typing = "typing",
    }
}

ned_core::option_enum! {
    /// A key scheme of `completion.keys`.
    enum Scheme {
        /// `TAB` or `RET` inserts the preselected first candidate.
        Enter = "tab_and_enter",
        /// `TAB` inserts and a plain `RET` passes through.
        Only = "tab_only",
        /// Nothing preselected. `TAB` moves on, `RET` inserts the current one.
        Go = "tab_and_go",
    }
}

fn row_look(ed: &Editor) -> RowLook {
    RowLook {
        tags: global(ed, POPUP_KIND),
    }
}

ned_core::option_enum! {
    /// When a completion's documentation shows (`completion.popup_doc`).
    enum PopupDoc {
        /// For every current candidate that has some.
        Auto = "auto",
        /// Once `completion.doc_toggle` asks.
        Toggle = "toggle",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DocShow {
    Off,
    Auto,
    /// `completion.doc_toggle` asked: a candidate without documentation shows its annotation.
    Asked,
}

fn doc_show(ed: &Editor) -> DocShow {
    match global(ed, POPUP_DOC) {
        PopupDoc::Toggle => DocShow::Off,
        PopupDoc::Auto => DocShow::Auto,
    }
}

fn scheme(ed: &Editor) -> Scheme {
    global(ed, KEYS)
}

fn global<T: ned_core::option::OptValue>(ed: &Editor, key: ned_core::option::Opt<T>) -> T {
    ned_core::option::opt(ed, key, BufferId::default(), ViewId::default())
}

const SCROLL_MARGIN: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Start {
    Popup,
    Auto,
    Ghost,
    /// Wait for all providers. A sole prefix match wins even if other candidates match.
    Insert,
}

struct Part {
    provider: Rc<dyn CompletionProvider>,
    req: CompletionRequest,
    // A prefix can update earlier cursors before its transaction commits.
    // Buffer anchors follow each flush, including edits within one version.
    anchor: Anchor,
    field: Anchor,
    /// The text from the earliest provider anchor to this field, such as the directory before a name.
    context: String,
    /// The text the provider was asked to complete: an input that no longer extends it asks again.
    asked: String,
    candidates: Vec<Candidate>,
    keys: rustc_hash::FxHashMap<Arc<str>, usize>,
    /// Bumped whenever `candidates` change.
    revision: u64,
    filtered: Option<Filtered>,
    /// While awaiting a replacement, the old rows stay visible. The listed slots
    /// survive the swap if a narrower lookup omits their keys.
    keep_on_replace: Option<Vec<u32>>,
    /// Keep the list the user chose from if an update removes their choice.
    frozen: bool,
    ended: bool,
    /// Bumped when the provider is asked again: batches of an older request are dropped.
    epoch: u64,
    retired: Rc<Cell<bool>>,
}

struct Separators {
    fields: Vec<std::ops::Range<Anchor>>,
    primary: usize,
    generation: u64,
    /// Each extra head shares a filter until the popup knows the replacement.
    shared: Vec<(AnchorId, Anchor)>,
}

struct Completion {
    id: u64,
    view: ViewId,
    buffer: BufferId,
    frame: FrameId,
    /// The modal state it started in: leaving it quits.
    state: Option<StateId>,
    /// The buffer version the parts' positions are for.
    version: Version,
    seen: Pos,
    parts: Vec<Part>,
    shown: Option<Shown>,
    selected: Option<usize>,
    /// Unlike a row number, a candidate's slot survives reordering as batches arrive.
    chosen: Option<Chosen>,
    first: usize,
    separator: Option<Separators>,
    start: Start,
    /// A prompt waits for the initial insertion attempt, a replay for the first usable rows.
    /// Ending completion earlier drops the sender, which also ends the wait.
    settled: Option<oneshot::Sender<()>>,
    popup: Option<Menu>,
    ghost: Option<(Ghost, TransientId)>,
    doc: Option<(Surface, String)>,
    doc_show: DocShow,
    echoed: Option<String>,
    rows: usize,
    /// While waiting for typing, leave the prompt's or buffer's keys active.
    hidden: Option<Waiting>,
    /// A quit must dismiss even a hidden popup whose keys are inactive.
    quit: u64,
    transient: Option<TransientId>,
    subscription: Option<SubId>,
    cancel: CancelToken,
    hold_until: Instant,
}

struct Filtered {
    input: String,
    revision: u64,
    rows: Vec<u32>,
}

/// Match style prefixes and regex operators can widen a match, invalidating the cached rows.
fn narrows_input(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | ' ')
}

impl Part {
    fn restart(&mut self, cancel: &CancelToken) {
        self.req.cancel.cancel();
        self.req.cancel = cancel.child();
        self.req.incomplete = Default::default();
        self.retired.set(true);
        self.retired = Rc::new(Cell::new(false));
        self.epoch += 1;
    }

    fn clear(&mut self) {
        self.candidates.clear();
        self.keys.clear();
        self.keep_on_replace = None;
        self.revision += 1;
    }

    fn replace(&mut self, batch: CandidateBatch) {
        let keep = self.keep_on_replace.take().unwrap_or_default();
        let old = (!keep.is_empty()).then(|| std::mem::take(&mut self.candidates));
        self.clear();
        batch.append_to(&mut self.candidates, &mut self.keys);
        if let Some(old) = old {
            let missing = keep
                .into_iter()
                .map(|i| &old[i as usize])
                .filter(|row| row.key.as_ref().is_some_and(|key| !self.keys.contains_key(key)))
                .cloned()
                .collect();
            CandidateBatch(missing).append_to(&mut self.candidates, &mut self.keys);
        }
    }

    fn filter(&mut self, input: &str, pattern: &Pattern) -> Vec<u32> {
        let earlier = self.filtered.as_ref().filter(|f| {
            f.revision == self.revision
                && input.starts_with(f.input.as_str())
                && input.chars().all(narrows_input)
        });
        let matched = match earlier {
            Some(f) if f.input == input => f.rows.clone(),
            Some(f) => {
                let texts = f.rows.iter().map(|&i| &*self.candidates[i as usize].text);
                ned_match::filter(pattern, texts)
                    .into_iter()
                    .map(|k| f.rows[k as usize])
                    .collect()
            }
            None => ned_match::filter(pattern, self.candidates.iter().map(|c| &*c.text)),
        };
        let matched = with_annotations(pattern, &self.candidates, matched);
        self.filtered = Some(Filtered {
            input: input.to_owned(),
            revision: self.revision,
            rows: matched.clone(),
        });
        matched
    }
}

fn with_annotations(pattern: &Pattern, candidates: &[Candidate], mut matched: Vec<u32>) -> Vec<u32> {
    if pattern.has_annotation_components() {
        matched.retain(|&i| {
            let annotation = candidates.get(i as usize).and_then(|c| c.annotation.as_deref());
            pattern.matches_annotation(annotation)
        });
    }
    matched
}

enum Waiting {
    Since(String),
    Rearm,
}

struct Shown {
    part: usize,
    input: String,
    rows: Vec<usize>,
    pattern: Pattern,
}

/// Later batches can update the selected candidate in place.
#[derive(Clone, Copy)]
struct Chosen {
    part: usize,
    epoch: u64,
    item: usize,
    navigated: bool,
}

impl Chosen {
    fn by_key(self, source: &Part, key: &str) -> Option<Self> {
        Some(Self {
            epoch: source.epoch,
            item: *source.keys.get(key)?,
            ..self
        })
    }

    fn row(self, shown: &Shown, epoch: u64) -> Option<usize> {
        if self.part == shown.part && self.epoch == epoch {
            shown.rows.iter().position(|i| *i == self.item)
        } else {
            None
        }
    }
}

#[derive(Default)]
struct State {
    current: Option<Completion>,
    next: u64,
    unit: Option<UnitId>,
}

fn state(ed: &mut Editor) -> &mut State {
    ed.ext.get_or_default::<State>()
}

fn provider_buffer(ed: &Editor, provider: &str) -> Option<BufferId> {
    ed.ext
        .get::<State>()
        .and_then(|s| s.current.as_ref())
        .filter(|c| c.parts.iter().any(|part| part.provider.name() == provider))
        .map(|c| c.buffer)
}

/// Whether the current completion includes this provider for the given buffer.
pub fn active_provider(ed: &Editor, buffer: BufferId, provider: &str) -> bool {
    provider_buffer(ed, provider) == Some(buffer)
}

/// Reapply a provider's filter without discarding its rows or cancelling a pending request.
pub fn refilter(cx: &mut Cx<'_>, provider: &str) {
    if provider_buffer(cx.editor(), provider).is_some() {
        refresh(cx);
    }
}

pub(crate) fn is_open(ed: &Editor) -> bool {
    ed.ext.get::<State>().is_some_and(|s| s.current.is_some())
}

/// A replacement draft can have the same completion bounds as its predecessor.
pub fn dismiss(cx: &mut Cx<'_>, buffer: BufferId) {
    if state(cx.editor())
        .current
        .as_ref()
        .is_some_and(|c| c.buffer == buffer)
    {
        close(cx);
    }
}

/// Replace a provider's complete list in an open popup, following the selected key across reordering.
pub fn replace_candidates(cx: &mut Cx<'_>, buffer: BufferId, provider: &str, rows: CandidateBatch) {
    let Some(c) = state(cx.editor()).current.as_mut().filter(|c| c.buffer == buffer) else {
        return;
    };
    let Some(i) = c.parts.iter().position(|part| part.provider.name() == provider) else {
        return;
    };
    if c.parts[i].frozen {
        return;
    }
    let selected = c.chosen.filter(|s| s.part == i).and_then(|choice| {
        let key = current_candidate(c)?.key.clone()?;
        Some((choice, key))
    });
    if let Some((_, key)) = &selected
        && !rows.0.iter().any(|row| row.key.as_ref() == Some(key))
    {
        c.parts[i].frozen = true;
        return;
    }
    let part = &mut c.parts[i];
    part.restart(&c.cancel);
    part.clear();
    rows.append_to(&mut part.candidates, &mut part.keys);
    part.ended = true;
    if c.shown.as_ref().is_some_and(|s| s.part == i) {
        c.chosen = selected.and_then(|(choice, key)| choice.by_key(part, &key));
    }
    refresh(cx);
}

pub(crate) fn open(
    cx: &mut Cx<'_>,
    frame: FrameId,
    view: ViewId,
    parts: Vec<(Rc<dyn CompletionProvider>, CompletionRequest)>,
    cancel: CancelToken,
    start: Start,
) -> Result<Option<oneshot::Receiver<()>>, CmdError> {
    close(cx);
    let quit = cx.services().interrupt.quit.get();
    let hold_until = cx.services().clock.now() + HOLD;
    let ed = cx.editor();
    let buffer = ed
        .views
        .get(view)
        .map(|v| v.buffer)
        .ok_or_else(|| CmdError::user("No window"))?;
    let b = ed
        .buffers
        .get(buffer)
        .ok_or_else(|| CmdError::user("No buffer"))?;
    let (text, version) = (b.text().clone(), b.version());
    let s = state(ed);
    s.next += 1;
    let id = s.next;

    let mut from = text.len();
    let mut prepared = Vec::with_capacity(parts.len());
    for (provider, req) in parts {
        let anchor = provider.anchor(ed, buffer, req.pos).unwrap_or(req.prefix.start);
        from = from.min(anchor);
        let anchors = ed
            .buffers
            .get_mut(buffer)
            .ok_or(CmdError::Cancelled)?
            .derived()
            .anchors;
        prepared.push(Part {
            asked: text.slice(req.prefix.clone()).to_cow().into_owned(),
            anchor: anchors.hold(anchor, Gravity::Left),
            field: anchors.hold(req.prefix.start, Gravity::Left),
            context: String::new(),
            provider,
            req,
            candidates: Vec::new(),
            keys: Default::default(),
            revision: 0,
            filtered: None,
            keep_on_replace: None,
            frozen: false,
            ended: false,
            epoch: 0,
            retired: Rc::new(Cell::new(false)),
        });
    }

    // Snippets can include path candidates, so a directory change must invalidate both lists.
    for part in &mut prepared {
        part.context = text.slice(from..part.req.prefix.start).to_cow().into_owned();
    }

    let parts = prepared;
    let count = parts.len();
    let rows = global(ed, POPUP_MAX_ROWS).max(1);
    let typing = start != Start::Ghost && global(ed, POPUP_REVEAL) == Reveal::Typing;
    let hidden = typing
        .then(|| parts.first().map(|part| Waiting::Since(part.asked.clone())))
        .flatten();
    let wait = start == Start::Insert || (start == Start::Popup && kbd_macro::executing(ed));
    let (settled, ready) = if wait {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let completion = Completion {
        id,
        view,
        buffer,
        frame,
        state: ned_core::modal::current(ed, buffer),
        version,
        seen: point(ed, view, buffer).unwrap_or_default(),
        parts,
        shown: None,
        selected: None,
        chosen: None,
        first: 0,
        separator: None,
        start,
        settled,
        popup: None,
        ghost: None,
        doc: None,
        doc_show: doc_show(ed),
        echoed: None,
        rows,
        hidden,
        quit,
        transient: None,
        subscription: Some(subscribe(ed)),
        cancel,
        hold_until,
    };
    state(ed).current = Some(completion);
    for part in 0..count {
        ask(cx, part);
    }
    // A completion that inserts first waits for every provider anyway.
    if count > 1 && start != Start::Insert {
        release_hold(cx, id, hold_until);
    }
    refresh(cx);
    Ok(ready)
}

pub(crate) fn shows_popup(ed: &Editor) -> bool {
    ed.ext
        .get::<State>()
        .and_then(|s| s.current.as_ref())
        .is_some_and(|c| c.start != Start::Ghost)
}

fn ghost_shows(ed: &Editor) -> bool {
    ed.ext
        .get::<State>()
        .and_then(|s| s.current.as_ref())
        .is_some_and(|c| c.ghost.is_some())
}

fn ret_accepts(ed: &Editor) -> bool {
    let Some(c) = ed.ext.get::<State>().and_then(|s| s.current.as_ref()) else {
        return false;
    };
    match (scheme(ed), c.start) {
        (_, Start::Ghost) | (Scheme::Only, _) => false,
        (Scheme::Enter, Start::Popup | Start::Insert) if c.shown.is_none() => true,
        _ => c.selected.is_some(),
    }
}

pub(crate) fn abandon(cx: &mut Cx<'_>) {
    if state(cx.editor())
        .current
        .as_ref()
        .is_some_and(|c| c.settled.is_some())
    {
        close(cx);
    }
}

/// Retire an automatic request before its first rows can appear during a macro.
pub(super) fn cancel_pending_auto(cx: &mut Cx<'_>) {
    if cx
        .editor()
        .ext
        .get::<State>()
        .and_then(|s| s.current.as_ref())
        .is_some_and(|c| c.start == Start::Auto && c.popup.is_none())
    {
        close(cx);
    }
}

fn ask(cx: &mut Cx<'_>, part: usize) {
    let Some(c) = state(cx.editor()).current.as_ref() else {
        return;
    };
    let (id, provider) = (c.id, Rc::clone(&c.parts[part].provider));
    let (req, epoch) = (c.parts[part].req.clone(), c.parts[part].epoch);
    let retired = Rc::clone(&c.parts[part].retired);
    let core = cx.services().core.clone();
    let (sink, inner) = BatchApply::new(&core, "complete.inbuffer", BatchLimits::ITEMS, hand_over);
    cx.attach_stream(PartStream {
        inner,
        completion: id,
        part,
        epoch,
        retired,
        saw_end: false,
    });
    if let Err(err) = provider.complete(cx, req, sink.clone()) {
        sink.close();
        cx.editor().report_error(provider.name(), &err);
    }
}

struct PartStream {
    inner: BatchApply<CandidateBatch>,
    completion: u64,
    part: usize,
    epoch: u64,
    retired: Rc<Cell<bool>>,
    saw_end: bool,
}

impl PartStream {
    fn current<'a>(&self, ed: &'a mut Editor) -> Option<&'a mut Completion> {
        let c = ed.ext.get_mut::<State>()?.current.as_mut()?;
        (c.id == self.completion && c.parts.get(self.part)?.epoch == self.epoch).then_some(c)
    }
}

impl StreamStep for PartStream {
    fn id(&self) -> u64 {
        self.inner.id()
    }

    fn origin(&self) -> &'static str {
        "complete.inbuffer"
    }

    fn step(&mut self, cx: &mut Cx<'_>) -> Progress {
        let progress = self.inner.step(cx);
        let batch = take_handed(cx);
        let finished = self.inner.is_finished();
        self.saw_end = finished;
        let Some(c) = self.current(cx.editor()) else {
            return Progress::Done;
        };
        let part = &mut c.parts[self.part];
        if (batch.is_some() || finished) && part.keep_on_replace.is_some() {
            let selected = c
                .chosen
                .filter(|s| s.part == self.part && s.epoch == self.epoch)
                .and_then(|s| part.candidates.get(s.item)?.key.clone());
            part.replace(batch.unwrap_or_default());
            if let Some(key) = selected {
                c.chosen = c.chosen.and_then(|s| s.by_key(part, &key));
            }
        } else if let Some(batch) = batch {
            batch.append_to(&mut part.candidates, &mut part.keys);
            part.revision += 1;
        }
        part.ended |= finished;
        // Input may already have grown while an incomplete response was in flight.
        if part.req.incomplete() && part.req.prefix.len() != part.asked.len() {
            let (view, buffer) = (part.req.view, part.req.buffer);
            if let Some(stale) = follow(cx.editor(), view, buffer) {
                for index in stale {
                    ask(cx, index);
                }
            }
        }
        refresh(cx);
        progress
    }

    fn is_idle(&self) -> bool {
        self.is_finished()
    }

    /// The loop never steps a finished stream again. If the provider closes between steps,
    /// the next step must still report the end to the part or a prompt can wait forever.
    fn is_finished(&self) -> bool {
        self.retired.get() || self.saw_end
    }
}

fn subscribe(ed: &mut Editor) -> SubId {
    let unit = match state(ed).unit {
        Some(unit) => unit,
        None => {
            let unit = ed.units.open("in-buffer completion");
            state(ed).unit = Some(unit);
            unit
        }
    };
    ed.subscribe(Subscription {
        id: SubId::default(),
        kind: EventKind::CommandPost,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(after_command)),
        owner: unit,
    })
}

/// Put the original heads back before planning the completion. The edit
/// merges heads it actually covers. Unrelated words keep all their cursors.
fn restore_shared(ed: &mut Editor) {
    let Some((buffer, generation, shared)) = ed.ext.get_mut::<State>().and_then(|state| {
        let c = state.current.as_mut()?;
        let s = c.separator.as_mut()?;
        (!s.shared.is_empty()).then(|| (c.buffer, s.generation, std::mem::take(&mut s.shared)))
    }) else {
        return;
    };

    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let shared: Vec<_> = shared
        .into_iter()
        .filter_map(|(owner, saved)| Some((b.anchors().pos(owner)?, b.anchors().pos(saved.id())?)))
        .collect();

    // Switching buffers can park this set on the buffer or move it to
    // another view. Never add the saved heads to an unrelated split.
    let visible = ed
        .views
        .iter_mut()
        .filter(|(_, v)| v.buffer == buffer)
        .map(|(_, v)| &mut v.sels);
    let Some(sels) = visible
        .chain(&mut b.last_sels)
        .find(|s| s.generation() == generation)
    else {
        return;
    };

    let heads = sels.as_slice();
    let mut restored = heads.to_vec();
    for (end, at) in shared {
        // A removed or moved filter cursor no longer owns the other heads.
        if heads.binary_search_by_key(&end, |s| s.head).is_ok()
            && heads.binary_search_by_key(&at, |s| s.head).is_err()
        {
            restored.push(Selection::at(at));
        }
    }
    if restored.len() != heads.len() {
        sels.assign(&restored, sels.primary_index(), sels.region, sels.rect);
    }
}

fn close(cx: &mut Cx<'_>) {
    restore_shared(cx.editor());
    let Some(c) = state(cx.editor()).current.take() else {
        return;
    };
    c.cancel.cancel();
    for part in &c.parts {
        part.retired.set(true);
    }
    if let Some(sub) = c.subscription {
        cx.editor().reg.subscriptions.remove(sub);
    }
    if let Some(popup) = c.popup {
        popup.close(cx);
    }
    if let Some((ghost, keys)) = c.ghost {
        ghost.clear(cx.editor());
        pop_transient(cx, keys);
    }
    if let Some((doc, _)) = c.doc {
        doc.close(cx.editor());
    }
    if let Some(transient) = c.transient {
        pop_transient(cx, transient);
    }
}

fn point(ed: &Editor, view: ViewId, buffer: BufferId) -> Option<Pos> {
    ed.views
        .get(view)
        .filter(|v| v.buffer == buffer)
        .map(|v| v.sels.primary().head)
}

fn after_command(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    catch_up(cx);
    Ok(Value::Nil)
}

/// Popup commands must see earlier edits in the same batch, before `command.post` runs.
pub(super) fn catch_up(cx: &mut Cx<'_>) {
    let quit = cx.services().interrupt.quit.get();
    let ed = cx.editor();
    let Some((view, buffer, frame, seen, opened, modal)) = ed
        .ext
        .get::<State>()
        .and_then(|s| s.current.as_ref())
        .map(|c| (c.view, c.buffer, c.frame, (c.version, c.seen), c.quit, c.state))
    else {
        return;
    };
    ed.flush(buffer);
    // A command prompt borrows focus while it reads an action for this completion.
    let still_here = ed.focused_view(frame).is_some_and(|id| {
        id == view
            || ed
                .views
                .get(id)
                .and_then(|v| ed.buffers.get(v.buffer))
                .and_then(|b| b.ext.get::<CommandContext>())
                .is_some_and(|here| here.view == view)
    });
    if quit != opened || !still_here || ned_core::modal::current(ed, buffer) != modal {
        close(cx);
        return;
    }
    let now = ed
        .buffers
        .get(buffer)
        .map(ned_core::buffer::Buffer::version)
        .zip(point(ed, view, buffer));
    if now == Some(seen) {
        return;
    }
    match follow(ed, view, buffer) {
        Some(stale) => {
            for part in stale {
                ask(cx, part);
            }
            refresh(cx);
        }
        None => close(cx),
    }
}

/// Returns the indices of parts to ask again, or `None` when completion ends.
fn follow(ed: &mut Editor, view: ViewId, buffer: BufferId) -> Option<Vec<usize>> {
    ed.flush(buffer);
    let point = point(ed, view, buffer)?;
    let b = ed.buffers.get(buffer)?;
    let (version, text) = (b.version(), b.text().clone());
    let c = ed.ext.get::<State>()?.current.as_ref()?;

    let mut separator = None;
    if let Some(s) = &c.separator {
        let field = &s.fields[s.primary];
        // Moving past the text we inserted must not absorb the next argument.
        if b.anchors().pos(field.end.id())? != point {
            return None;
        }
        let at = b.anchors().pos(field.start.id())?;
        if at < point && text.get_slice(at..at + 1)?.to_cow() == " " {
            separator = Some(at);
        }
    }

    // Filters extend the query, not the provider's field. An intervening
    // edit can still move the word away from its original start.
    let at = separator.unwrap_or(point);
    let mut placed = Vec::with_capacity(c.parts.len());
    for part in &c.parts {
        let anchor = b.anchors().pos(part.anchor.id())?;
        let start = b.anchors().pos(part.field.id())?;
        let goes_on = at >= anchor && part.provider.anchor(ed, buffer, at) == Some(anchor);
        let field = if !goes_on {
            None
        } else {
            part.provider
                .bounds(ed, buffer, at)
                .map(|bounds| bounds.start)
                .filter(|&field| field >= anchor)
        };
        placed.push((anchor, start, field));
    }
    let from = placed
        .iter()
        .filter_map(|&(anchor, _, field)| field.map(|_| anchor))
        .min()?;

    if separator.is_none() && c.separator.is_some() {
        restore_shared(ed);
    }
    let config = crate::input::pattern_config(ed);
    let c = ed.ext.get_mut::<State>()?.current.as_mut()?;
    c.version = version;
    c.seen = point;
    if separator.is_none() {
        c.separator = None;
    }

    let mut stale = Vec::new();
    for (i, (part, placed)) in c.parts.iter_mut().zip(placed).enumerate() {
        part.req.version = version;
        part.req.pos = point;
        let (_, start, field) = placed;
        let Some(field) = field else {
            part.req.prefix = start..point.max(start);
            part.req.cancel.cancel();
            part.retired.set(true);
            part.retired = Rc::new(Cell::new(false));
            part.clear();
            part.ended = true;
            part.epoch += 1;
            continue;
        };

        if field != start {
            ed.buffers
                .get_mut(buffer)?
                .derived()
                .anchors
                .set(part.field.id(), field);
        }
        part.req.prefix = field..point.max(field);
        part.req.filter_len = separator.map_or(0, |at| point.saturating_sub(at.max(field)));
        let typed = text.slice(part.req.prefix.clone()).to_cow();
        let incomplete = part.req.incomplete();

        // Only the first word narrows the lookup. Later filters act on the rows.
        let input = if separator.is_some() && incomplete && !part.keys.is_empty() {
            super::first_word(&typed)
        } else {
            typed.as_ref()
        };
        let context = text.slice(from..field).to_cow();
        let changed_field = field != start || context != part.context;
        let extends = input.starts_with(part.asked.as_str());
        let refine = incomplete && input != part.asked;
        if part.req.cancel.is_cancelled() || changed_field || !extends || refine {
            // Only a fresh listing of the same field can reuse the old rows while it waits.
            if changed_field {
                part.context = context.into_owned();
                part.clear();
                if c.chosen.is_some_and(|s| s.part == i) {
                    c.chosen = None;
                }
            }
            part.keep_on_replace = (!part.candidates.is_empty()).then(|| {
                if refine && extends && !part.keys.is_empty() {
                    part.filter(input, &Pattern::compile(input, &config))
                } else {
                    Vec::new()
                }
            });
            // An incomplete reply can arrive after the user already navigated
            // the rows for this input. Their slots stay valid until the swap.
            let selected = c
                .chosen
                .as_mut()
                .filter(|s| s.part == i && s.epoch == part.epoch && part.candidates[s.item].key.is_some());
            part.restart(&c.cancel);
            if let Some(chosen) = selected {
                chosen.epoch = part.epoch;
            }
            part.asked = input.to_owned();
            part.ended = false;
            stale.push(i);
        }
    }
    Some(stale)
}

fn refresh(cx: &mut Cx<'_>) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let config = crate::input::pattern_config(ed);
    let Some(mut c) = state(ed).current.take() else {
        return;
    };
    ed.flush(c.buffer);
    let Some(text) = point(ed, c.view, c.buffer)
        .and_then(|_| ed.buffers.get(c.buffer))
        .map(|b| b.text().clone())
    else {
        state(ed).current = Some(c);
        close(cx);
        return;
    };
    // Batches and the hold timer can arrive before command.post maps the request.
    if ed.buffers.get(c.buffer).is_none_or(|b| b.version() != c.version)
        || point(ed, c.view, c.buffer) != Some(c.seen)
    {
        state(ed).current = Some(c);
        catch_up(cx);
        return;
    }
    let previous = c.shown.take();
    let reader: &Editor = ed;
    let holding = now < c.hold_until;
    let chosen = c.chosen.filter(|s| c.parts[s.part].epoch == s.epoch);
    let order = chosen.map(|s| s.part).into_iter().chain(0..c.parts.len());
    let mut silent = matches!(c.start, Start::Auto | Start::Ghost);
    for (attempt, i) in order.enumerate() {
        let part = &mut c.parts[i];
        let typed = text.slice(part.req.prefix.clone()).to_cow();
        let input = part.provider.unquote(reader, &part.req, &typed).into_owned();
        let pattern = Pattern::compile(&input, &config);
        let mut matched = part.filter(&input, &pattern);
        if let Some(keep) = part.provider.candidate_filter(reader, &part.req) {
            let before = matched.len();
            matched.retain(|&i| keep(&part.candidates[i as usize]));
            silent |= matched.len() != before && previous.is_some();
        }
        if attempt == 0
            && let Some(s) = chosen
            && (!matched.contains(&(s.item as u32)) || previous.as_ref().is_none_or(|s| s.input != input))
        {
            c.chosen = None;
            continue;
        }
        if !matched.is_empty() {
            let mut rows = popup_order(&input, &part.candidates, matched);
            if c.start == Start::Ghost {
                // A word already complete around point has no suggestion to show.
                // Exclude it before navigation and inline_unique count the rows.
                let longest = rows
                    .iter()
                    .map(|&i| part.candidates[i].text.len())
                    .max()
                    .unwrap_or(0);
                let Some(after) = super::insert::following(&text, c.seen, longest) else {
                    continue;
                };
                rows.retain(|&i| ghost_suffix(part, &part.candidates[i], &input, &after).is_some());
            }
            if rows.is_empty() {
                if holding && !part.ended {
                    break;
                }
                continue;
            }
            c.shown = Some(Shown {
                part: i,
                rows,
                input,
                pattern,
            });
            break;
        }
        if holding && !part.ended {
            break;
        }
    }
    let preselect = match c.start {
        Start::Auto => {
            scheme(ed) != Scheme::Go
                && c.shown.as_ref().is_some_and(|shown| {
                    let part = &c.parts[shown.part];
                    part.provider.takes_return()
                        && !shown
                            .rows
                            .iter()
                            .any(|&i| *part.candidates[i].text == *shown.input)
                })
        }
        Start::Ghost => true,
        Start::Insert | Start::Popup => scheme(ed) != Scheme::Go,
    };
    match (&c.shown, &previous) {
        (Some(now), Some(before)) if now.part == before.part && now.input == before.input => {
            c.selected = c
                .chosen
                .and_then(|s| s.row(now, c.parts[now.part].epoch))
                .or_else(|| (c.selected.is_some() && preselect).then_some(0));
        }
        (Some(_), _) => {
            c.chosen = None;
            c.selected = preselect.then_some(0);
            // Return accepts an automatic command too. Keep its key until the input changes.
            if preselect && c.start == Start::Auto {
                remember_selection(&mut c, false);
            }
            c.first = 0;
        }
        (None, _) => c.selected = None,
    }
    let running = c.parts.iter().any(|p| !p.ended);
    if c.start == Start::Popup
        && c.shown
            .as_ref()
            .is_some_and(|s| c.parts[s.part].keep_on_replace.is_none())
        && let Some(ready) = c.settled.take()
    {
        let _ = ready.send(());
    }
    let only_typed = c.start == Start::Auto
        && c.shown.as_ref().is_some_and(|shown| {
            let part = &c.parts[shown.part];
            matches!(shown.rows.as_slice(), [i] if *part.candidates[*i].text == *shown.input)
        });
    let quits = (c.shown.is_none() && !running && c.separator.is_none()) || (only_typed && !running);
    let start = c.start;
    if let Some(waiting) = c.hidden.take() {
        let field = c.parts.first().map_or_else(String::new, |part| {
            text.slice(part.req.prefix.clone()).to_cow().into_owned()
        });
        if !matches!(waiting, Waiting::Since(before) if before != field) {
            c.hidden = Some(Waiting::Since(field));
        }
    }
    state(ed).current = Some(c);
    if quits {
        close(cx);
        if !silent {
            cx.editor().message("No match");
        }
        return;
    }
    match start {
        Start::Popup | Start::Auto | Start::Ghost => render(cx),
        Start::Insert if running => {}
        Start::Insert => insert_first(cx),
    }
}

fn release_hold(cx: &mut Cx<'_>, id: u64, until: Instant) {
    cx.spawn(TaskScope::Detached, "complete.hold", move |core| {
        Box::pin(async move {
            core.sleep_until(until).await;
            let _ = core.update(|cx| {
                if state(cx.editor()).current.as_ref().is_some_and(|c| c.id == id) {
                    refresh(cx);
                }
            });
        })
    });
}

fn insert_first(cx: &mut Cx<'_>) {
    let Some(c) = state(cx.editor()).current.as_mut() else {
        return;
    };
    c.start = Start::Popup;
    let (view, settled) = (c.view, c.settled.take());
    let sole = c
        .shown
        .as_ref()
        .and_then(|shown| match prefixed(&c.parts[shown.part], shown).as_slice() {
            [(row, _)] => Some(*row),
            [] => (shown.rows.len() == 1).then_some(0),
            _ => None,
        });
    let done = match sole {
        Some(row) => {
            c.selected = Some(row);
            match accept(cx, view) {
                Ok(Acceptance::Waits(rest)) => {
                    insert_later(cx, rest, settled);
                    return;
                }
                accepted => accepted.map(drop),
            }
        }
        None => {
            insert_common(cx, view).map(|inserted| {
                if inserted {
                    // Inserting the common prefix does not count as typing.
                    if let Some(c) = state(cx.editor()).current.as_mut().filter(|c| c.hidden.is_some()) {
                        c.hidden = Some(Waiting::Rearm);
                    }
                    catch_up(cx);
                } else {
                    render(cx);
                }
            })
        }
    };
    if let Err(err) = done {
        close(cx);
        cx.editor().report_error("complete.at_point", &err);
    }
    if let Some(settled) = settled {
        let _ = settled.send(());
    }
}

fn insert_later(
    cx: &mut Cx<'_>,
    rest: LocalBoxFuture<'static, CmdResult>,
    settled: Option<oneshot::Sender<()>>,
) {
    cx.spawn(TaskScope::QuitScoped, "complete.insert", move |core| {
        Box::pin(async move {
            if let Err(err) = rest.await {
                let _ = core.update(|cx| cx.editor().report_error("complete.at_point", &err));
            }
            if let Some(settled) = settled {
                let _ = settled.send(());
            }
        })
    });
}

fn folds(shown: &Shown) -> bool {
    shown.pattern.query().case() == Case::Fold
}

fn prefixed<'a>(part: &'a Part, shown: &Shown) -> Vec<(usize, &'a Candidate)> {
    let fold = folds(shown);
    shown
        .rows
        .iter()
        .enumerate()
        .map(|(row, &i)| (row, &part.candidates[i]))
        .filter(|(_, candidate)| starts_with(&candidate.text, &shown.input, fold))
        .collect()
}

fn same_char(a: char, b: char, fold: bool) -> bool {
    a == b || (fold && a.to_lowercase().eq(b.to_lowercase()))
}

fn starts_with(text: &str, prefix: &str, fold: bool) -> bool {
    let mut chars = text.chars();
    prefix
        .chars()
        .all(|p| chars.next().is_some_and(|t| same_char(t, p, fold)))
}

/// Preserve provider order within each rank.
fn popup_order(input: &str, candidates: &[Candidate], matched: Vec<u32>) -> Vec<usize> {
    let first_word = super::first_word(input);
    let mut ranked: Vec<(u8, usize)> = matched
        .into_iter()
        .map(|id| {
            let i = id as usize;
            let text = &*candidates[i].text;
            let rank = if text == input {
                0
            } else if text.starts_with(first_word) {
                1
            } else {
                2
            };
            (rank, i)
        })
        .collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, i)| i).collect()
}

fn render(cx: &mut Cx<'_>) {
    let Some(mut c) = state(cx.editor()).current.take() else {
        return;
    };
    if c.start == Start::Ghost {
        render_ghost(cx, &mut c);
        state(cx.editor()).current = Some(c);
        return;
    }
    if c.hidden.is_some() {
        state(cx.editor()).current = Some(c);
        return;
    }
    let total = c.shown.as_ref().map_or(0, |s| s.rows.len());
    if let Some(selected) = c.selected {
        c.first = scrolled(c.first, selected, total, c.rows);
    } else {
        c.first = c.first.min(total.saturating_sub(c.rows));
    }
    if c.shown.is_none() && c.separator.is_none() {
        show_doc(cx, &mut c, None);
        if let Some(popup) = c.popup.take() {
            popup.close(cx);
        }
        state(cx.editor()).current = Some(c);
        return;
    }
    // Until the first rows, normal dispatch handles keys and catch_up observes quit.
    // Keep the map across directory changes so Return cannot submit an unfinished path.
    if c.transient.is_none() {
        c.transient = completion_keys(cx, c.view, POPUP_MAP, is_open);
    }
    let start = c
        .shown
        .as_ref()
        .and_then(|shown| c.parts.get(shown.part))
        .or_else(|| c.parts.first())
        .and_then(|part| cx.editor().buffers.get(c.buffer)?.anchors().pos(part.anchor.id()));
    let cols = start.map_or(0, |start| columns_to_point(cx.editor(), c.view, c.buffer, start));
    let look = row_look(cx.editor());
    let popup = c
        .popup
        .get_or_insert_with(|| Menu::open(cx, c.frame, c.view, c.rows, look));
    let none = [Candidate::new(Arc::from("No match"))];
    let (visible, first, total, selected, pattern) = match &c.shown {
        Some(shown) => {
            let part = &c.parts[shown.part];
            let visible: Vec<Row<'_>> = shown.rows[c.first..total.min(c.first + c.rows)]
                .iter()
                .map(|&i| {
                    let candidate = &part.candidates[i];
                    let info = part.provider.info(candidate);
                    Row { candidate, info }
                })
                .collect();
            (visible, c.first, total, c.selected, Some(&shown.pattern))
        }
        None => {
            let visible = vec![Row {
                candidate: &none[0],
                info: None,
            }];
            (visible, 0, 1, None, None)
        }
    };
    popup.align(cx, cols, &visible);
    popup.show(
        cx,
        &Rows {
            rows: &visible,
            first,
            total,
            selected,
            pattern,
        },
    );
    let current = current_candidate(&c).cloned();
    echo_signature(cx, &mut c, current.as_ref());
    if c.doc_show != DocShow::Off {
        let doc = current
            .as_ref()
            .and_then(|candidate| documentation(cx, &c, candidate));
        show_doc(cx, &mut c, doc);
    }
    state(cx.editor()).current = Some(c);
}

fn current_candidate(c: &Completion) -> Option<&Candidate> {
    let shown = c.shown.as_ref()?;
    let i = *shown.rows.get(c.selected?)?;
    c.parts[shown.part].candidates.get(i)
}

/// Compare the full signature because overloads share a name.
fn echo_signature(cx: &mut Cx<'_>, c: &mut Completion, candidate: Option<&Candidate>) {
    let Some(candidate) =
        candidate.filter(|_| c.start != Start::Auto || c.chosen.is_some_and(|s| s.navigated))
    else {
        c.echoed = None;
        return;
    };
    let info = c
        .shown
        .as_ref()
        .and_then(|shown| c.parts[shown.part].provider.info(candidate));
    let (signature, detail) = match &info {
        Some(info) => (info.signature.as_deref(), info.detail.as_deref()),
        None => (None, candidate.annotation.as_deref()),
    };
    let detail = detail.map(str::trim).filter(|d| !d.is_empty());
    let mut line = format!("{}{}", candidate.text, signature.unwrap_or_default());
    if let Some(detail) = detail {
        line.push(' ');
        line.push_str(detail);
    }
    if c.echoed.as_ref() == Some(&line) {
        return;
    }
    let shows = signature.is_some() || detail.is_some();
    c.echoed = Some(line.clone());
    if shows {
        echo(cx.editor(), line);
    }
}

fn echo(ed: &mut Editor, text: String) {
    if let Some(frame) = ed.focused_frame() {
        ned_core::prompt::echo::flash(ed, frame, &text);
    }
}

fn documentation(cx: &mut Cx<'_>, c: &Completion, candidate: &Candidate) -> Option<String> {
    let shown = c.shown.as_ref()?;
    let provider = &c.parts[shown.part].provider;
    let asked = c.doc_show == DocShow::Asked;
    provider
        .documentation(cx.editor(), candidate)
        .or_else(|| {
            asked
                .then(|| candidate.annotation.as_deref().map(str::to_owned))
                .flatten()
        })
        .filter(|doc| !doc.trim().is_empty())
}

/// Overloads share a name, so the text is the key.
fn show_doc(cx: &mut Cx<'_>, c: &mut Completion, text: Option<String>) {
    let Some(text) = text else {
        if let Some((doc, _)) = c.doc.take() {
            doc.close(cx.editor());
        }
        return;
    };
    if c.doc.as_ref().is_some_and(|(_, shown)| *shown == text) {
        return;
    }
    let (canvas, width) = doc_card(cx, c, &text);
    let size = (
        u16::try_from(width).unwrap_or(u16::MAX),
        u16::try_from(canvas.line_count().max(1)).unwrap_or(1),
    );
    let surface = match c.doc.take() {
        Some((surface, _)) => {
            surface.resize(cx.editor(), size);
            Some(surface)
        }
        None => {
            let origin = c.popup.as_ref().and_then(Menu::view);
            origin.and_then(|origin| style::doc_surface(cx.editor(), c.frame, origin, size))
        }
    };
    if let Some(mut surface) = surface {
        surface.paint(cx, canvas);
        c.doc = Some((surface, text));
    }
}

fn doc_card(cx: &mut Cx<'_>, c: &Completion, text: &str) -> (Canvas, usize) {
    let (min, max) = style::width_cells(cx, c.frame, style::DOC_WIDTH_PX);
    let frame_cols = usize::try_from(frame_cells(cx, c.frame).0).unwrap_or(usize::MAX);
    let width = doc::natural_width(text)
        .clamp(min, max)
        .min(frame_cols.saturating_sub(4).max(1));
    let ed = cx.editor();
    let faces = DocFaces {
        code: ed.reg.faces.id(DOC_CODE_FACE),
        bold: ed.reg.faces.id("bold"),
        italic: ed.reg.faces.id("italic"),
        link: ed.reg.faces.id("link"),
        rule: ed.reg.faces.id(menu::DIM_FACE),
    };
    let buffer = c.buffer;
    let mut highlight = |lang: &str, code: &str| {
        let ed = cx.editor();
        let snippets = if lang.is_empty() {
            SnippetFaces::of_buffer(ed, buffer)
        } else {
            SnippetFaces::named(ed, lang)
        };
        snippets.map_or_else(Vec::new, |s| s.highlight(code, 0..code.len()))
    };
    let canvas = doc::layout(text, width, style::POPUP_ROWS, &faces, &mut highlight);
    (canvas, width)
}

/// The offset from point and the missing text that can be shown inline.
fn ghost_suffix<'a>(
    part: &Part,
    candidate: &'a Candidate,
    input: &str,
    after: &str,
) -> Option<(usize, &'a str)> {
    let rest = candidate.text.strip_prefix(input)?;
    let delegate = part.provider.prefix_delegate(candidate);
    let provider = delegate.as_ref().unwrap_or(&part.provider);
    let used = provider.suffix(input, after, &candidate.text, false)?;
    let gap = super::insert::gap(rest, after.get(..used)?)?;
    let offset = gap.start;

    // Omit server label details such as the arguments in `push_back(const T&)`.
    let missing = &rest[gap];
    let end = missing.find([' ', '(', '<']).unwrap_or(missing.len());
    (end > 0).then_some((offset, &missing[..end]))
}

fn render_ghost(cx: &mut Cx<'_>, c: &mut Completion) {
    let ed = cx.editor();
    let (min, sole_only) = trigger::inline_rules(ed, c.buffer, c.view);
    let suggestion = c.shown.as_ref().and_then(|shown| {
        let rows = &shown.rows;
        let long_enough = shown.input.chars().count() >= min;
        if !long_enough || rows.is_empty() || (sole_only && rows.len() != 1) {
            return None;
        }

        let row = c.selected.unwrap_or(0).min(rows.len() - 1);
        let part = &c.parts[shown.part];
        let candidate = &part.candidates[rows[row]];
        let at = point(ed, c.view, c.buffer)?;
        let after = super::insert::following(ed.buffers.get(c.buffer)?.text(), at, candidate.text.len())?;
        let (offset, missing) = ghost_suffix(part, candidate, &shown.input, &after)?;
        Some((at + offset, missing.to_owned(), rows.len() == 1))
    });

    match (suggestion, c.ghost.take()) {
        (Some((at, suffix, sole)), Some((mut ghost, keys))) => {
            ghost.update_in(cx.editor(), at, &suffix, ghost_face(sole));
            c.ghost = Some((ghost, keys));
        }
        (Some((at, suffix, sole)), None) => {
            let face = ghost_face(sole);
            if let Some(ghost) = Ghost::show_in(cx, c.view, at, &suffix, face) {
                c.ghost = completion_keys(cx, c.view, INLINE_MAP, ghost_shows).map(|keys| (ghost, keys));
            }
        }
        (None, Some((ghost, keys))) => {
            ghost.clear(cx.editor());
            pop_transient(cx, keys);
        }
        (None, None) => {}
    }
}

fn ghost_face(sole: bool) -> &'static str {
    if sole { GHOST_UNIQUE_FACE } else { GHOST_FACE }
}

fn completion_keys(
    cx: &mut Cx<'_>,
    view: ViewId,
    map: &str,
    keep: fn(&Editor) -> bool,
) -> Option<TransientId> {
    let keymap = cx.editor().reg.keymaps.id(map)?;
    Some(push_transient_for(
        cx,
        Transient {
            keymap,
            keep: Keep::Pred(Rc::new(keep)),
            timeout: None,
            on_exit: None,
            echo: None,
        },
        view,
    ))
}

fn columns_to_point(ed: &Editor, view: ViewId, b: BufferId, start: Pos) -> u16 {
    let (Some(buffer), Some(v)) = (ed.buffers.get(b), ed.views.get(view)) else {
        return 0;
    };
    let text = buffer.text();
    let point = v.sels.primary().head.min(text.len());
    let start = start.min(point);
    let unit = ColumnUnit::Display {
        tab: opt(ed, TAB_WIDTH, b, view),
    };
    let ((line, from), (point_line, to)) = (text.to_line_col(start, unit), text.to_line_col(point, unit));
    if line != point_line {
        return 0;
    }
    u16::try_from(to.saturating_sub(from)).unwrap_or(u16::MAX)
}

fn scrolled(first: usize, selected: usize, total: usize, count: usize) -> usize {
    let last_first = total.saturating_sub(count);
    let margin = SCROLL_MARGIN.min(count / 2);
    let first = if selected < first + margin {
        selected.saturating_sub(margin)
    } else if selected + margin >= first + count {
        (selected + margin + 1).saturating_sub(count)
    } else {
        first
    };
    first.min(last_first)
}

fn remember_selection(c: &mut Completion, navigated: bool) {
    c.chosen = c.shown.as_ref().and_then(|shown| {
        let part = &c.parts[shown.part];
        let item = *shown.rows.get(c.selected?)?;
        if part.keep_on_replace.is_some() && part.candidates[item].key.is_none() {
            return None;
        }
        Some(Chosen {
            part: shown.part,
            epoch: part.epoch,
            item,
            navigated,
        })
    });
}

struct Nav;

impl Navigable for Nav {
    fn navigate(&self, cx: &mut Cx<'_>, view: ViewId, step: Step) -> bool {
        catch_up(cx);
        let Some(c) = state(cx.editor()).current.as_mut().filter(|c| c.view == view) else {
            return false;
        };
        c.hidden = None;
        let len = c.shown.as_ref().map_or(0, |s| s.rows.len());
        if len > 0 {
            c.selected = act::target(step, c.selected, len, c.rows, true);
            remember_selection(c, true);
        }
        render(cx);
        true
    }
}

fn cycle(cx: &mut Cx<'_>, view: ViewId) {
    catch_up(cx);
    let Some(c) = state(cx.editor()).current.as_mut().filter(|c| c.view == view) else {
        return;
    };
    let len = c.shown.as_ref().map_or(0, |s| s.rows.len());
    c.selected = match c.selected {
        None if len > 0 => Some(0),
        Some(at) if at + 1 < len => Some(at + 1),
        _ => None,
    };
    remember_selection(c, true);
    render(cx);
}

/// Recognize Tab and its `keys.fallbacks` equivalent.
fn pressed_tab(inv: &Invocation) -> bool {
    use ned_display::{KeyCode, Mods};
    inv.keys.keys().last().is_some_and(|key| match key.code() {
        KeyCode::Char('\t') => true,
        KeyCode::Char('i') => key.mods() == Mods::CTRL,
        _ => false,
    })
}

/// Include the fallback for plain Return. Control-modified Return always accepts.
fn pressed_return(inv: &Invocation) -> bool {
    use ned_display::{KeyCode, Mods};
    inv.keys.keys().last().is_some_and(|key| match key.code() {
        KeyCode::Char('\r') => key.mods().is_empty(),
        KeyCode::Char('m') => key.mods() == Mods::CTRL,
        _ => false,
    })
}

fn accept(cx: &mut Cx<'_>, view: ViewId) -> Result<Acceptance, CmdError> {
    catch_up(cx);
    let ed = cx.editor();
    if !state(ed).current.as_ref().is_some_and(|c| c.view == view) {
        return Err(CmdError::user("No completion here"));
    }
    let chosen = state(ed)
        .current
        .as_ref()
        .filter(|c| c.view == view)
        .and_then(|c| {
            let shown = c.shown.as_ref()?;
            let part = &c.parts[shown.part];
            let i = *shown.rows.get(c.selected.unwrap_or(0))?;
            Some((
                Rc::clone(&part.provider),
                part.req.clone(),
                part.candidates[i].clone(),
            ))
        });
    let Some((provider, mut req, candidate)) = chosen else {
        close(cx);
        if kbd_macro::executing(cx.editor()) {
            return Err(CmdError::Cancelled);
        }
        return Ok(Acceptance::Done);
    };
    sync_request(ed, view, &mut req);
    close(cx);
    provider.accept(cx, &req, &candidate)
}

fn sync_request(ed: &mut Editor, view: ViewId, req: &mut CompletionRequest) {
    ed.flush(req.buffer);
    restore_shared(ed);
    if let Some(v) = ed.views.get(view).filter(|v| v.buffer == req.buffer) {
        let at = v.sels.primary().head;
        req.cursors = (v.sels.generation(), v.sels.writes());
        req.prefix.end = at.max(req.prefix.start);
        req.pos = at;
    }
    req.version = ed.buffers.get(req.buffer).map_or(req.version, |b| b.version());

    if req.filter_len > 0
        && let Some(separators) = ed
            .ext
            .get::<State>()
            .and_then(|s| s.current.as_ref())
            .and_then(|c| c.separator.as_ref())
        && let Some(b) = ed.buffers.get(req.buffer)
        && let Some(start) = req.pos.checked_sub(req.filter_len)
        && let Some(filter) = b.text().get_slice(start..req.pos)
    {
        // Clean only text between the original anchors. A moved cursor can
        // leave a filter behind or land on identical text somewhere else.
        let filter = filter.to_cow();
        let mut fields: Vec<_> = separators
            .fields
            .iter()
            .filter_map(|field| Some(b.anchors().pos(field.start.id())?..b.anchors().pos(field.end.id())?))
            .filter(|range| {
                (range.end <= start || range.start >= req.pos)
                    && range.len() == req.filter_len
                    && b.text()
                        .get_slice(range.clone())
                        .is_some_and(|s| s.to_cow() == filter)
            })
            .collect();

        // Heads in the same word can share one filter.
        fields.sort_unstable_by_key(|r| r.start);
        fields.dedup();
        req.filters = fields.into();
    }
}

enum Accepted {
    Taken(Acceptance),
    Through,
}

fn accept_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let accepted = core.update(|cx| {
            catch_up(cx);
            if pressed_tab(&inv) && scheme(cx.editor()) == Scheme::Go {
                cycle(cx, inv.view);
                return Ok(Accepted::Taken(Acceptance::Done));
            }
            if pressed_return(&inv) && !ret_accepts(cx.editor()) {
                close(cx);
                return Ok(Accepted::Through);
            }
            accept(cx, inv.view).map(Accepted::Taken)
        })??;
        match accepted {
            Accepted::Taken(accepted) => accepted.finish().await,
            Accepted::Through => {
                while let Some(command) = core.read(|r| key_below(r, &core, &inv))?? {
                    // Until its package is loaded, a lazy key does not say what it runs.
                    if !load_lazy(&core, &inv, command).await? {
                        return run_nested(&core, &inv, command, InvokeOrigin::Key, None).await;
                    }
                }
                Ok(())
            }
        }
    })
}

/// Resolve Return after closing the popup so key fallbacks and command remaps still apply.
fn key_below(r: &ReadCx<'_>, core: &AsyncCx, inv: &Invocation) -> Result<Option<CommandId>, CmdError> {
    // A hook can switch buffers before or while closing the popup. A nested
    // command would otherwise take its destination from the new buffer.
    if ned_core::view::buffer_of(r.editor(), inv.view)? != inv.buffer {
        return Err(ned_core::edit::prepared::changed());
    }
    let Some(key) = inv.keys.keys().last() else {
        return Ok(None);
    };

    let found = resolve::lookup(
        r,
        core,
        inv.view,
        std::slice::from_ref(key),
        LookupOpts::default(),
    );
    Ok(match found.outcome {
        Outcome::Command(command) if command != inv.command => Some(command),
        _ => None,
    })
}

fn ghost_choice(
    ed: &mut Editor,
    view: ViewId,
) -> Option<(Rc<dyn CompletionProvider>, CompletionRequest, Candidate)> {
    let c = state(ed)
        .current
        .as_ref()
        .filter(|c| c.view == view && c.ghost.is_some())?;
    let shown = c.shown.as_ref()?;
    let part = &c.parts[shown.part];
    let rows = &shown.rows;
    let item = *rows.get(c.selected.unwrap_or(0).min(rows.len().checked_sub(1)?))?;
    let candidate = part.candidates[item].clone();
    Some((Rc::clone(&part.provider), part.req.clone(), candidate))
}

fn inline_accept(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let accepted = core.update(|cx| {
            catch_up(cx);
            let ed = cx.editor();
            let Some((provider, mut req, candidate)) = ghost_choice(ed, inv.view) else {
                return Err(CmdError::user("No completion suggestion"));
            };
            sync_request(ed, inv.view, &mut req);
            close(cx);
            provider.accept(cx, &req, &candidate)
        })??;
        accepted.finish().await
    })
}

fn ghost_step(cx: &mut Cx<'_>, view: ViewId, forward: bool) -> CmdResult {
    catch_up(cx);
    let ed = cx.editor();
    let Some(c) = state(ed)
        .current
        .as_mut()
        .filter(|c| c.view == view && c.ghost.is_some())
    else {
        return Err(CmdError::user("No completion suggestion"));
    };
    let count = c.shown.as_ref().map_or(0, |shown| shown.rows.len());
    if count == 0 {
        return Ok(());
    }
    let at = c.selected.unwrap_or(0).min(count - 1);
    let next = if forward {
        (at + 1) % count
    } else {
        (at + count - 1) % count
    };
    c.selected = Some(next);
    remember_selection(c, true);
    render(cx);
    echo(
        cx.editor(),
        format!("Completion suggestion {} out of {count}", next + 1),
    );
    Ok(())
}

fn inline_next(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    ghost_step(cx, inv.view, true)
}

fn inline_previous(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    ghost_step(cx, inv.view, false)
}

fn doc_toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    catch_up(cx);
    let Some(mut c) = state(cx.editor()).current.take() else {
        return Err(CmdError::user("No completion here"));
    };
    match c.doc.take() {
        Some((doc, _)) => {
            doc.close(cx.editor());
            c.doc_show = DocShow::Off;
        }
        None => {
            c.doc_show = DocShow::Asked;
            let current = current_candidate(&c).cloned();
            let text = current.as_ref().and_then(|cand| documentation(cx, &c, cand));
            if text.is_some() && c.view == inv.view {
                show_doc(cx, &mut c, text);
            } else {
                cx.editor().message("No documentation");
            }
        }
    }
    state(cx.editor()).current = Some(c);
    Ok(())
}

fn expand(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    catch_up(cx);
    insert_common(cx, inv.view).map(drop)
}

/// Use the first candidate's casing and the provider's quoting rules.
fn insert_common(cx: &mut Cx<'_>, view: ViewId) -> Result<bool, CmdError> {
    let ed = cx.editor();
    let Some(c) = state(ed).current.as_ref().filter(|c| c.view == view) else {
        return Err(CmdError::user("No completion here"));
    };
    let Some(shown) = &c.shown else {
        return Ok(false);
    };
    let part = &c.parts[shown.part];
    let fold = folds(shown);
    let matches = prefixed(part, shown);
    let common = common_prefix(matches.iter().map(|(_, candidate)| &*candidate.text), fold);
    if common.chars().count() <= shown.input.chars().count() {
        return Ok(false);
    }

    let mut req = part.req.clone();
    req.whole_path = matches!(matches.as_slice(), [(_, candidate)] if candidate.path);
    let provider = matches
        .into_iter()
        .find_map(|(_, candidate)| part.provider.prefix_delegate(candidate))
        .unwrap_or_else(|| Rc::clone(&part.provider));
    ed.flush(req.buffer);
    req.prefix = current_range(ed, req.buffer, req.version, &req.prefix)
        .ok_or_else(|| CmdError::user("The text to complete is gone"))?;
    sync_request(ed, view, &mut req);
    provider.insert_common(cx, &req, &common)?;

    // A shell completion may need a choice to tell whether the rest of
    // the filename matches. Without an edit, catch_up won't show the list.
    let ed = cx.editor();
    ed.flush(req.buffer);
    Ok(point(ed, view, req.buffer) != Some(req.pos)
        || ed
            .buffers
            .get(req.buffer)
            .is_none_or(|b| b.version() != req.version))
}

fn common_prefix<'a>(mut texts: impl Iterator<Item = &'a str>, fold: bool) -> String {
    let Some(first) = texts.next() else {
        return String::new();
    };
    let mut len = first.len();
    for text in texts {
        len = first
            .char_indices()
            .zip(text.chars())
            .take_while(|((at, a), b)| *at < len && same_char(*a, *b, fold))
            .last()
            .map_or(0, |((at, a), _)| at + a.len_utf8());
    }
    first[..len].to_owned()
}

/// This space splits filter components without ending symbol completion.
fn insert_separator(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    // A moved head must not turn intervening text into part of the prefix.
    catch_up(cx);
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let view = ed
        .views
        .get(inv.view)
        .filter(|v| v.buffer == inv.buffer)
        .ok_or(CmdError::Cancelled)?;
    let primary = view.sels.primary_index();
    let mut heads: Vec<_> = view.sels.as_slice().iter().map(|s| s.head).collect();

    let c = ed
        .ext
        .get::<State>()
        .and_then(|s| s.current.as_ref())
        .filter(|c| c.view == inv.view)
        .ok_or_else(|| CmdError::user("No completion here"))?;
    let part = c
        .parts
        .get(c.shown.as_ref().map_or(0, |shown| shown.part))
        .ok_or(CmdError::Cancelled)?;
    let req = part.req.clone();

    if c.separator.is_none() {
        // Two filters in one word would split the query or suffix. Prefer
        // the primary head, then a head with the same prefix (a wider
        // server edit may require it), otherwise the first head.
        let text = ed.buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?.text();
        let prefix = text
            .get_slice(req.prefix.clone())
            .ok_or(CmdError::Cancelled)?
            .to_cow();
        let mut first = 0;
        for i in 1..heads.len() {
            let pos = heads[i];
            if let Some(field) = part.provider.filter_bounds(ed, inv.buffer, pos)
                && field.start <= heads[i - 1]
            {
                if i == primary
                    || (!(first..i).contains(&primary)
                        && field.len() == prefix.len()
                        && text.get_slice(field).is_some_and(|s| s.to_cow() == prefix))
                {
                    heads[first..i].fill(pos);
                } else {
                    heads[i] = heads[first];
                }
            } else {
                first = i;
            }
        }

        let b = ed.buffers.get_mut(inv.buffer).ok_or(CmdError::Cancelled)?;
        let mut shared = Vec::new();
        let separators = Separators {
            primary,
            generation: view.sels.generation(),
            fields: heads
                .iter()
                .zip(view.sels.as_slice())
                .map(|(&pos, cursor)| {
                    let anchors = &mut b.derived().anchors;
                    let field = anchors.hold(pos, Gravity::Left)..anchors.hold(pos, Gravity::Right);
                    if cursor.head != pos {
                        shared.push((field.end.id(), anchors.hold(cursor.head, Gravity::Left)));
                    }
                    field
                })
                .collect(),
            shared,
        };
        state(ed).current.as_mut().ok_or(CmdError::Cancelled)?.separator = Some(separators);
    }

    super::apply_completions(
        cx,
        &req,
        heads.iter().enumerate().map(|(i, &pos)| {
            // An empty insertion moves the remaining cursors to the same
            // end without adding another space or changing the undo snapshot.
            let space = if i > 0 && heads[i - 1] == pos { "" } else { " " };
            (i, pos..pos, space, 0)
        }),
    )
    .map(drop)
}

fn quit(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    close(cx);
    Ok(())
}

type SyncRun = fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult;

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    menu::install_faces(reg);
    for face in [DOC_CODE_FACE, "bold", "italic", "link"] {
        ned_core::face::ensure_face(reg.editor(), face);
    }
    // A snippet selects its first field. Plain insertions deactivate the region themselves.
    let popup = CommandDef::at(
        StaticPlace::States(&["completion-popup"]),
        "completion.accept",
        "In the completion popup (`complete.at_point`), insert the chosen candidate at matching \
         cursors. `completion.keys` controls when Tab and Return accept a candidate.",
        Handler::Async(accept_command),
    );
    reg.command(popup.with_flags(CmdFlags::KEEP_SELECTION))?;
    let inline = CommandDef::at(
        StaticPlace::States(&["completion-inline"]),
        "completion.inline_accept",
        "Apply the primary cursor's inline suggestion to each matching prefix. Works with \
         `completion.auto` set to `\"inline\"` or `\"inline_unique\"`.",
        Handler::Async(inline_accept),
    );
    reg.command(inline.with_flags(CmdFlags::KEEP_SELECTION))?;
    let commands: [(&str, StaticPlace, &str, SyncRun); 6] = [
        (
            "completion.expand",
            StaticPlace::States(&["completion-popup"]),
            "In the completion popup (`complete.at_point`): insert the prefix the matching candidates share.",
            expand,
        ),
        (
            "completion.insert_separator",
            StaticPlace::States(&["completion-popup"]),
            "In the completion popup (`complete.at_point`), insert a space to start another filter \
             word. Words match in any order. Accepting a candidate removes the extra filter text \
             even at cursors that did not match.",
            insert_separator,
        ),
        (
            "complete.quit",
            StaticPlace::States(&["completion-popup"]),
            "In the completion popup (`complete.at_point`): close the popup.",
            quit,
        ),
        (
            "completion.inline_next",
            StaticPlace::States(&["completion-inline"]),
            "While an inline suggestion shows (`completion.auto = \"inline\"`): show the next candidate \
             instead.",
            inline_next,
        ),
        (
            "completion.inline_previous",
            StaticPlace::States(&["completion-inline"]),
            "While an inline suggestion shows (`completion.auto = \"inline\"`): show the previous \
             candidate instead.",
            inline_previous,
        ),
        (
            "completion.doc_toggle",
            StaticPlace::States(&["completion-popup"]),
            "In the completion popup (`complete.at_point`): show or hide the documentation of the current \
             candidate beside the popup.",
            doc_toggle,
        ),
    ];
    for (name, place, doc, run) in commands {
        reg.command(CommandDef::at(place, name, doc, Handler::Sync(run)))?;
    }
    reg.keymap(POPUP_MAP);
    reg.keymap(INLINE_MAP);
    act::set_navigable(reg, Rc::new(Nav));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct InWord {
        minimum: usize,
    }

    impl CompletionProvider for InWord {
        fn name(&self) -> &str {
            "in-word"
        }
        fn applies(&self, _: &Editor, _: BufferId) -> bool {
            true
        }
        fn bounds(&self, _: &Editor, _: BufferId, pos: Pos) -> Option<std::ops::Range<Pos>> {
            (pos >= self.minimum).then_some(0..pos)
        }
        fn complete(
            &self,
            _: &mut Cx<'_>,
            _: CompletionRequest,
            sink: crate::source::CandidateSink,
        ) -> CmdResult {
            sink.close();
            Ok(())
        }
        fn documentation(&self, _: &Editor, _: &Candidate) -> Option<String> {
            Some("Help for counter".to_owned())
        }
    }

    fn start_popup(cx: &mut Cx<'_>) -> BufferId {
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("frame");
        let view = ed.focused_view(frame).expect("window");
        let buffer = ed.views[view].buffer;
        ed.flush(buffer);
        let pos = ed.views[view].sels.primary().head;
        let version = ed.buffers.get(buffer).expect("buffer").version();
        let cancel = CancelToken::detached();
        let parts = [2, 1]
            .into_iter()
            .map(|minimum| {
                let req = CompletionRequest {
                    view,
                    buffer,
                    version,
                    pos,
                    prefix: 0..pos,
                    cursors: (ed.views[view].sels.generation(), ed.views[view].sels.writes()),
                    filter_len: 0,
                    filters: Arc::default(),
                    whole_path: false,
                    manual: true,
                    cancel: cancel.child(),
                    incomplete: Default::default(),
                };
                (Rc::new(InWord { minimum }) as Rc<dyn CompletionProvider>, req)
            })
            .collect();
        open(cx, frame, view, parts, cancel, Start::Popup).expect("completion");
        buffer
    }

    #[test]
    fn a_late_reply_after_deletion_retires_only_the_lost_field() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.type_text("co");
        h.update(|cx| {
            let buffer = start_popup(cx);
            let c = state(cx.editor()).current.as_ref().expect("completion");
            let first = c.parts[0].req.cancel.clone();
            cx.edit(buffer).expect("edit").replace(1..2, "").expect("delete");
            refresh(cx);
            assert!(first.is_cancelled());
            let c = state(cx.editor()).current.as_ref().expect("word still matches");
            assert_eq!(c.parts[1].req.prefix, 0..1);
            assert!(!c.parts[1].req.cancel.is_cancelled());
            close(cx);
        });
    }

    #[test]
    fn losing_all_rows_closes_their_documentation_before_the_provider_ends() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.type_text("co");
        h.update(|cx| {
            start_popup(cx);
            let c = state(cx.editor()).current.as_mut().expect("completion");
            c.parts[0].candidates.push(Candidate::new("counter"));
            c.parts[0].revision += 1;
            c.doc_show = DocShow::Asked;
            refresh(cx);
            let c = state(cx.editor()).current.as_mut().expect("completion");
            assert!(c.doc.is_some());
            c.parts[0].clear();
            refresh(cx);
            let c = state(cx.editor())
                .current
                .as_ref()
                .expect("provider still running");
            assert!(c.doc.is_none() && c.popup.is_none());
            close(cx);
        });
    }

    #[test]
    fn a_part_finishes_once_its_step_saw_the_end() {
        let (core, _lane) = ned_core::runtime::service_lane();
        let (sink, inner) = BatchApply::new(&core, "test", BatchLimits::ITEMS, hand_over);
        let stream = PartStream {
            inner,
            completion: 0,
            part: 0,
            epoch: 0,
            retired: Rc::default(),
            saw_end: false,
        };
        sink.close();
        assert!(!stream.is_finished(), "the part still waits for the end");
        assert!(!stream.is_idle(), "its step is still to come");
    }

    #[test]
    fn the_common_prefix_keeps_whole_characters_and_the_first_spelling() {
        let cases: &[(&[&str], bool, &str)] = &[
            (&["format", "formal", "form"], false, "form"),
            (&["été", "ét"], false, "ét"),
            (&["a", "b"], false, ""),
            (&[], false, ""),
            (&["Cargo.toml", "cargo.lock"], true, "Cargo."),
            (&["Cargo.toml", "cargo.lock"], false, ""),
            (&["ÉTÉ", "étage"], true, "ÉT"),
        ];
        for &(words, fold, expected) in cases {
            assert_eq!(common_prefix(words.iter().copied(), fold), expected, "{words:?}");
        }
    }
}
