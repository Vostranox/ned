// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! `agents.ask` uses Claude Code's `$EDITOR` bridge, a per-session composer for other
//! terminal agents, and the session buffer for structured agents.

use std::ffi::OsStr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, CancelToken, ModeId, Pos, Prio, SessionId, Version, ViewId};
use ned_complete::session::{self, Choice, pick_row_with_default};
use ned_complete::source::Candidate;
use ned_core::buffer::{Buffer, BufferKind, BufferSpec, ScratchDraft};
use ned_core::command::args::{ArgSpec, ArgValue};
use ned_core::command::def::{CmdResult, CommandDef, Handler};
use ned_core::command::dispatch::InvocationObserver;
use ned_core::command::invocation::{Invocation, Prefix};
use ned_core::command::{StaticPlace, look_up};
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::readonly;
use ned_core::edit_session;
use ned_core::event::bus::BufferKinds;
use ned_core::event::hooks::HookErrors;
use ned_core::event::kinds::EventKind;
use ned_core::list::{FileRef, Target};
use ned_core::modal;
use ned_core::mode::activate::{set_major, set_minor};
use ned_core::mode::{Detect, ModeDef, ModeKind};
use ned_core::prompt::{self, Asker};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::runtime::waits::{self, EntryGuard};
use ned_core::select::{each::run_each_replacing, ops};
use ned_core::value::Value;
use ned_core::view::{DisplayAction, DisplayParams, Fit, display_buffer};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_proc::{ChildContext, find_program};
use ned_term::manager::{self, TermInput};
use ned_text::SelectionSet;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::acp::draft::{self, Draft, Recovered};
use crate::acp::{self, launch};
use crate::context::{self, MAX_BLOCK};
use crate::live::{ReturnPlace, VisitFrom};
use crate::session::{AgentState, Surface};
use crate::{api, detect, first_prompt, hub, live};

pub const COMPOSER_MODE: &str = "agent-composer";

/// Only accept an edit from the requested agent within this window.
const ASK_WINDOW: Duration = Duration::from_secs(10);

/// The byte that opens Claude Code's prompt in `$EDITOR`.
const OPEN_EDITOR: &[u8] = b"\x07";

pub(crate) const HISTORY: usize = 100;

pub fn quote(text: &str) -> String {
    let text = text.trim_end_matches('\n');
    let mut out = String::with_capacity(text.len() + 2 * text.lines().count() + 1);
    for line in text.lines() {
        out.push('>');
        if !line.is_empty() {
            out.push(' ');
            out.push_str(line);
        }
        out.push('\n');
    }
    out.push('\n');
    out
}

#[derive(Clone)]
struct ComposerOf {
    session: SessionId,
    origin: Rc<ReturnPlace>,
    /// Edited drafts can queue while an earlier version is in flight.
    pending: Vec<(Version, CancelToken)>,
}

impl ComposerOf {
    fn withdraw(&self, ed: &mut Editor) -> bool {
        let mut stopped = false;
        for (_, token) in &self.pending {
            if !token.is_cancelled() {
                stopped |= first_prompt::discard(ed, self.session, token);
            }
        }
        stopped
    }
}

#[derive(Clone)]
enum Entry {
    Local(Rc<Draft>),
    Sent(Arc<str>),
}

/// Keep positions stable when an edited entry joins local history or another thread sends.
#[derive(Clone)]
pub(crate) struct Walk {
    index: usize,
    pub(crate) origin: ned_text::NodeIx,
    draft: Rc<Draft>,
    entries: Rc<Vec<Entry>>,
}

impl Walk {
    fn new(ed: &Editor, kind: &str, draft: Draft, local: &Recovered, origin: ned_text::NodeIx) -> Self {
        let sent = ed.ext.get::<Composers>().and_then(|c| c.history.get(kind));
        let mut entries: Vec<_> = local.0.iter().cloned().map(Entry::Local).collect();
        if let Some(sent) = sent {
            entries.extend(
                sent.iter()
                    .rev()
                    .filter(|text| !local.0.iter().any(|d| d.text == text.as_ref()))
                    .cloned()
                    .map(Entry::Sent),
            );
        }
        Self {
            index: 0,
            origin,
            draft: Rc::new(draft),
            entries: Rc::new(entries),
        }
    }

    fn visible(&self) -> Draft {
        match &self.entries[self.index] {
            Entry::Local(draft) => (**draft).clone(),
            Entry::Sent(text) => Draft {
                text: text.to_string(),
                attached: if self.draft.text.is_empty() {
                    self.draft.attached.clone()
                } else {
                    Vec::new()
                },
            },
        }
    }

    /// A written draft still owns its attachments while hidden, including pictures
    /// that finished during the walk. Only an empty draft can lend its context.
    pub(crate) fn original(self, buf: &Buffer) -> Draft {
        let mut draft = Rc::unwrap_or_clone(self.draft);
        if !draft.text.is_empty() {
            draft.attached = draft::attachments(buf, self.origin).to_vec();
        }
        draft
    }

    // A recalled instruction takes pending context from an otherwise empty prompt.
    // A recovered draft always has its own context.
    fn consume(&mut self, local: &mut Recovered) {
        match &self.entries[self.index] {
            Entry::Local(draft) => local.0.retain(|d| d != draft),
            Entry::Sent(_) if self.draft.text.is_empty() => self.draft = Rc::default(),
            Entry::Sent(_) => {}
        }
    }

    pub(crate) fn leave(&mut self, current: Draft, local: &mut Recovered) {
        if !current.is_empty() && current != self.visible() {
            self.consume(local);
            let edited = Rc::new(current);
            local.keep(Rc::clone(&edited));
            Rc::make_mut(&mut self.entries)[self.index] = Entry::Local(edited);
        }
    }
}

struct Asked {
    origin: ViewId,
    /// The terminal just before asking Claude to open its editor.
    before: String,
    quote: Option<String>,
    until: Instant,
}

struct ClaudePrompt {
    origin: ViewId,
    session: SessionId,
    before: String,
    /// The edited prompt when the user asked to submit it with a prefix argument.
    submit: Option<ned_text::Text>,
}

#[derive(Default)]
struct Composers {
    history: FxHashMap<Arc<str>, Vec<Arc<str>>>,
    /// Each session's composer buffer follows the session across renames.
    open: FxHashMap<SessionId, BufferId>,
    asked: FxHashMap<SessionId, Asked>,
    submitting: FxHashMap<SessionId, CancelToken>,
    prompts: FxHashMap<BufferId, ClaudePrompt>,
}

fn composers(ed: &mut Editor) -> &mut Composers {
    ed.ext.get_or_default::<Composers>()
}

async fn ask_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let id = context::target(&core, &inv).await?;
    // Claude drops the editor key while loading. Other agents wait in `api::prompt`.
    let claude = core.read(|r| {
        let ed = r.editor();
        hub::session(ed, id)
            .is_some_and(|s| matches!(s.surface, Surface::Terminal(_)) && &*s.kind == "claude")
    })?;
    if claude && core.read(|r| first_prompt::starting(r.editor(), id))? {
        core.update(|cx| first_prompt::announce_wait(cx, id))?;
        first_prompt::ready(&core, id)
            .await
            .map_err(api::AgentError::cmd)?;
    }
    let before = if claude {
        let before = api::read(&core, id, api::Source::Visible).await?;
        detect::check_foreground(&core, id)
            .await
            .map_err(api::AgentError::cmd)?;
        before
    } else {
        String::new()
    };
    ned_term::copy::prepare_selection(&core, inv.buffer, inv.view, &inv.cancel).await?;
    core.update(|cx| ask(cx, &inv, id, before))?
}

