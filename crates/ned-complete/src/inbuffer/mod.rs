// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! In-buffer completion uses the first provider in descending priority with a match.

mod doc;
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
use ned_core::select::{ops, run_each};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_match::Pattern;
use ned_text::{Assoc, Text};
use tokio::sync::oneshot;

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
    pub manual: bool,
    /// Cancelled when the popup asks again or closes, including when point leaves the completion.
    pub cancel: CancelToken,
    /// Only this response requires a fresh request when the prefix grows.
    incomplete: Arc<std::sync::atomic::AtomicBool>,
}

impl CompletionRequest {
    pub fn mark_incomplete(&self) {
        self.incomplete.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn incomplete(&self) -> bool {
        self.incomplete.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn current_prefix(&self, ed: &mut Editor) -> Result<Range<Pos>, CmdError> {
        ed.flush(self.buffer);
        current_range(ed, self.buffer, self.version, &self.prefix)
            .ok_or_else(|| CmdError::user("The text to complete is gone"))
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

    /// Return the replacement range and quoted common prefix.
    /// A shell may need to put the directory and name in the same quotes.
    fn requote(&self, _ed: &Editor, req: &CompletionRequest, text: &str) -> (Range<Pos>, String) {
        (req.prefix.clone(), text.to_owned())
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
        insert_candidate(cx, req, candidate).map(|()| Acceptance::Done)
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
    let range = req.current_prefix(cx.editor())?;
    replace_prefix(cx, req, range, &candidate.text)
}

/// Only providers of plain words can match prefixes independently at other cursors.
pub fn insert_word(cx: &mut Cx<'_>, req: &CompletionRequest, replacement: &str) -> CmdResult {
    let core = cx.core();
    let ed = cx.editor();
    let range = req.current_prefix(ed)?;
    if let Some(view) = ed.views.get(req.view)
        && view.buffer == req.buffer
        && view.sels.len() > 1
        && view.sels.primary().head == range.end
        && symbol_before(ed, req.buffer, range.end).as_ref() == Some(&range)
        && let Some(inv) = core
            .invocation()
            .filter(|i| i.view == req.view && i.buffer == req.buffer)
    {
        let primary = view.sels.primary_index();
        let text = ed
            .buffers
            .get(req.buffer)
            .ok_or(CmdError::Cancelled)?
            .text()
            .clone();
        let typed = text.slice(range.clone()).to_cow();
        run_each(cx, &inv, |s| {
            let word = symbol_range(&text, s.selection().head);
            if s.index() != primary {
                if word.is_empty() || (word.start < range.end && word.end > range.start) {
                    return Ok(());
                }
                // Identical input can also have matched by case folding or fuzzy matching.
                let prefix = text.slice(word.clone()).to_cow();
                if prefix != typed && !replacement.starts_with(prefix.as_ref()) {
                    return Ok(());
                }
            }
            let end = word.start + replacement.len();
            s.replace(word, replacement)
                .map_err(|err| CmdError::user(err.to_string()))?;
            s.set_head(end);
            s.set_mark(None);
            Ok(())
        })?;
        ops::deactivate(cx.editor(), req.view);
        return Ok(());
    }
    replace_prefix(cx, req, range, replacement)
}

fn replace_prefix(
    cx: &mut Cx<'_>,
    req: &CompletionRequest,
    range: Range<Pos>,
    replacement: &str,
) -> CmdResult {
    cx.edit(req.buffer)
        .and_then(|mut tx| tx.replace(range.clone(), replacement))
        .map_err(|err| CmdError::user(err.to_string()))?;
    let ed = cx.editor();
    ed.flush(req.buffer);
    place_point(ed, req, range.start, range.start + replacement.len());
    Ok(())
}

/// Leave point alone if the user has moved away from the completed text.
fn place_point(ed: &mut Editor, req: &CompletionRequest, from: Pos, end: Pos) {
    if let Some(view) = ed.views.get_mut(req.view)
        && view.buffer == req.buffer
        && (from..=end).contains(&view.sels.primary().head)
    {
        view.sels
            .set(view.sels.primary_index(), ned_text::Selection::at(end));
        ops::deactivate(ed, req.view);
    }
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
    let pos = ed
        .views
        .get(view)
        .map(|v| v.sels.primary().head)
        .ok_or_else(|| CmdError::user("No window"))?;
    let version = ed
        .buffers
        .get(buffer)
        .ok_or_else(|| CmdError::user("No buffer"))?
        .version();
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
                ed.flush(req.buffer);
                let b = ed.buffers.get(req.buffer)?;
                let v = ed.views.get(req.view)?;
                if b.version() != req.version || v.buffer != req.buffer || v.sels.primary().head != req.pos {
                    return None;
                }
                if let Some(keep) = provider.candidate_filter(ed, &req) {
                    candidates.retain(keep);
                }
                let text = b.text().get_slice(req.prefix.clone())?.to_cow();
                Some((
                    provider.unquote(ed, &req, &text).into_owned(),
                    crate::input::pattern_config(ed),
                ))
            })?
            .ok_or(CmdError::Cancelled)?;
        let pattern = Pattern::compile(&typed, &config);
        match offer(&candidates, &pattern) {
            Offer::Nothing => {}
            Offer::Sole(only) => {
                let accepted = core.update(|cx| provider.accept(cx, &req, &candidates[only]))??;
                return accepted.finish().await;
            }
            Offer::Several => return choose(core, inv, &provider, &req, typed, candidates).await,
        }
    }
    Err(CmdError::user("No match"))
}

/// Defer edits to the parent so aborting the child leaves its input intact.
async fn choose(
    core: &AsyncCx,
    inv: &Invocation,
    provider: &Rc<dyn CompletionProvider>,
    req: &CompletionRequest,
    typed: String,
    candidates: Vec<Candidate>,
) -> CmdResult {
    let source = StaticSource::new("at-point", Category::Text, candidates);
    let spec = SessionSpec {
        initial: Initial::Text(Arc::from(typed.as_str())),
        // The text was typed in the prompt: the `inline` list shows its matches at once.
        typed_initial: true,
        sort: SortOrder::Store,
        keymap: Some(Arc::from(CHILD_MAP)),
        ..SessionSpec::new(CHILD_LABEL, Rc::new(source))
    };
    let chosen = match session::pick(core, Asker::of(inv), spec).await {
        Ok(Choice::Candidate(candidate)) => candidate,
        Ok(Choice::Input(text)) if *text != *typed => Candidate::new(text),
        Ok(Choice::Input(_)) | Err(CmdError::Quit) => return Ok(()),
        Err(err) => return Err(err),
    };
    let accepted = core.update(|cx| provider.accept(cx, req, &chosen))??;
    accepted.finish().await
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
        "Complete the text before point in a popup.",
        Handler::Async(at_point),
    );
    reg.command(at_point.on_text())?;
    Ok(())
}
