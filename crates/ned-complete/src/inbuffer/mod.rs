// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! In-buffer completion uses the first provider in descending priority with a match.

mod doc;
mod insert;
pub mod item;
mod menu;
pub mod popup;
pub mod providers;
pub mod settings;
pub mod shell;
pub mod trigger;

use std::borrow::Cow;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, Pos, UnitId, Version, ViewId};
use ned_core::buffer::BufferKind;
use ned_core::command::{Args, CmdResult, CommandDef, Handler, Initial, Invocation, cancellable, kbd_macro};
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_match::Pattern;
use ned_text::{Assoc, Text};
use tokio::sync::oneshot;

pub(crate) use insert::apply as apply_completions;
pub use insert::{matches_prefix, matching_symbols, word_suffix};
pub use item::{CodeLabel, ItemInfo, ItemKind};

use crate::session::{self, Choice, SessionSpec, SortOrder};
use crate::source::collect;
use crate::source::fixed::StaticSource;
use crate::source::{Candidate, CandidateSink, Category};

ned_core::declare_options! {
    /// How `\<prompt>\[complete.at_point]` shows multiple matches in a prompt.
    /// With `list`, a child prompt lists them in the parent prompt's `inline` or `list` layout
    /// (`prompt.max_rows` rows) or in the same card. With `popup`, the matches appear above the prompt
    /// line or below the card. `completion.popup_max_rows` limits the popup's rows and
    /// `completion.popup_reveal` controls whether they appear at once or when you start typing.
    pub COMPLETION_UI: Arc<str> = "prompt.completion_ui", default Arc::from(LIST_UI), scopes GLOBAL,
        flags PERSIST, type completion_ui_type(), example Arc::from("popup");
}

const LIST_UI: &str = "list";

fn completion_ui_type() -> ned_core::option::OptType {
    ned_core::option::OptType::Enum(Arc::from([Arc::from(LIST_UI), Arc::from("popup")]))
}

pub const CHILD_MAP: &str = "picker:completions";

const CHILD_LABEL: &str = "Complete: ";

const MAX_SYMBOL: usize = 512;

#[derive(Clone, Debug)]
pub struct CompletionRequest {
    pub view: ViewId,
    pub buffer: BufferId,
    /// Its version when asked: candidates for an older version are remapped or dropped.
    pub version: Version,
    pub pos: Pos,
    pub prefix: Range<Pos>,
    /// The selection set and its explicit moves, refreshed when the popup accepts.
    pub(crate) cursors: (u64, u64),
    /// Trailing filter components added with M-SPC belong to the replacement,
    /// but are not part of the word the provider should scan.
    filter_len: usize,
    /// Verified secondary filters in document order, including any whose cursor moved.
    filters: Arc<[Range<Pos>]>,
    /// Expanding the only matching path finishes its name without accepting the argument.
    whole_path: bool,
    pub manual: bool,
    /// Cancelled when the popup asks again or closes, including when point leaves the completion.
    pub cancel: CancelToken,
    /// Only this response requires a fresh request when the prefix grows.
    incomplete: Arc<std::sync::atomic::AtomicBool>,
}

impl CompletionRequest {
    /// Bytes of temporary filter text after the prefix at each matching cursor.
    pub fn filter_len(&self) -> usize {
        self.filter_len
    }

    /// All temporary filter text, in document order, including the primary cursor.
    pub fn filter_ranges(&self) -> Vec<Range<Pos>> {
        if self.filter_len == 0 {
            return Vec::new();
        }
        let mut ranges = self.filters.to_vec();
        let at = ranges.partition_point(|r| r.end < self.pos);
        ranges.insert(at, self.pos.saturating_sub(self.filter_len)..self.pos);
        ranges
    }