/// Reject oversized regions before copying their text.
fn quoted_region(ed: &Editor, inv: &Invocation) -> Result<Option<String>, CmdError> {
    let view = ed
        .views
        .get(inv.view)
        .filter(|v| v.buffer == inv.buffer)
        .ok_or(CmdError::Cancelled)?;
    let Some(region) = context::Region::of(&view.sels, inv.view) else {
        return Ok(None);
    };
    if ed.buffers.get(inv.buffer).is_some_and(|b| b.is_decrypted()) {
        return Err(CmdError::user(
            "Decrypted buffers are excluded from agent context",
        ));
    }
    if manager::terminal(ed, inv.buffer).is_some() {
        return context::terminal_region(ed, inv.buffer, region.range).map(|text| Some(quote(&text)));
    }
    if let Some(text) = region.pieces(ed, inv.buffer)? {
        return Ok(Some(quote(&text)));
    }
    if region.range.len() > MAX_BLOCK {
        return Err(context::too_large("region", "select less"));
    }
    if let Some(source) = acp::markdown::original(ed, inv.buffer, region.range) {
        if source.len() > MAX_BLOCK {
            return Err(context::too_large("message", "select less"));
        }
        let text = acp::buffer::multiline(&source.slice(0..source.len()).to_cow());
        return Ok(Some(quote(&text)));
    }
    Ok(prompt::region_text(ed, inv.view).map(|text| quote(&text)))
}

fn ask(cx: &mut Cx<'_>, inv: &Invocation, id: SessionId, before: String) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let session = hub::session(ed, id).ok_or_else(hub::gone)?;
    let label = session.name(ed);
    match session.surface {
        Surface::Acp(b) => {
            let region = quoted_region(ed, inv)?;
            let views = live::visit_draft(cx, VisitFrom::Window(inv.view), b)?;
            if let Some(text) = region {
                append(cx, b, &text)?;
            }
            acp::prompt::go_to_in(cx, b, views)
        }
        Surface::External => Err(CmdError::user(format!(
            "{label} runs outside ned: prompt it there"
        ))),
        Surface::Terminal(b) if &*session.kind == "claude" => {
            if session.state == AgentState::Blocked {
                return Err(CmdError::user(format!("{label} is blocked: answer it first")));
            }
            let region = quoted_region(ed, inv)?;
            let now = cx.services().clock.now();
            let c = composers(cx.editor());
            c.asked.retain(|key, a| *key != id && a.until >= now);
            if let Some(old) = c.submitting.remove(&id) {
                old.cancel();
            }
            manager::send(cx, b, TermInput::Bytes(Arc::from(OPEN_EDITOR)))?;
            composers(cx.editor()).asked.insert(
                id,
                Asked {
                    before,
                    origin: inv.view,
                    quote: region,
                    until: now + ASK_WINDOW,
                },
            );
            hub::touch(cx.editor(), id);
            let ed = cx.editor();
            let hint = ned_core::keymap::describe::KeyNames::here(ed)
                .substitute("\\<opened-by-program>\\[edit_session.finish] finishes it");
            ed.message_literal(format!("→ {label}: its prompt opens here ({hint})"));
            Ok(())
        }
        Surface::Terminal(_) => {
            let region = quoted_region(ed, inv)?;
            // `@` mentions name files as the agent reads them: from where it runs.
            let dir = context::base_of(ed, id)
                .or_else(|| inv.directory(ed))
                .unwrap_or_default();
            open_composer(cx, inv.view, id, &label, dir, region.as_deref())
        }
    }
}

fn open_composer(
    cx: &mut Cx<'_>,
    origin: ViewId,
    id: SessionId,
    label: &str,
    dir: PathBuf,
    region: Option<&str>,
) -> CmdResult {
    let name = format!("prompt: {label}");
    let ed = cx.editor();
    let existing = composers(ed)
        .open
        .get(&id)
        .copied()
        .filter(|b| composer_of(ed, *b).is_some_and(|c| c.session == id));
    let b = match existing {
        Some(b) => {
            if ed.views.get(origin).is_some_and(|v| v.buffer != b) {
                let place = ReturnPlace::capture(ed, origin)?;
                if let Some(composer) = ed.buffers.get_mut(b).and_then(|b| b.ext.get_mut::<ComposerOf>()) {
                    composer.origin = place;
                }
            }
            b
        }
        None => {
            let origin = ReturnPlace::capture(ed, origin)?;
            let b = ed.create_buffer(
                BufferSpec::new(&name, BufferKind::Scratch)
                    .tool("composer")
                    .in_dir(dir),
            );
            if let Some(buffer) = ed.buffers.get_mut(b) {
                buffer.ext.insert(ScratchDraft(unsent_text));
                buffer.ext.insert(ComposerOf {
                    session: id,
                    origin,
                    pending: Vec::new(),
                });
            }
            if let Some(owner) = hub::surface_of(ed, id).and_then(Surface::buffer)
                && let Some(buffer) = ed.buffers.get_mut(b)
            {
                buffer.ext.insert(ned_core::buffer::name::Related {
                    owner,
                    prefix: "prompt: ".into(),
                    suffix: "",
                });
            }
            composers(ed).open.insert(id, b);
            if let Some(markdown) = ned_core::mode::named(cx.editor(), "markdown") {
                // Markdown highlighting is optional.
                let _ = set_major(cx, b, markdown);
            }
            if let Some(mode) = ned_core::mode::named(cx.editor(), COMPOSER_MODE) {
                set_minor(cx, b, mode, true, HookErrors::Report)?;
            }
            b
        }
    };
    if let Some(text) = region {
        append(cx, b, text)?;
    }
    let params = DisplayParams {
        height: Fit::Max(30),
        ..DisplayParams::POPUP
    };
    let view = display_buffer(cx, b, DisplayAction::BottomPopup, params)
        .ok_or_else(|| CmdError::user("No window to compose the prompt in"))?;
    let ed = cx.editor();
    ed.flush(b);
    let end = ed.buffers.get(b).map_or(0, |buf| buf.text().len());
    if let Some(v) = ed.views.get_mut(view) {
        v.sels = SelectionSet::new(end);
    }
    type_in(cx, b)
}

/// A quotation starts a line of its own, even after an unfinished draft.
fn append(cx: &mut Cx<'_>, b: BufferId, text: &str) -> CmdResult {
    let ed = cx.editor();
    let at = writing(ed, b)?.0;
    let draft = ed.buffers.get(b).ok_or_else(hub::gone)?.text();
    let separated = (!at.is_empty() && draft.rope().byte(at.end - 1) != b'\n').then(|| format!("\n{text}"));
    cx.edit(b)
        .and_then(|mut tx| tx.insert(at.end, separated.as_deref().unwrap_or(text)))
        .map_err(|err| CmdError::user(err.to_string()))?;
    cx.editor().flush(b);
    Ok(())
}

/// Prepares buffer `b` for typing a prompt: insert state, where the modal schemes have one.
///
/// # Errors
///
/// [`CmdError::User`] when the state cannot be entered.
pub(crate) fn type_in(cx: &mut Cx<'_>, b: BufferId) -> CmdResult {
    let ed = cx.editor();
    if let Some(insert) = modal::state::named(ed, modal::state::INSERT)
        && modal::current(ed, b) != Some(insert)
    {
        modal::enter(cx, b, insert).map_err(|err| CmdError::user(err.to_string()))?;
    }
    Ok(())
}

/// Records `text` as the newest prompt sent to an agent of `kind`.
pub(crate) fn remember(ed: &mut Editor, kind: Arc<str>, text: &str) {
    let entries = composers(ed).history.entry(kind).or_default();
    entries.retain(|e| &**e != text);
    entries.push(Arc::from(text));
    if entries.len() > HISTORY {
        entries.remove(0);
    }
}

/// Whether `text` is among the prompts sent to agents of `kind`.
pub(crate) fn remembers(ed: &Editor, kind: &str, text: &str) -> bool {
    ed.ext
        .get::<Composers>()
        .and_then(|composers| composers.history.get(kind))
        .is_some_and(|entries| entries.iter().any(|e| &**e == text))
}

/// Where the user writes in buffer `b` and for which kind of agent: all of a composer, or the prompt at the
/// end of a thread buffer.
///
/// # Errors
///
/// [`CmdError::User`] in any other buffer, or when a composer's session is gone.
fn writing(ed: &mut Editor, b: BufferId) -> Result<(Range<Pos>, Arc<str>), CmdError> {
    ed.flush(b);
    let end = ed.buffers.get(b).map_or(0, |buffer| buffer.text().len());
    if let Some(kind) = acp::buffer::thread(ed, b).map(|thread| Arc::clone(&thread.kind)) {
        let start = acp::buffer::prompt_start(ed, b).unwrap_or(end);
        return Ok((start..end, kind));
    }
    let composer = composer_of(ed, b).ok_or_else(|| CmdError::user("Not in an agent's prompt"))?;
    let session = hub::session_ref(ed, composer.session).ok_or_else(hub::gone)?;
    Ok((0..end, Arc::clone(&session.kind)))
}

/// Check the entire draft before sending it or discarding attachments.
pub(crate) fn check_clear(ed: &mut Editor, b: BufferId) -> CmdResult {
    let (range, _) = writing(ed, b)?;
    readonly::user_range(ed, b, &range).map_err(|err| CmdError::user(err.to_string()))
}

/// Replaces what the user wrote in buffer `b` with `text`.
pub(crate) fn rewrite(cx: &mut Cx<'_>, b: BufferId, text: &str) -> CmdResult {
    let (at, _) = writing(cx.editor(), b)?;
    cx.edit(b)
        .and_then(|mut tx| tx.replace(at, text))
        .map_err(|err| CmdError::user(err.to_string()))?;
    cx.editor().flush(b);
    Ok(())
}

fn has_history_draft(buf: &Buffer) -> bool {
    draft::prompt(buf).is_some_and(|p| p.walk.is_some())
        || buf
            .ext
            .get::<Recovered>()
            .is_some_and(|local| !local.0.is_empty())
}

/// A recovered scratch buffer has no prompt history. Keep each distinct prompt as its own paragraph.
fn unsent_text(buf: &Buffer) -> ned_text::Text {
    let text = buf.text();
    if !has_history_draft(buf) {
        return text.clone();
    }
    let current = Draft {
        text: text.slice(0..text.len()).to_string(),
        ..Draft::default()
    };
    let (mut original, mut local) = draft::unsent(buf, current);
    local.0.retain(|edited| edited.text != original.text);
    for edited in local.0 {
        if !original.text.is_empty() {
            original.text.push_str("\n\n");
        }
        original.text.push_str(&edited.text);
    }
    ned_text::Text::from(original.text.as_str())
}

fn show_draft(
    cx: &mut Cx<'_>,
    b: BufferId,
    draft: Draft,
    walk: Option<Walk>,
    invoking: Option<ViewId>,
) -> CmdResult {
    commit_buffer(cx, b);
    rewrite(cx, b, &draft.text)?;
    // Explicit history navigation leaves the transcript, including any permission option.
    // Automatic returns only move cursors already in the prompt.
    let ed = cx.editor();
    let end = ed.buffers.get(b).ok_or_else(hub::gone)?.text().len();
    let start = acp::buffer::prompt_start(ed, b).unwrap_or(0);
    for (id, view) in ed.views.iter_mut().filter(|(_, v)| v.buffer == b) {
        if Some(id) == invoking || view.sels.primary().head >= start {
            view.sels = SelectionSet::new(end);
        }
    }
    commit_buffer(cx, b);
    if let Some(buf) = cx.editor().buffers.get_mut(b) {
        draft::begin(
            buf,
            draft::Prompt {
                walk,
                attached: draft.attached,
                returned: None,
            },
        );
    }
    if acp::buffer::thread(cx.editor(), b).is_some() {
        acp::status::refresh_thread(cx, b);
    }
    ned_core::session::record::changed(cx);
    Ok(())
}

pub(crate) fn restore_draft(cx: &mut Cx<'_>, b: BufferId, draft: Draft) -> CmdResult {
    show_draft(cx, b, draft, None, None)
}

pub(crate) fn give_back(cx: &mut Cx<'_>, b: BufferId, draft: Draft) -> CmdResult {
    let empty = draft.is_empty();
    restore_draft(cx, b, draft)?;
    if !empty {
        draft::mark_returned(cx, b);
    }
    Ok(())
}

/// Sending or discarding a recalled entry leaves the user's original draft intact.
pub(crate) fn clear(cx: &mut Cx<'_>, b: BufferId) -> CmdResult {
    let buf = cx.editor().buffers.get(b).ok_or_else(hub::gone)?;
    if let Some(mut walk) = draft::prompt(buf).and_then(|p| p.walk.clone()) {
        let mut local = buf.ext.get::<Recovered>().cloned().unwrap_or_default();
        walk.consume(&mut local);
        let original = walk.original(buf);
        give_back(cx, b, original)?;
        if let Some(buf) = cx.editor().buffers.get_mut(b) {
            buf.ext.insert(local);
        }
        return Ok(());
    }
    restore_draft(cx, b, Draft::default())
}

fn composer_of(ed: &Editor, b: BufferId) -> Option<ComposerOf> {
    ed.buffers.get(b)?.ext.get::<ComposerOf>().cloned()
}

pub(crate) fn pending_start(ed: &Editor, b: BufferId) -> Option<SessionId> {
    let c = ed.buffers.get(b)?.ext.get::<ComposerOf>()?;
    (!c.pending.is_empty() && first_prompt::starting(ed, c.session)).then_some(c.session)
}

/// Withdraw every unwritten version for this session, keeping the open draft.
pub(crate) fn withdraw(ed: &mut Editor, id: SessionId) -> bool {
    let Some(&b) = composers(ed).open.get(&id) else {
        return false;
    };
    composer_of(ed, b).is_some_and(|c| c.session == id && c.withdraw(ed))
}

fn this_composer(ed: &Editor, inv: &Invocation) -> Result<ComposerOf, CmdError> {
    composer_of(ed, inv.buffer).ok_or_else(|| CmdError::user("Not in an agent's prompt"))
}