    /// Remove temporary filters even at cursors that cannot use the chosen
    /// candidate. The provider's edits take precedence, including LSP imports.
    pub fn unused_filters<'a>(&self, occupied: impl Iterator<Item = &'a Range<Pos>>) -> Vec<Range<Pos>> {
        if self.filters.is_empty() {
            return Vec::new();
        }

        let mut ranges: Vec<_> = occupied.collect();
        ranges.sort_by_key(|r| (r.start, r.end));
        self.filters
            .iter()
            .filter(|filter| {
                let next = ranges.partition_point(|r| r.end <= filter.start);
                ranges.get(next).is_none_or(|r| r.start >= filter.end)
            })
            .cloned()
            .collect()
    }

    fn filter_start(&self, head: Pos) -> Option<Pos> {
        if self.filter_len == 0 {
            return Some(head);
        }
        let i = self.filters.binary_search_by_key(&head, |r| r.end).ok()?;
        Some(self.filters[i].start)
    }

    pub fn mark_incomplete(&self) {
        self.incomplete.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn incomplete(&self) -> bool {
        self.incomplete.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn current_prefix(&self, ed: &mut Editor) -> Result<Range<Pos>, CmdError> {
        ed.flush(self.buffer);
        let b = ed.buffers.get(self.buffer).ok_or(CmdError::Cancelled)?;
        let v = ed.views.get(self.view).ok_or(CmdError::Cancelled)?;
        let mut prefix = self.prefix.clone();
        let mut point = self.pos;

        if b.version() != self.version {
            // The popup already included typing up to acceptance. A delayed
            // reply can follow edits elsewhere, but neither edge may be touched.
            // Verified filter ranges belong only to the accepted version.
            if self.filter_len > 0 {
                return Err(CmdError::Cancelled);
            }
            let steps = b.changes().steps_since(self.version).ok_or(CmdError::Cancelled)?;
            for step in steps {
                let edits = step.edits();
                let first = edits.partition_point(|e| e.at.end < prefix.start);
                if edits.get(first).is_some_and(|e| e.at.start <= prefix.end) {
                    return Err(CmdError::Cancelled);
                }
                let start = step.map(prefix.start, Assoc::Before);
                prefix = start..start + prefix.len();
                point = step.map(point, Assoc::Before);
            }
        }

        if v.buffer != self.buffer || point != v.sels.primary().head {
            return Err(CmdError::Cancelled);
        }
        Ok(prefix)
    }
}

#[must_use = "the provider may still have work to do"]
pub enum Acceptance {
    Done,
    /// The command awaits an import or a snippet choice, keeping its input order and undo step.
    Waits(LocalBoxFuture<'static, CmdResult>),
}

impl Acceptance {
    pub async fn finish(self) -> CmdResult {
        match self {
            Acceptance::Done => Ok(()),
            Acceptance::Waits(rest) => rest.await,
        }
    }
}

pub trait CompletionProvider {
    fn name(&self) -> &str;

    /// Select the first automatic suggestion so Return completes an unfinished command.
    fn takes_return(&self) -> bool {
        false
    }

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool;

    /// An empty range allows completion with no prefix. `None` skips this provider.
    fn bounds(&self, ed: &Editor, buffer: BufferId, pos: Pos) -> Option<Range<Pos>> {
        symbol_before(ed, buffer, pos)
    }

    /// Completion continues while the anchor stays put. A path provider anchors the whole path
    /// so typing a `/` asks for the next directory's names.
    fn anchor(&self, ed: &Editor, buffer: BufferId, pos: Pos) -> Option<Pos> {
        self.bounds(ed, buffer, pos).map(|bounds| bounds.start)
    }

    /// The second cursor must be in a context where this candidate applies.
    fn secondary_bounds(&self, ed: &Editor, req: &CompletionRequest, pos: Pos) -> Option<Range<Pos>> {
        self.bounds(ed, req.buffer, pos)
    }

    /// Heads in one field share a temporary filter even when only one
    /// of their prefixes can trigger completion.
    fn filter_bounds(&self, ed: &Editor, buffer: BufferId, pos: Pos) -> Option<Range<Pos>> {
        self.bounds(ed, buffer, pos)
    }

    /// Bytes of the existing suffix already included in the replacement.
    /// `after` is bounded to the candidate length and a lookahead character.
    /// Return `None` to skip an incompatible field. A shared prefix is partial.
    fn suffix(&self, _typed: &str, _after: &str, _value: &str, _partial: bool) -> Option<usize> {
        Some(0)
    }

    /// Close the sink when done. On error the popup still asks other providers.
    fn complete(&self, cx: &mut Cx<'_>, req: CompletionRequest, sink: CandidateSink) -> Result<(), CmdError>;

    /// Recheck which candidates can be offered as settings change or more results arrive.
    fn candidate_filter(&self, _ed: &Editor, _req: &CompletionRequest) -> Option<fn(&Candidate) -> bool> {
        None
    }

    /// Match and find the common prefix on unescaped text.
    fn unquote<'a>(&self, _ed: &Editor, _req: &CompletionRequest, text: &'a str) -> Cow<'a, str> {
        Cow::Borrowed(text)
    }

    /// A merged list can include candidates with stricter insertion rules.
    /// Use their provider when they contribute to the shared prefix.
    fn prefix_delegate(&self, _candidate: &Candidate) -> Option<Rc<dyn CompletionProvider>> {
        None
    }

    /// Insert the shared prefix without finishing the word. Shell arguments
    /// may need different quoting at each cursor.
    fn insert_common(&self, cx: &mut Cx<'_>, req: &CompletionRequest, text: &str) -> CmdResult {
        insert::plain(cx, req, text, self, true)
    }

    /// Prompt lists can supply extra columns, such as file metadata.
    fn complete_listed(
        &self,
        cx: &mut Cx<'_>,
        req: CompletionRequest,
        sink: CandidateSink,
    ) -> Result<(), CmdError> {
        self.complete(cx, req, sink)
    }

    /// Reject the edit if the request's range can no longer be mapped to the buffer.
    fn accept(
        &self,
        cx: &mut Cx<'_>,
        req: &CompletionRequest,
        candidate: &Candidate,
    ) -> Result<Acceptance, CmdError> {
        insert::plain(cx, req, &candidate.text, self, false).map(|()| Acceptance::Done)
    }

    /// With `None`, the annotation appears only on request via `completion.doc_toggle`.
    fn documentation(&self, _ed: &Editor, _candidate: &Candidate) -> Option<String> {
        None
    }

    /// Called on the core for visible rows only. Read the answer from the candidate.
    fn info(&self, _candidate: &Candidate) -> Option<ItemInfo> {
        None
    }
}

pub(crate) fn is_symbol_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// A space inserted by completion separates filters from the word being completed.
fn first_word(input: &str) -> &str {
    input.split(' ').next().unwrap_or_default()
}

pub fn symbol_before(ed: &Editor, buffer: BufferId, pos: Pos) -> Option<Range<Pos>> {
    Some(symbol_range(ed.buffers.get(buffer)?.text(), pos))
}

fn symbol_range(text: &Text, pos: Pos) -> Range<Pos> {
    let pos = pos.min(text.len());
    let from = text.floor_char_boundary(pos.saturating_sub(MAX_SYMBOL));
    let before = text.slice(from..pos).to_cow();
    let start = before
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_symbol_char(*c))
        .last()
        .map_or(pos, |(i, _)| from + i);
    start..pos
}