/// Terminal prompts enter history on delivery. ACP threads also remember queued prompts.
async fn send_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    if inv.press.as_ref().is_some_and(|key| key.repeat)
        || core.update(|cx| draft::just_returned(cx, inv.buffer).is_some())?
    {
        return Ok(());
    }
    if core.read(|r| acp::buffer::thread(r.editor(), inv.buffer).is_some())? {
        return acp::prompt::send_typed(&core, &inv).await;
    }
    let cancel = CancelToken::detached();
    let (composer, text, version, kind, place, guard) = core.update(|cx| {
        commit_buffer(cx, inv.buffer);
        let ed = cx.editor();
        let composer = this_composer(ed, &inv)?;
        let b = ed.buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?;
        let version = b.version();
        if composer.pending.iter().any(|(v, _)| *v == version) {
            return Err(CmdError::Cancelled);
        }
        let text = b.text().slice(0..b.text().len()).to_string();
        if text.trim().is_empty() {
            return Err(CmdError::user("The prompt is empty"));
        }
        let kind = hub::session(ed, composer.session)
            .map(|s| s.kind)
            .ok_or_else(hub::gone)?;
        let buffer = inv.buffer;
        let id = composer.session;
        ed.buffers
            .get_mut(buffer)
            .and_then(|b| b.ext.get_mut::<ComposerOf>())
            .ok_or(CmdError::Cancelled)?
            .pending
            .push((version, cancel.clone()));
        let place = crate::git::Place::now(ed);
        let wait = first_prompt::watch_prompt(cx, &inv, id);
        let token = cancel.clone();
        let guard = EntryGuard::new(cx, move |cx| {
            if let Some(wait) = wait {
                waits::leave(cx, wait);
            }
            let ed = cx.editor();
            first_prompt::discard(ed, id, &token);
            if let Some(c) = ed
                .buffers
                .get_mut(buffer)
                .and_then(|b| b.ext.get_mut::<ComposerOf>())
            {
                c.pending.retain(|(_, t)| !t.same(&token));
            }
        });
        Ok((composer, text, version, kind, place, guard))
    })??;
    let text = text.trim_end();
    let id = composer.session;
    api::send_prompt(&core, id, text, None, None, cancel)
        .await
        .map_err(api::AgentError::cmd)?;
    drop(guard);
    core.update(|cx| {
        remember(cx.editor(), kind, text);
        let label = hub::name_of(cx.editor(), id).unwrap_or_default();
        // Closing the composer can itself select another window.
        let focused = place.questions.view == Some(inv.view)
            && place.questions.buffer == Some(inv.buffer)
            && place.undisturbed(cx.editor());
        let shown = if finish_send(cx, inv.buffer, id, version) && focused {
            context::show_recipient(cx, VisitFrom::Saved(composer.origin), id)
        } else {
            Ok(())
        };
        cx.editor().message_literal(match shown {
            Ok(()) => format!("→ {label}: prompt sent"),
            Err(err) => format!("→ {label}: prompt sent, but the agent could not be shown: {err}"),
        });
    })?;
    Ok(())
}

/// A later edit belongs to the user's draft. Leave the whole buffer and its undo history alone.
fn finish_send(cx: &mut Cx<'_>, b: BufferId, session: SessionId, version: Version) -> bool {
    commit_buffer(cx, b);
    let ed = cx.editor();
    if composers(ed).open.get(&session) != Some(&b)
        || ed.buffers.get(b).is_none_or(|buf| buf.version() != version)
        || composer_of(ed, b).is_none_or(|c| c.session != session || !c.pending.is_empty())
    {
        return false;
    }
    finish_entry(cx, b).is_ok()
}

// Sending and discarding consume only the displayed entry. The original may still be waiting.
fn finish_entry(cx: &mut Cx<'_>, b: BufferId) -> CmdResult {
    if cx.editor().buffers.get(b).is_some_and(has_history_draft) {
        clear(cx, b)?;
        if cx.editor().buffers.get(b).is_some_and(Buffer::unsaved_scratch) {
            return Ok(());
        }
    }
    close(cx, b);
    Ok(())
}

fn close(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    composers(ed).open.retain(|_, open| *open != b);
    ed.kill_buffer(b);
}

fn cancel_command(cx: &mut Cx<'_>, inv: &Invocation, _args: &ned_core::command::args::Args) -> CmdResult {
    cx.editor().flush(inv.buffer);
    // A refusal can return the draft between send and stop. Only a different
    // command after that return (such as choosing a mode) breaks the guard.
    if let Some(first) = draft::just_returned(cx, inv.buffer) {
        let ed = cx.editor();
        let last = ed.cmdloop.outside.last_since(first);
        if inv.press.as_ref().is_some_and(|key| key.repeat)
            || last.is_none_or(|cmd| cmd == inv.command || Some(cmd) == ed.reg.commands.id("agents.cancel"))
        {
            return Ok(());
        }
    }
    let ed = cx.editor();
    if acp::buffer::thread(ed, inv.buffer).is_some() {
        let start = acp::buffer::prompt_start(ed, inv.buffer).ok_or_else(hub::gone)?;
        let id = hub::session_in(ed, inv.buffer);
        let queued = id
            .and_then(|id| hub::acp_ref(ed, id))
            .is_some_and(|link| link.next.is_some());
        let empty = ed.buffers.get(inv.buffer).is_none_or(|b| b.text().len() == start)
            && context::attached(ed, inv.buffer).is_empty()
            && !context::attaching(ed, inv.buffer);
        check_clear(ed, inv.buffer)?;
        if context::attaching(ed, inv.buffer)
            && ed
                .buffers
                .get(inv.buffer)
                .and_then(draft::prompt)
                .is_some_and(|p| p.walk.is_some())
        {
            return Err(CmdError::user("A picture is still attaching"));
        }
        context::cancel_reads(ed, inv.buffer);
        let prompt = ed.buffers.get(inv.buffer).and_then(draft::prompt);
        if prompt.is_some_and(|p| p.walk.is_some() || !p.attached.is_empty()) {
            clear(cx, inv.buffer)?;
        } else {
            rewrite(cx, inv.buffer, "")?;
        }
        cx.editor().message(match (empty, queued) {
            (true, true) => "Draft empty. The prompt is still queued",
            (false, true) => "Draft discarded. The prompt is still queued",
            (true, false) => "Draft already empty",
            (false, false) => "Draft discarded",
        });
    } else {
        let composer = this_composer(ed, inv)?;
        composer.withdraw(ed);
        if composer.pending.iter().any(|(_, token)| !token.is_cancelled()) {
            return Err(CmdError::user(
                "The prompt is already being sent and cannot be discarded",
            ));
        }
        finish_entry(cx, inv.buffer)?;
        cx.editor().message("Prompt discarded");
    }
    Ok(())
}

pub(crate) fn showing_history(buffer: &Buffer, start: Pos) -> bool {
    let Some(walk) = draft::prompt(buffer).and_then(|p| p.walk.as_ref()) else {
        return false;
    };
    let entry = match &walk.entries[walk.index] {
        Entry::Local(draft) => draft.text.as_str(),
        Entry::Sent(text) => text.as_ref(),
    };
    let text = buffer.text();
    start + entry.len() == text.len() && text.slice(start..text.len()).to_cow() == entry
}

pub(crate) fn walk(cx: &mut Cx<'_>, inv: &Invocation, step: isize) -> CmdResult {
    let b = inv.buffer;
    let ed = cx.editor();
    let (at, kind) = writing(ed, b)?;
    let buf = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
    let previous = draft::prompt(buf).and_then(|p| p.walk.as_ref());
    // A written draft stays behind the walk and can still receive its picture there.
    // An empty prompt lends attachments to a recall, and a recall itself can be replaced.
    if context::attaching(ed, b) && (previous.is_some() || at.is_empty()) {
        return Err(CmdError::user("A picture is still attaching"));
    }
    let current = Draft {
        attached: if previous.is_some() || at.is_empty() {
            context::attached(ed, b).to_vec()
        } else {
            Vec::new()
        },
        text: buf.text().slice(at).to_string(),
    };
    let mut local = buf.ext.get::<Recovered>().cloned().unwrap_or_default();
    let (mut walk, next) = match previous {
        Some(previous) => {
            let mut walk = previous.clone();
            walk.leave(current, &mut local);
            (walk, previous.index.checked_add_signed(step))
        }
        None if step > 0 => (Walk::new(ed, &kind, current, &local, draft::owner(buf)), Some(0)),
        None => return Err(CmdError::user("End of history; no next item")),
    };
    let (walk, draft) = match next {
        Some(n) if n >= walk.entries.len() => {
            return Err(CmdError::user("Beginning of history; no preceding item"));
        }
        Some(n) => {
            walk.index = n;
            let entry = walk.visible();
            (Some(walk), entry)
        }
        None => (None, walk.original(buf)),
    };
    show_draft(cx, b, draft, walk, Some(inv.view))?;
    if let Some(buf) = cx.editor().buffers.get_mut(b) {
        buf.ext.insert(local);
    }
    Ok(())
}

async fn mention_path(core: &AsyncCx, inv: &Invocation, base: &Path) -> Result<PathBuf, CmdError> {
    let root = Box::pin(ned_core::project::root::find_root(core, base));
    let (project, asker) = look_up(core, inv, root).await?;
    let prompt = Arc::from("Mention file: ");
    if project.is_some() {
        let choice = session::pick_named_with(core, asker, "files", |spec| {
            spec.prompt = prompt;
            spec.require_match = true;
            spec.file_locations = false;
        })
        .await?;
        if let Choice::Candidate(candidate) = choice
            && let Some(Target::Location {
                file: FileRef::Path(path),
                ..
            }) = candidate.target
        {
            return Ok(path);
        }
        return Err(CmdError::Quit);
    }
    let spec = ArgSpec::File {
        prompt,
        must_exist: true,
        dir_only: false,
    };
    match prompt::ask(core, asker, &spec, None).await? {
        ArgValue::Path(path) => Ok(path),
        _ => Err(CmdError::Quit),
    }
}

/// Quitting the file prompt inserts a literal `@`.
async fn mention_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    // Transcript and status updates map the selections while the picker is open.
    // Explicit cursor motion or a different selection invalidates the destination.
    let cursors = |sels: &SelectionSet| (sels.generation(), sels.writes(), sels.region, sels.rect);
    let (session, base, node, targets) = core.update(|cx| {
        commit_buffer(cx, inv.buffer);
        let ed = cx.editor();
        ned_core::kill::destination(ed, &inv)?;
        let session = if let Some(start) = acp::buffer::prompt_start(ed, inv.buffer) {
            // Jump from the transcript only for a lone cursor. Keep every selection for validation.
            let sels = &ed.views[inv.view].sels;
            if sels.len() == 1 && !sels.region.is_active() && sels.primary().head < start {
                acp::prompt::go_to_in(cx, inv.buffer, [inv.view])?;
            }
            hub::session_in(cx.editor(), inv.buffer)
        } else {
            Some(this_composer(ed, &inv)?.session)
        };
        let ed = cx.editor();
        let (prompt, _) = writing(ed, inv.buffer)?;
        let sels = ops::checked_rectangles(ed, &inv)?;
        let targets = cursors(sels);
        let ranges: SmallVec<[_; 1]> = sels
            .as_slice()
            .iter()
            .map(|s| ops::active_region(sels, s).unwrap_or(s.head..s.head))
            .collect();
        for range in ranges {
            if range.start < prompt.start {
                return Err(CmdError::user("Select text within the prompt"));
            }
            readonly::user_range(ed, inv.buffer, &range).map_err(|err| CmdError::user(err.to_string()))?;
        }
        let node = ed
            .buffers
            .get(inv.buffer)
            .ok_or_else(hub::gone)?
            .history()
            .current();
        let base = session
            .and_then(|id| hub::cwd(ed, id))
            .or_else(|| ned_core::view::directory_of(ed, inv.view, inv.buffer))
            .ok_or_else(hub::gone)?;
        Ok::<_, CmdError>((session, base.to_owned(), node, targets))
    })??;
    let path = match mention_path(&core, &inv, &base).await {
        Ok(path) => Some(path),
        Err(CmdError::Quit) => None,
        Err(err) => return Err(err),
    };
    core.update(|cx| {
        let ed = cx.editor();
        ned_core::kill::destination(ed, &inv)?;
        writing(ed, inv.buffer)?;
        if ed
            .buffers
            .get(inv.buffer)
            .ok_or_else(hub::gone)?
            .history()
            .current()
            != node
            || ned_core::edit::open_tx::has_text_edits(ed, inv.buffer)
            || cursors(&ed.views[inv.view].sels) != targets
        {
            return Err(CmdError::Cancelled);
        }
        Ok(())
    })??;
    if let (Some(id), Some(path)) = (session, &path)
        && acp::images::picture(path)
        && core.read(|r| hub::acp_ref(r.editor(), id).is_some())?
    {
        let rel = core.read(|r| context::relative(path, hub::cwd(r.editor(), id)))??;
        let files = context::Context::Files(vec![(path.clone(), rel)]);
        return acp::images::attach(&core, id, files, &inv.cancel).await.map(drop);
    }
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        let text = match path {
            Some(path) => {
                let base = session
                    .and_then(|id| hub::cwd(ed, id))
                    .or_else(|| acp::buffer::thread(ed, inv.buffer).map(|t| t.cwd.as_path()));
                let rel = context::relative(&path, base)?;
                format!("{} ", context::at(&rel))
            }
            None => "@".to_owned(),
        };
        let text = ned_core::edit::repeat::replacement(cx, &inv, &text, 1)?;
        run_each_replacing(cx, &inv, |s| {
            s.insert(&text).map_err(|err| CmdError::user(err.to_string()))?;
            s.set_mark(None);
            Ok(())
        })?;
        ops::deactivate(cx.editor(), inv.view);
        Ok(())
    })?
}

fn take_request(ed: &mut Editor, caller: ned_base::CallerId, now: Instant) -> Option<(SessionId, Asked)> {
    let (session, term) = ned_api::server::identity::roles(ed)?.caller(caller)?;
    let id = session.or_else(|| crate::claude::session_of_terminal(ed, term?))?;
    let c = composers(ed);
    if let Some(old) = c.submitting.remove(&id) {
        old.cancel();
    }
    let asked = c.asked.remove(&id)?;
    (now <= asked.until).then_some((id, asked))
}

fn on_edit_session(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let Some(edit) = edit_session::session_of(ed, b) else {
        return Ok(Value::Nil);
    };
    let caller = edit.caller;
    let Some((session, asked)) = take_request(ed, caller, now) else {
        return Ok(Value::Nil);
    };
    composers(cx.editor()).prompts.insert(
        b,
        ClaudePrompt {
            session,
            before: asked.before,
            origin: asked.origin,
            submit: None,
        },
    );
    let Some(quote) = asked.quote else {
        return Ok(Value::Nil);
    };
    // After the visit has read the file, so the quote goes before what Claude wrote into it.
    cx.spawn(TaskScope::Detached, "agents.quote", move |core| {
        Box::pin(async move {
            let _ = core.update(|cx| {
                cx.editor().flush(b);
                if !edit_session::session_of(cx.editor(), b).is_some_and(|s| s.caller == caller) {
                    return;
                }
                if let Ok(mut tx) = cx.edit(b) {
                    let _ = tx.insert(0, &quote);
                }
            });
        })
    });
    Ok(Value::Nil)
}

fn finished(args: &[Value]) -> bool {
    args.iter().any(|v| match v {
        Value::Map(map) => matches!(map.get("finished"), Some(Value::Bool(true))),
        _ => false,
    })
}