/// Include text typed at the end of the prefix while the provider was working.
pub(crate) fn current_range(
    ed: &Editor,
    buffer: BufferId,
    version: Version,
    range: &Range<Pos>,
) -> Option<Range<Pos>> {
    let b = ed.buffers.get(buffer)?;
    if b.version() == version {
        return Some(range.clone());
    }
    let changes = b.changes();
    let start = changes.map(version, range.start, Assoc::Before)?;
    let end = changes.map(version, range.end, Assoc::After)?;
    (start <= end).then_some(start..end)
}

pub fn insert_candidate(
    cx: &mut Cx<'_>,
    req: &CompletionRequest,
    candidate: &Candidate,
) -> Result<(), CmdError> {
    insert_word(cx, req, &candidate.text)
}

/// Apply a word completion to each matching symbol before a cursor.
pub fn insert_word(cx: &mut Cx<'_>, req: &CompletionRequest, replacement: &str) -> CmdResult {
    insert::plain(cx, req, replacement, &providers::Words, false)
}

#[derive(Default)]
struct Providers(Vec<(UnitId, i32, Rc<dyn CompletionProvider>)>);

/// The providers whose unit is open, in descending priority (in definition order at equal priority).
pub(crate) fn providers(ed: &Editor) -> Vec<Rc<dyn CompletionProvider>> {
    let Some(all) = ed.ext.get::<Providers>() else {
        return Vec::new();
    };
    let mut open: Vec<&(UnitId, i32, Rc<dyn CompletionProvider>)> = all
        .0
        .iter()
        .filter(|(unit, _, _)| ed.units.is_open(*unit))
        .collect();
    open.sort_by_key(|(_, priority, _)| std::cmp::Reverse(*priority));
    open.into_iter().map(|(_, _, p)| Rc::clone(p)).collect()
}

pub fn define_provider(
    reg: &mut Registrar<'_>,
    priority: i32,
    provider: Rc<dyn CompletionProvider>,
) -> Result<(), RegisterError> {
    let name: Arc<str> = Arc::from(provider.name());
    if providers(reg.editor()).iter().any(|p| p.name() == &*name) {
        return Err(RegisterError::Duplicate {
            what: "completion provider",
            name,
        });
    }
    let unit = reg.unit();
    let ed = reg.editor();
    ed.ext
        .get_or_default::<Providers>()
        .0
        .push((unit, priority, provider));
    ed.units.record(
        unit,
        Box::new(move |cx| {
            if let Some(all) = cx.editor().ext.get_mut::<Providers>() {
                all.0.retain(|(owner, _, p)| *owner != unit || p.name() != &*name);
            }
        }),
    );
    Ok(())
}