/// A prefix asks for Enter once Claude shows this edit. A later prompt supersedes it.
fn on_edit_ended(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    let Some(prompt) = composers(cx.editor()).prompts.remove(&b) else {
        return Ok(Value::Nil);
    };
    if !finished(args) {
        return Ok(Value::Nil);
    }
    let session = prompt.session;
    if let Some(text) = prompt.submit {
        let cancel = CancelToken::detached();
        if let Some(old) = composers(cx.editor()).submitting.insert(session, cancel.clone()) {
            old.cancel();
        }
        cx.spawn(TaskScope::Detached, "agents.submit_prompt", move |core| {
            Box::pin(async move {
                let text = text.slice(0..text.len()).to_string();
                let sent = first_prompt::submit_edited(&core, session, &prompt.before, &text, &cancel).await;
                let _ = core.update(|cx| {
                    let submitting = &mut composers(cx.editor()).submitting;
                    if submitting
                        .get(&session)
                        .is_none_or(|current| !current.same(&cancel))
                    {
                        return;
                    }
                    submitting.remove(&session);
                    if let Err(err) = sent {
                        cx.editor()
                            .message(format!("The prompt was not submitted: {}", err.cmd()));
                    } else {
                        hub::touch(cx.editor(), session);
                    }
                });
            })
        });
    }
    context::focus_recipient(cx, prompt.origin, session);
    Ok(Value::Nil)
}

/// Clear any pending submission on a plain finish. A previous prefixed finish may have failed.
struct SubmitOnFinish;

impl InvocationObserver for SubmitOnFinish {
    fn begin(&self, cx: &mut Cx<'_>, inv: &Invocation, def: &CommandDef, _depth: usize) {
        if &*def.name != edit_session::FINISH {
            return;
        }
        let ed = cx.editor();
        ed.flush(inv.buffer);
        let text = ed.buffers.get(inv.buffer).map(|b| b.text().clone());
        if let Some(prompt) = ed
            .ext
            .get_mut::<Composers>()
            .and_then(|c| c.prompts.get_mut(&inv.buffer))
        {
            prompt.submit = text.filter(|_| inv.prefix != Prefix::None);
        }
    }

    fn end(&self, _: &mut Cx<'_>, _: &Invocation, _: &CommandDef, _: usize, _: &CmdResult) {}
}

/// A row keeps the agent label separate from the words shown to the user.
pub(crate) struct AgentChoice {
    pub(crate) kind: Arc<str>,
    pub(crate) terminal: bool,
    name: Arc<str>,
}

impl AgentChoice {
    pub(crate) fn new(kind: Arc<str>, terminal: bool) -> Self {
        Self {
            terminal,
            name: Arc::clone(&kind),
            kind,
        }
    }
}

/// Check both programs on the I/O pool. The ACP adapter can be installed without the terminal CLI.
pub(crate) async fn offered_agents(
    core: &AsyncCx,
    inv: &Invocation,
    dir: &Path,
    default: &Arc<str>,
    use_acp: &[Arc<str>],
    program: &str,
) -> Result<Vec<AgentChoice>, CmdError> {
    let services = core.services().clone();
    let (path, programs) = core.read(|r| {
        let ed = r.editor();
        let extra = ned_core::project::config::environment(ed, dir);
        let env = services.env.build(ChildContext::Agent, &extra);
        let path = ned_proc::env::var(&env, "PATH").map(OsStr::to_owned);
        let mut kinds = detect::labels(ed);
        kinds.extend_from_slice(use_acp);
        kinds.sort();
        kinds.dedup();
        kinds.sort_by_key(|kind| kind != default);
        let adapters = launch::Adapters::configured(ed);
        let programs = kinds
            .into_iter()
            .map(|kind| {
                let own = detect::label(ed, &kind).map(|_| {
                    hub::configured_executable(ed, &kind)
                        .unwrap_or_else(|| Arc::from(detect::executable(&kind)))
                });
                let custom = &kind == default && !program.trim().is_empty();
                let adapter = (!custom && launch::listed(use_acp, &kind, dir))
                    .then(|| adapters.get(ed, &kind))
                    .flatten()
                    .map(|adapter| launch::Lookup::new(core, ed, &kind, dir, &adapter));
                (kind, own, adapter, custom)
            })
            .collect::<Vec<_>>();
        (path, programs)
    })?;
    let cwd = dir.to_path_buf();
    let _search = RunningActivity::begin_for(
        core,
        "agents",
        "Looking for installed agents".into(),
        Some(&inv.cancel),
    )?;
    #[expect(clippy::disallowed_methods, reason = "looks for the programs on the I/O pool")]
    let offered = services
        .cpu
        .run(Prio::Io, inv.cancel.clone(), move |cancel| {
            let installed = |program: &str| find_program(OsStr::new(program), path.as_deref(), &cwd).is_ok();
            let mut rows = Vec::new();
            for (kind, own, adapter, custom) in programs {
                if cancel.is_cancelled() {
                    break;
                }
                let terminal = custom || own.as_deref().is_some_and(installed);
                let conversation = adapter.is_some_and(|lookup| lookup.offered(&cwd, &kind, terminal));
                if conversation || terminal {
                    rows.push(AgentChoice::new(Arc::clone(&kind), !conversation));
                }
                if conversation && terminal {
                    rows.push(AgentChoice {
                        name: format!("{kind} in a terminal").into(),
                        kind,
                        terminal: true,
                    });
                }
            }
            rows
        })
        .await?;
    inv.cancel.check()?;
    Ok(offered)
}

/// Ask with the first installed row as the default.
pub(crate) async fn choose_agent(
    core: &AsyncCx,
    inv: &Invocation,
    label: &str,
    mut offered: Vec<AgentChoice>,
) -> Result<AgentChoice, CmdError> {
    let Some(first) = offered.first() else {
        return Err(CmdError::user("No installed agents found"));
    };
    let default = Some(Arc::clone(&first.name));
    let rows = offered
        .iter()
        .map(|row| Candidate::new(Arc::clone(&row.name)))
        .collect();
    let prompt = format!("Agent ({label}): ");
    let index = pick_row_with_default(core, Asker::of(inv), &prompt, rows, default).await?;
    Ok(offered.swap_remove(index))
}

fn subscribe(reg: &mut Registrar<'_>) {
    let Some(mode) = ned_core::mode::named(reg.editor(), edit_session::MODE) else {
        return;
    };
    crate::subscribe_global(
        reg,
        EventKind::ModeEnabled(Some(mode)),
        BufferKinds::all(),
        on_edit_session,
    );
    crate::subscribe_global(
        reg,
        EventKind::Feature(Arc::from(edit_session::ENDED)),
        BufferKinds::all(),
        on_edit_ended,
    );
    reg.invocation_observer(Rc::new(SubmitOnFinish));
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let owner = reg.unit();
    reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(COMPOSER_MODE),
        kind: ModeKind::Minor { global: false },
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from(" Prompt")),
        keymap: ned_base::KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner,
        doc: Arc::from(
            "A prompt for an agent: \\<agent-composer>\\[composer.send] sends it, \\[composer.cancel] discards it, \\[composer.previous] and \\[composer.next] walk the history.",
        ),
    })?;
    subscribe(reg);
    let commands: [(&str, StaticPlace, &str, Handler); 6] = [
        (
            "agents.ask",
            StaticPlace::Anywhere,
            "Write a prompt for the current agent. Claude opens its prompt in the editor, other terminal agents use a composer and an ACP agent takes it at the end of its thread buffer. Finishing the prompt focuses the agent.",
            Handler::Async(|core, inv, _| Box::pin(ask_command(core, inv))),
        ),
        (
            "composer.send",
            StaticPlace::Modes(&["agent-composer"]),
            "Send the prompt in an agent's composer or ACP conversation. A terminal composer closes and focuses its agent. In ACP, you can send a picture without text. Use \\<agent-conversation>\\[edit.newline] for a line break.",
            Handler::Async(|core, inv, _| Box::pin(send_command(core, inv))),
        ),
        (
            "composer.cancel",
            StaticPlace::Modes(&["agent-composer"]),
            "Discard the draft in an agent's composer or ACP conversation. In ACP this also drops attachments. If the prompt is empty and nothing is attached, the same key stops the running turn.",
            Handler::Sync(cancel_command),
        ),
        (
            "composer.previous",
            StaticPlace::Modes(&["agent-composer"]),
            "Recall the previous prompt for this kind of agent in its composer or ACP conversation. In ACP, \\<agent-conversation>\\[agents.prompt_up] also works on the first line of an empty or unchanged recalled prompt unless a question is open.",
            Handler::Sync(|cx, inv, _| walk(cx, inv, 1)),
        ),
        (
            "composer.next",
            StaticPlace::Modes(&["agent-composer"]),
            "Recall the next prompt for this kind of agent in its composer or ACP conversation. On the last line of an empty or unchanged recalled prompt, \\<agent-conversation>\\[composer.next] also works in ACP.",
            Handler::Sync(|cx, inv, _| walk(cx, inv, -1)),
        ),
        (
            "composer.mention",
            StaticPlace::Modes(&["agent-composer"]),
            "In an agent's prompt, insert @path at each cursor or replace the selected text. Search the whole project when there is one. An ACP thread attaches pictures once. Quitting inserts @.",
            Handler::Async(|core, inv, _| Box::pin(mention_command(core, inv))),
        ),
    ];
    for (name, place, doc, handler) in commands {
        reg.command(CommandDef::at(place, name, doc, handler))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrypted_selections_do_not_prefill_prompts_or_agent_drafts() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let inv = first_prompt::tests::invocation(cx);
            let ed = cx.editor();
            let id = ed.create_buffer(
                BufferSpec::new("secret", BufferKind::Special)
                    .with_text(ned_text::Text::from("private"))
                    .with_flags(ned_core::buffer::BufferFlags::DECRYPTED),
            );
            ed.show_buffer(inv.view, id);
            let sels = &mut ed.views[inv.view].sels;
            sels.set(
                0,
                ned_text::Selection {
                    head: 7,
                    mark: Some(0),
                    goal: None,
                },
            );
            sels.set_region(ned_text::RegionState::Active);
            let inv = Invocation { buffer: id, ..inv };
            assert!(prompt::region_text(ed, inv.view).is_none());
            assert!(quoted_region(ed, &inv).is_err());
        });
    }

    #[test]
    fn a_prompt_cannot_quote_a_buffer_that_replaced_its_source() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let inv = first_prompt::tests::invocation(cx);
            let ed = cx.editor();
            let other = ed.create_buffer(
                BufferSpec::new("other", BufferKind::Scratch).with_text(ned_text::Text::from("private")),
            );
            ed.show_buffer(inv.view, other);
            let sels = &mut ed.views[inv.view].sels;
            sels.set(
                0,
                ned_text::Selection {
                    head: 7,
                    mark: Some(0),
                    goal: None,
                },
            );
            sels.set_region(ned_text::RegionState::Active);
            assert!(matches!(quoted_region(ed, &inv), Err(CmdError::Cancelled)));
        });
    }

    #[test]
    fn an_unsent_composer_needs_confirmation_and_recovers_as_scratch() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let session = hub::register_external(cx, "codex", "test", None);
            let origin = ned_core::list::target::selected_window(cx.editor()).unwrap();
            open_composer(cx, origin, session, "test", PathBuf::new(), None).unwrap();
            let b = composers(cx.editor()).open[&session];
            assert!(!cx.editor().buffers.get(b).unwrap().unsaved_scratch());
            cx.edit(b).unwrap().insert(0, "draft\n").unwrap();
            let ed = cx.editor();
            ed.flush(b);
            assert!(ed.buffers.get(b).unwrap().unsaved_scratch());
            assert!(ned_core::files::marks::unsaved(ed).contains(&b));
            let doc = ned_core::session::record::capture(ed).doc;
            let entry = doc.entry("prompt: test").unwrap();
            assert_eq!(entry.kind, ned_core::session::recipe::SCRATCH);
            assert_eq!(entry.data["text"], "draft\n");
        });
        h.keys("M-x buffer.kill_current RET");
        assert!(h.screen().contains("modified; kill anyway?"));
        h.keys("n");
        assert_eq!(h.buffer("prompt: test"), "draft\n");
    }

    #[test]
    fn recalling_a_prompt_recovers_only_the_original_and_unsent_edits() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let inv = h.update(|cx| {
            let session = hub::register_external(cx, "codex", "test", None);
            let origin = ned_core::list::target::selected_window(cx.editor()).unwrap();
            open_composer(cx, origin, session, "test", PathBuf::new(), None).unwrap();
            let inv = first_prompt::tests::invocation(cx);
            let b = inv.buffer;
            let kind = hub::session(cx.editor(), session).unwrap().kind;
            remember(cx.editor(), kind, "sent");
            walk(cx, &inv, 1).unwrap();
            assert!(!cx.editor().buffers.get(b).unwrap().unsaved_scratch());
            assert!(
                ned_core::session::record::capture(cx.editor())
                    .doc
                    .entry("prompt: test")
                    .is_none()
            );
            inv
        });
        let b = inv.buffer;
        assert!(h.published().rescue.load().modified().all(|s| s.id != b));
        h.update(|cx| {
            walk(cx, &inv, -1).unwrap();
            rewrite(cx, b, "draft").unwrap();
            walk(cx, &inv, 1).unwrap();
        });
        for (visible, expected) in [
            ("sent", "draft"),
            ("draft", "draft"),
            ("edited", "draft\n\nedited"),
            ("", "draft"),
        ] {
            h.update(|cx| {
                rewrite(cx, b, visible).unwrap();
                let ed = cx.editor();
                let doc = ned_core::session::record::capture(ed).doc;
                assert_eq!(doc.entry("prompt: test").unwrap().data["text"], expected);
                let notes = ned_core::files::recover::capture(ed);
                assert!(
                    notes.iter().any(
                        |n| n.name.as_ref() == "prompt: test" && n.text == ned_text::Text::from(expected)
                    )
                );
            });
            let index = h.published().rescue.load();
            let snap = index.modified().find(|s| s.id == b).expect("unsent prompt");
            assert_eq!(snap.text, ned_text::Text::from(visible));
            assert_eq!(snap.draft, Some(ned_text::Text::from(expected)));
        }
        h.keys("M-x buffer.kill_current RET");
        assert!(h.screen().contains("modified; kill anyway?"));
        h.keys("n");
        let saved = h.update(|cx| ned_core::session::record::capture(cx.editor()).doc);
        let mut restarted = ned_app::headless::Harness::new(Default::default()).expect("editor");
        restarted
            .run("restore", move |core| async move {
                ned_core::session::restore::restore(&core, &saved)
                    .await
                    .expect("restored");
            })
            .expect("restore");
        assert_eq!(restarted.buffer("prompt: test"), "draft");
    }

    #[test]
    fn delivery_keeps_edits_in_the_same_composer() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let (b, session, sent) = h.update(|cx| {
            let session = hub::register_external(cx, "codex", "test", None);
            let origin = ned_core::list::target::selected_window(cx.editor()).unwrap();
            open_composer(cx, origin, session, "test", PathBuf::new(), Some("ask")).unwrap();
            let b = composers(cx.editor()).open[&session];
            commit_buffer(cx, b);
            let sent = cx.editor().buffers.get(b).unwrap().version();
            (b, session, sent)
        });
        h.update(|cx| cx.edit(b).unwrap().insert(3, " next").unwrap());
        h.update(|cx| {
            cx.edit(b).unwrap().replace(1..2, "é").unwrap();
            assert!(!finish_send(cx, b, session, sent));
            assert_eq!(composers(cx.editor()).open[&session], b);
        });
        assert_eq!(h.buffer("prompt: test"), "aék next");
        h.update(|cx| {
            let version = cx.editor().buffers.get(b).unwrap().version();
            cx.edit(b).unwrap().insert(0, "new ").unwrap();
            assert!(
                !finish_send(cx, b, session, version),
                "the last edit was still open"
            );
        });
        assert_eq!(h.buffer("prompt: test"), "new aék next");
        h.update(|cx| {
            commit_buffer(cx, b);
            let version = cx.editor().buffers.get(b).unwrap().version();
            assert!(finish_send(cx, b, session, version));
            assert!(cx.editor().buffers.get(b).is_none());
        });
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn a_completed_send_leaves_the_keyboard_in_the_selected_file() {
        use first_prompt::tests::{invocation, recorded, recorder, report, terminals};

        let mut h = terminals();
        let spec = recorder(&h, manager::Placement::Hidden);
        let id = h.update(|cx| hub::start(cx, spec)).unwrap();
        assert_eq!(recorded(&mut h, ""), "");
        report(&mut h, id, AgentState::Idle);
        let edit = h.update(invocation);
        let send = h.update(|cx| {
            open_composer(cx, edit.view, id, "test", PathBuf::new(), Some("ask")).unwrap();
            invocation(cx)
        });
        assert!(h.run("send", move |core| send_command(core, send)).is_none());
        assert_eq!(recorded(&mut h, "ask"), "ask");
        h.update(|cx| ned_core::view::ops::select(cx.editor(), edit.view))
            .unwrap();
        h.advance(api::SUBMIT_DELAY);
        assert_eq!(recorded(&mut h, "\r"), "ask\r");
        assert_eq!(h.update(invocation).buffer, edit.buffer);
        h.update(|cx| hub::kill(cx, id)).unwrap();
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn cancelling_startup_withdraws_the_composer_send_but_keeps_the_draft() {
        use first_prompt::tests::{invocation, recorded, recorder, report, terminals};

        let mut h = terminals();
        let spec = recorder(&h, manager::Placement::Hidden);
        let id = h.update(|cx| hub::start(cx, spec)).unwrap();
        assert_eq!(recorded(&mut h, ""), "");
        report(&mut h, id, AgentState::Blocked);
        let send = h.update(|cx| {
            let view = invocation(cx).view;
            open_composer(cx, view, id, "test", PathBuf::new(), Some("keep")).unwrap();
            invocation(cx)
        });
        assert!(h.run("send", move |core| send_command(core, send)).is_none());
        h.update(|cx| hub::cancel(cx, id)).unwrap();
        report(&mut h, id, AgentState::Idle);
        assert_eq!(h.buffer("prompt: test"), "keep");
        let draft = h.update(invocation);
        assert!(h.update(|cx| this_composer(cx.editor(), &draft).unwrap().pending.is_empty()));
        assert_eq!(recorded(&mut h, ""), "");
        h.update(|cx| hub::kill(cx, id)).unwrap();
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn quit_can_withdraw_startup_enter_until_the_writer_claims_it() {
        use first_prompt::tests::{
            draw, hold_writer, invocation, recorded, recording_terminal, report, terminals,
        };

        for already_sent in [false, true] {
            let mut h = terminals();
            let (id, term) = recording_terminal(&mut h, "codex", AgentState::Blocked);
            let send = h.update(|cx| {
                let view = invocation(cx).view;
                open_composer(cx, view, id, "test", PathBuf::new(), Some("ask")).unwrap();
                invocation(cx)
            });
            let frame = send.frame;
            assert!(h.run("send", move |core| send_command(core, send)).is_none());
            report(&mut h, id, AgentState::Idle);
            assert_eq!(recorded(&mut h, "ask"), "ask");
            draw(&mut h, &term, "› ask");
            h.advance(api::SUBMIT_DELAY);
            let resume = hold_writer(&term);
            h.advance(api::SUBMIT_DELAY);
            if already_sent {
                resume.send(()).unwrap();
                assert_eq!(recorded(&mut h, "\r"), "ask\r");
                assert!(!h.update(|cx| waits::take(cx, frame)));
            } else {
                assert!(h.update(|cx| waits::take(cx, frame)));
                resume.send(()).unwrap();
                term.job_handle().unwrap().write("x".into()).unwrap();
                assert_eq!(recorded(&mut h, "x"), "askx");
                assert_eq!(h.buffer("prompt: test"), "ask");
            }
            h.update(|cx| hub::kill(cx, id)).unwrap();
        }
    }

    #[test]
    #[cfg_attr(not(feature = "ghostty"), ignore = "needs the terminal engine")]
    fn discard_withdraws_only_an_unwritten_prompt() {
        use first_prompt::tests::{invocation, recorded, recorder, report, terminals};

        let mut h = terminals();
        let spec = recorder(&h, manager::Placement::Hidden);
        let id = h.update(|cx| hub::start(cx, spec)).expect("agent");
        assert_eq!(recorded(&mut h, ""), "");
        report(&mut h, id, AgentState::Blocked);
        let compose = |cx: &mut Cx<'_>, text: &str| {
            let origin = invocation(cx).view;
            open_composer(cx, origin, id, "test", PathBuf::new(), Some(text)).unwrap();
            invocation(cx)
        };
        let first = h.update(|cx| compose(cx, "discard"));
        let send = first.clone();
        assert!(h.run("send", move |core| send_command(core, send)).is_none());
        let repeat = first.clone();
        assert!(matches!(
            h.run("send again", move |core| send_command(core, repeat)),
            Some(Err(CmdError::Cancelled))
        ));
        let mut ready = h.update(|cx| {
            let ready = first_prompt::hold(cx, id, first_prompt::Input::Ready).expect("still starting");
            cancel_command(cx, &first, &Default::default()).unwrap();
            assert!(cx.editor().buffers.get(first.buffer).is_none());
            ready
        });
        report(&mut h, id, AgentState::Idle);
        assert!(
            matches!(ready.try_recv(), Ok(Ok(_))),
            "the next request still runs"
        );

        let second = h.update(|cx| compose(cx, "keep"));
        let send = second.clone();
        assert!(h.run("send", move |core| send_command(core, send)).is_none());
        assert_eq!(recorded(&mut h, "keep"), "keep");
        h.update(|cx| {
            let err = cancel_command(cx, &second, &Default::default()).unwrap_err();
            assert!(err.to_string().contains("cannot be discarded"));
            assert!(cx.editor().buffers.get(second.buffer).is_some());
        });
        h.advance(api::SUBMIT_DELAY);
        assert_eq!(recorded(&mut h, "\r"), "keep\r");
        h.update(|cx| hub::kill(cx, id)).expect("stop");
    }

    #[test]
    fn only_the_editor_from_the_asked_agent_gets_the_quote() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let session = hub::register_external(cx, "claude", "one", None);
            let another = hub::register_external(cx, "claude", "two", None);
            let roles = cx
                .editor()
                .ext
                .get_or_default::<ned_api::server::identity::Roles>()
                .clone();
            let caller = roles.register_caller(Some(session), None);
            let other = roles.register_caller(Some(another), None);
            let job = roles.register_caller(None, None);
            let until = cx.services().clock.now() + ASK_WINDOW;
            let ed = cx.editor();
            composers(ed).asked.insert(
                session,
                Asked {
                    origin: ViewId::default(),
                    quote: Some("> selected".into()),
                    until,
                    before: String::new(),
                },
            );
            for id in [job.id(), other.id(), caller.id()] {
                let pending = take_request(ed, id, until).map(|(_, p)| p);
                assert_eq!(
                    pending.and_then(|p| p.quote).as_deref(),
                    (id == caller.id()).then_some("> selected")
                );
            }
        });
    }
}