/// Hold subsequent keys until they can act on the inserted text or in the child prompt.
/// After `input.gate_ms` the wait continues in the background.
fn at_point(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if core.read(|r| opens_child(r.editor(), &inv))? {
            return complete_in_child(&core, &inv).await;
        }
        let Some(settled) = core.update(|cx| start(cx, &inv))?? else {
            return Ok(());
        };
        match cancellable(&inv.cancel, settled).await {
            // A macro's next key must not fall through to the buffer if completion ended early.
            Ok(Err(_)) if core.read(|r| kbd_macro::executing(r.editor()))? => Err(CmdError::Cancelled),
            Ok(_) => Ok(()),
            Err(err) => {
                core.update(popup::abandon)?;
                Err(err)
            }
        }
    })
}

fn opens_child(ed: &Editor, inv: &Invocation) -> bool {
    let in_prompt = ed
        .buffers
        .get(inv.buffer)
        .is_some_and(|b| matches!(b.kind, BufferKind::Prompt(_)));
    in_prompt && &*ned_core::option::opt(ed, COMPLETION_UI, inv.buffer, inv.view) != "popup"
}

pub(crate) type Asked = (Rc<dyn CompletionProvider>, CompletionRequest);

fn requests(cx: &mut Cx<'_>, inv: &Invocation, cancel: &CancelToken) -> Result<Vec<Asked>, CmdError> {
    shell::prepare(cx, inv.buffer);
    requests_at(cx, inv.view, inv.buffer, true, cancel)
}

pub(crate) fn requests_at(
    cx: &mut Cx<'_>,
    view: ViewId,
    buffer: BufferId,
    manual: bool,
    cancel: &CancelToken,
) -> Result<Vec<Asked>, CmdError> {
    let ed = cx.editor();
    ed.flush(buffer);
    let b = ed
        .buffers
        .get(buffer)
        .ok_or_else(|| CmdError::user("No buffer"))?;
    let v = ed
        .views
        .get_mut(view)
        .filter(|v| v.buffer == buffer)
        .ok_or_else(|| CmdError::user("No window"))?;

    // Resolve byte positions inside CRLF before providers capture the
    // prefix and cursor generation. Passive suggestions must not move point.
    if manual {
        ned_core::select::ops::align_insertion_heads(b.text(), &mut v.sels);
    }
    let pos = v.sels.primary().head;
    let cursors = (v.sels.generation(), v.sels.writes());
    let version = b.version();

    let parts: Vec<Asked> = providers(ed)
        .into_iter()
        .filter(|p| p.applies(ed, buffer))
        .filter_map(|p| {
            let prefix = p.bounds(ed, buffer, pos)?;
            let req = CompletionRequest {
                view,
                buffer,
                version,
                pos,
                prefix,
                cursors,
                filter_len: 0,
                filters: Arc::default(),
                whole_path: false,
                manual,
                cancel: cancel.child(),
                incomplete: Default::default(),
            };
            Some((p, req))
        })
        .collect();
    if parts.is_empty() {
        return Err(CmdError::user("No completions here"));
    }
    Ok(parts)
}

/// A prompt waits for the initial insertion attempt, a keyboard macro for the first matches.
fn start(cx: &mut Cx<'_>, inv: &Invocation) -> Result<Option<oneshot::Receiver<()>>, CmdError> {
    let cancel = CancelToken::detached();
    let parts = requests(cx, inv, &cancel)?;
    let how = match cx.editor().buffers.get(inv.buffer).map(|b| &b.kind) {
        Some(BufferKind::Prompt(_)) => popup::Start::Insert,
        _ => popup::Start::Popup,
    };
    popup::open(cx, inv.frame, inv.view, parts, cancel, how)
}

#[derive(Debug, PartialEq, Eq)]
enum Offer {
    Nothing,
    Sole(usize),
    Several,
}

fn offer(candidates: &[Candidate], pattern: &Pattern) -> Offer {
    match ned_match::filter(pattern, candidates.iter().map(|c| &*c.text)).as_slice() {
        [] => Offer::Nothing,
        [only] => Offer::Sole(*only as usize),
        _ => Offer::Several,
    }
}

async fn complete_in_child(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let cancel = CancelToken::detached();
    let parts = core.update(|cx| requests(cx, inv, &cancel))??;

    // Both listing and picking can yield. A new destination invalidates the
    // request even if the primary cursor and the prompt text stayed put.
    let current = |ed: &mut Editor, req: &CompletionRequest| {
        ed.flush(req.buffer);
        ed.buffers
            .get(req.buffer)
            .is_some_and(|b| b.version() == req.version)
            && ed.views.get(req.view).is_some_and(|v| {
                v.buffer == req.buffer
                    && v.sels.primary().head == req.pos
                    && (v.sels.generation(), v.sels.writes()) == req.cursors
            })
    };

    for (provider, req) in parts {
        let mut candidates = match collect(core, &provider, req.clone(), &inv.cancel).await {
            Ok(candidates) => candidates,
            Err(err) => {
                cancel.cancel();
                return Err(err);
            }
        };
        let (typed, config) = core
            .update(|cx| {
                let ed = cx.editor();
                if !current(ed, &req) {
                    return None;
                }
                if let Some(keep) = provider.candidate_filter(ed, &req) {
                    candidates.retain(keep);
                }
                let text = ed
                    .buffers
                    .get(req.buffer)?
                    .text()
                    .get_slice(req.prefix.clone())?
                    .to_cow();
                Some((
                    provider.unquote(ed, &req, &text).into_owned(),
                    crate::input::pattern_config(ed),
                ))
            })?
            .ok_or(CmdError::Cancelled)?;

        let pattern = Pattern::compile(&typed, &config);
        let chosen = match offer(&candidates, &pattern) {
            Offer::Nothing => continue,
            Offer::Sole(only) => candidates.swap_remove(only),
            Offer::Several => {
                let Some(chosen) = choose(core, inv, typed, candidates).await? else {
                    return Ok(());
                };
                chosen
            }
        };

        let accepted = core.update(|cx| {
            if !current(cx.editor(), &req) {
                return Err(CmdError::Cancelled);
            }
            provider.accept(cx, &req, &chosen)
        })??;
        return accepted.finish().await;
    }
    Err(CmdError::user("No match"))
}

/// Defer edits to the parent so aborting the child leaves its input intact.
async fn choose(
    core: &AsyncCx,
    inv: &Invocation,
    typed: String,
    candidates: Vec<Candidate>,
) -> Result<Option<Candidate>, CmdError> {
    let source = StaticSource::new("at-point", Category::Text, candidates);
    let spec = SessionSpec {
        initial: Initial::Text(Arc::from(typed.as_str())),
        // The text was typed in the prompt: the `inline` list shows its matches at once.
        typed_initial: true,
        sort: SortOrder::Store,
        keymap: Some(Arc::from(CHILD_MAP)),
        ..SessionSpec::new(CHILD_LABEL, Rc::new(source))
    };
    match session::pick(core, Asker::of(inv), spec).await {
        Ok(Choice::Candidate(candidate)) => Ok(Some(candidate)),
        Ok(Choice::Input(text)) if *text != *typed => Ok(Some(Candidate::new(text))),
        Ok(Choice::Input(_)) | Err(CmdError::Quit) => Ok(None),
        Err(err) => Err(err),
    }
}

async fn collect(
    core: &AsyncCx,
    provider: &Rc<dyn CompletionProvider>,
    req: CompletionRequest,
    cancel: &CancelToken,
) -> Result<Vec<Candidate>, CmdError> {
    let listing = req.cancel.clone();
    let finished = core.update(|cx| {
        let (sink, finished) = collect::start(cx, "complete.at_point", true);
        provider
            .complete_listed(cx, req, sink.clone())
            .inspect_err(|_| sink.close())?;
        Ok::<_, CmdError>(finished)
    })??;
    match cancellable(cancel, finished).await {
        Ok(candidates) => candidates.map_err(|_| CmdError::Cancelled),
        Err(err) => {
            listing.cancel();
            Err(err)
        }
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    trigger::install(reg)?;
    session::child_map(reg, CHILD_MAP, session::SESSION_MAP);
    let at_point = CommandDef::anywhere(
        "complete.at_point",
        "Offer completions for the primary cursor and insert the chosen candidate at matching \
         prefixes. If replacements overlap, the primary cursor takes precedence.",
        Handler::Async(at_point),
    );
    reg.command(at_point.on_text())?;
    Ok(())
}
