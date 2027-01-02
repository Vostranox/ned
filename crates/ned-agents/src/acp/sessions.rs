// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The thread buffer owns the native id so it survives reconnects, including terminal login.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_client_protocol_schema::v1::{
    Implementation, SessionConfigOptionCategory as Category, SessionId as NativeId, SessionInfo,
};
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use ned_acp::conn::{ConnConfig, DELTA_LIMITS, Delta, Deltas, EndReason, Ready};
use ned_acp::process::{self, AdapterSpec};
use ned_acp::sessions::{Continuation, ListClient, Open, can_reopen, local, valid_id};
use ned_base::{BufferId, CancelToken, ErrorKind, SessionId};
use ned_complete::session::{self as picker, SearchReport};
use ned_complete::source::{Candidate, CandidateBatch, CandidateSink};
use ned_core::command::{ArgValue, CmdResult, Invocation};
use ned_core::list::Target;
use ned_core::option::OptValue;
use ned_core::prompt::{Asker, ask_about_buffer};
use ned_core::session::recipe::{Restoring, text_field, value_from_json, value_to_json};
use ned_core::session::record;
use ned_core::session::restore::{defer_prefix, placeholders, prefix_loaded, recorded_prefix, supersede};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_git::checkpoint::CheckpointRef;
use ned_proc::{ChildContext, JobError, Owner};
use ned_rpc::Offload;
use ned_term::manager::Placement;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value as Json, json};

use super::draft::Unsent;
use super::options::{Change, Defaults, SettingValue};
use super::{buffer, input, launch, options, preferences, prompt, render, session, status};
use crate::git::Place;
use crate::live;
use crate::resume::{self, Resumable};
use crate::session::Surface;
use crate::{composer, hub};

/// A fresh conversation can inherit settings before the agent gives it an id.
#[derive(Default, PartialEq, Eq)]
struct Saved {
    id: Option<NativeId>,
    settings: Defaults,
    // Starting fresh inherits reported values, even when a reset retired the choices used for retry.
    model_and_effort: Defaults,
    stopped: bool,
    unavailable: bool,
    title: Option<Arc<str>>,
    review_base: Option<CheckpointRef>,
    /// The adapter can give the mode setting a different id or stop offering it on load.
    mode_key: Option<Arc<str>>,
    /// Retry only in this conversation. A new one inherits the confirmed settings.
    refused_mode: Option<(Arc<str>, SettingValue)>,
    /// The adapter reported this mode without a user setting request.
    verify_mode: bool,
}

impl Saved {
    fn remember(&mut self, change: Change) {
        if change.mode {
            self.refused_mode = None;
            if let Some(old) = self.mode_key.replace(Arc::clone(&change.key)) {
                self.settings.remove(&old);
            }
        }
        self.settings.insert(change.key, change.value);
    }
    fn from_record(id: &str, data: &Json) -> Result<Self, CmdError> {
        let settings = match data.get("settings") {
            Some(values) => Defaults::from_value(&value_from_json(values))
                .ok_or_else(|| CmdError::user("Invalid saved ACP settings"))?,
            None => Defaults::new(),
        };
        let mode_key = settings
            .get_key_value(text_field(data, "modeKey").unwrap_or("mode"))
            .map(|(key, _)| Arc::clone(key));
        let model_and_effort = match data.get("modelAndEffort") {
            Some(values) => Defaults::from_value(&value_from_json(values))
                .ok_or_else(|| CmdError::user("Invalid saved ACP settings"))?,
            // Older records only kept choices that should be restored on retry.
            None => settings
                .iter()
                .filter(|(key, _)| {
                    matches!(
                        ned_acp::conn::category_for_id(key),
                        Some(Category::Model | Category::ThoughtLevel)
                    )
                })
                .map(|(key, value)| (Arc::clone(key), value.clone()))
                .collect(),
        };
        let refused_mode = if let Some(mode) = data.get("refusedMode") {
            let invalid = || CmdError::user("Invalid saved ACP settings");
            let key = text_field(mode, "key").ok_or_else(invalid)?;
            let value = SettingValue::from_value(&value_from_json(&mode["value"])).ok_or_else(invalid)?;
            Some((Arc::from(key), value))
        } else {
            None
        };
        Ok(Self {
            id: Some(NativeId::new(id)),
            settings,
            model_and_effort,
            stopped: data["stopped"] == true || !valid_id(id),
            unavailable: data["unavailable"] == true,
            title: text_field(data, "title").map(buffer::first_line).map(Arc::from),
            review_base: text_field(data, "reviewBase").and_then(CheckpointRef::parse),
            mode_key,
            refused_mode,
            verify_mode: data["verifyMode"] == true,
        })
    }
}

fn saved(ed: &Editor, b: BufferId) -> Option<&Saved> {
    ed.buffers.get(b)?.ext.get::<Saved>()
}

fn saved_mut(ed: &mut Editor, id: SessionId) -> Option<&mut Saved> {
    let b = session::buffer_of(ed, id)?;
    ed.buffers.get_mut(b)?.ext.get_mut::<Saved>()
}

pub(crate) fn native(ed: &Editor, b: BufferId) -> Option<Arc<str>> {
    Some(Arc::clone(&saved(ed, b)?.id.as_ref()?.0))
}

fn review_key(ed: &Editor, id: SessionId, b: BufferId) -> Option<String> {
    let session = hub::checkpoint_key(ed, id)?;
    let cwd = ned_platform::fs::rescue_format::path_field(&buffer::thread(ed, b)?.cwd);
    Some(format!("{session}/{cwd}"))
}

pub(crate) fn review_base(cx: &mut Cx<'_>, id: SessionId, b: BufferId) -> Option<CheckpointRef> {
    let key = review_key(cx.editor(), id, b)?;
    let recent = preferences::review_base(&cx.services().store, &key);
    let ed = cx.editor();
    let record = saved(ed, b)?;
    let base = recent
        .into_iter()
        .chain(record.review_base.clone())
        .find(|at| crate::review::checkpoint::owns(ed, id, at))?;
    saved_mut(ed, id)?.review_base = Some(base.clone());
    Some(base)
}

pub(crate) fn remember_review_base(cx: &mut Cx<'_>, id: SessionId, at: &CheckpointRef) {
    let ed = cx.editor();
    if let Some(b) = session::buffer_of(ed, id)
        && native(ed, b).is_some()
        && let Some(key) = review_key(ed, id, b)
        && let Some(saved) = saved_mut(ed, id)
    {
        saved.review_base = Some(at.clone());
        preferences::remember_review(&cx.services().store, key, at);
        record::changed(cx);
    }
}

pub(super) fn title(ed: &Editor, id: SessionId) -> Option<Arc<str>> {
    saved(ed, session::buffer_of(ed, id)?)?.title.clone()
}

pub(super) fn remember_title(ed: &mut Editor, id: SessionId, title: Option<Arc<str>>) {
    if let Some(saved) = saved_mut(ed, id) {
        saved.title = title;
    }
}

pub(super) fn set_stopped(ed: &mut Editor, id: SessionId, stopped: bool) {
    if let Some(saved) = saved_mut(ed, id) {
        saved.stopped = stopped;
        if !stopped {
            saved.unavailable = false;
        }
    }
}

pub(super) fn unavailable(ed: &mut Editor, id: SessionId) {
    if let Some(saved) = saved_mut(ed, id) {
        saved.unavailable = true;
    }
}

/// A model change can reset or remove dependent settings. Never silently forget a requested mode.
pub(super) fn reconcile(ed: &mut Editor, id: SessionId, current: &Defaults) {
    if let Some(saved) = saved_mut(ed, id) {
        saved
            .settings
            .retain(|key, value| saved.mode_key.as_ref() == Some(key) || current.get(key) == Some(&*value));
    }
}

/// A stopped thread loses the live adapter's option categories and current values.
pub(super) fn snapshot_model_and_effort(cx: &mut Cx<'_>, id: SessionId) {
    let ed = cx.editor();
    let Some(ready) = hub::acp_ref(ed, id).and_then(|link| link.ready.as_ref()) else {
        return;
    };
    let values = options::conversation_settings(ready)
        .filter(|change| !change.mode)
        .map(|change| (change.key, change.value))
        .collect();
    if let Some(saved) = saved_mut(ed, id)
        && saved.model_and_effort != values
    {
        saved.model_and_effort = values;
        record::changed(cx);
    }
}

pub(super) fn open(ed: &Editor, id: SessionId, settings: &mut Defaults) -> Open {
    let Some(saved) = session::buffer_of(ed, id).and_then(|b| saved(ed, b)) else {
        return Open::New;
    };
    if let Some(native) = &saved.id {
        settings.clone_from(&saved.settings);
        if let Some((key, value)) = &saved.refused_mode {
            if let Some(confirmed) = &saved.mode_key {
                settings.remove(confirmed);
            }
            settings.insert(key.clone(), value.clone());
        }
        Open::Saved(native.clone())
    } else {
        settings.extend(saved.settings.clone());
        Open::New
    }
}

pub(super) fn remember(cx: &mut Cx<'_>, id: SessionId, change: Change) {
    if change.mode
        && let Some(link) = hub::acp_link(cx.editor(), id)
    {
        link.mode_warning = None;
        if link.phase == session::Phase::Ready {
            if let Some(saved) = saved_mut(cx.editor(), id) {
                saved.verify_mode = false;
            }
            preferences::remember(cx, id, preferences::Preference::Mode, &change);
        }
    }
    if let Some(saved) = saved_mut(cx.editor(), id) {
        saved.remember(change);
    }
    record::changed(cx);
}

pub(super) fn reported_mode(cx: &mut Cx<'_>, id: SessionId, change: Change) {
    let verify = preferences::reported_mode(cx, id, &change);
    if let Some(saved) = saved_mut(cx.editor(), id) {
        saved.verify_mode = verify;
        saved.remember(change);
    }
    record::changed(cx);
}

pub(super) fn verify_mode(ed: &Editor, id: SessionId) -> bool {
    session::buffer_of(ed, id)
        .and_then(|b| saved(ed, b))
        .is_some_and(|s| s.verify_mode)
}

pub(super) fn mode_key(ed: &Editor, id: SessionId) -> Option<Arc<str>> {
    let saved = saved(ed, session::buffer_of(ed, id)?)?;
    saved
        .refused_mode
        .as_ref()
        .map(|(key, _)| key)
        .or(saved.mode_key.as_ref())
        .cloned()
}

pub(super) fn refused_mode(cx: &mut Cx<'_>, id: SessionId, key: &str, value: &SettingValue) {
    let ed = cx.editor();
    let chosen = hub::acp_ref(ed, id).is_some_and(|link| link.phase == session::Phase::Ready);
    if let Some(saved) = saved_mut(ed, id) {
        saved.refused_mode = Some((Arc::from(key), value.clone()));
        if chosen {
            saved.verify_mode = false;
        }
        if !saved.verify_mode {
            preferences::refused_mode(cx, id, key, value);
        }
    }
}

pub(super) fn forget_mode(cx: &mut Cx<'_>, id: SessionId) {
    preferences::forget_mode(cx, id);
    let ed = cx.editor();
    if let Some(saved) = saved_mut(ed, id) {
        saved.refused_mode = None;
        saved.verify_mode = false;
        if let Some(key) = saved.mode_key.take() {
            saved.settings.remove(&key);
        }
    }
    if let Some(link) = hub::acp_link(ed, id) {
        link.mode_warning = None;
    }
}

/// Install replayed history before any live updates or queued prompt.
pub(super) fn ready(
    cx: &mut Cx<'_>,
    id: SessionId,
    ready: &mut Ready,
    replay: Option<render::Replay>,
) -> Option<()> {
    let ed = cx.editor();
    let b = session::buffer_of(ed, id)?;
    let reopening = native(ed, b).is_some();
    let link = hub::acp_ref(ed, id)?;
    let title = link.title.clone();
    if link
        .started
        .as_ref()
        .is_some_and(|start| can_reopen(&start.capabilities))
        && !reopening
        && let Some(buffer) = ed.buffers.get_mut(b)
    {
        let saved = buffer.ext.get_or_default::<Saved>();
        saved.id = Some(ready.session_id.clone());
        saved.title = title;
    }
    record::changed(cx);
    if let Some(replay) = replay {
        replay.install(cx, b, id)?;
    } else if reopening {
        super::reply::reconnect(cx, id, b, ready.history.take().is_some());
    }
    prefix_loaded(cx.editor(), b);
    hub::acp_opened(cx, id, &ready.session_id.0, reopening);
    Some(())
}

/// Even an empty stopped thread must supersede the earlier live recording.
pub(crate) fn save(ed: &Editor, b: BufferId) -> Option<Json> {
    let thread = buffer::thread(ed, b)?;
    let saved = saved(ed, b).filter(|s| s.id.is_some());
    let work = Unsent::capture(ed, b)?;
    if saved.is_none() && work.is_empty() {
        return None;
    }
    let mut data = work.encode();
    data["acp"] = json!(&*thread.kind);
    data["cwd"] = json!(thread.cwd.to_str()?);
    data["project"] = json!(thread.project.as_deref().and_then(Path::to_str));
    data["stopped"] = json!(saved.is_none_or(|s| s.stopped));
    if let Some(saved) = saved {
        data["sessionId"] = json!(saved.id);
        data["settings"] = value_to_json(&saved.settings.to_value());
        data["modelAndEffort"] = value_to_json(&saved.model_and_effort.to_value());
        data["modeKey"] = json!(saved.mode_key.as_deref());
        if saved.verify_mode {
            data["verifyMode"] = json!(true);
        }
        if let Some((key, value)) = &saved.refused_mode {
            data["refusedMode"] = json!({"key": key.as_ref(), "value": value_to_json(&value.to_value())});
        }
        data["unavailable"] = json!(saved.unavailable);
        data["title"] = json!(saved.title.as_deref());
        if let Some(base) = &saved.review_base {
            data["reviewBase"] = json!(base.refname());
        }
    }
    let (start, line) = draft_position(ed, b)?;
    data["draftStart"] = json!(start);
    data["draftLine"] = json!(line);
    Some(data)
}

/// Never take a program, arguments or environment from a saved session.
pub(crate) async fn restore(core: &AsyncCx, what: &Restoring, wanted: bool) -> Result<BufferId, CmdError> {
    let invalid = || CmdError::user("Invalid saved ACP conversation");
    let field = |key| text_field(&what.data, key).ok_or_else(invalid);
    let kind = field("acp")?;
    let cwd = PathBuf::from(field("cwd")?);
    if kind.is_empty() || kind.chars().any(char::is_control) || !local(&cwd) {
        return Err(invalid());
    }
    let work = Unsent::decode(&what.data)?;
    let native = text_field(&what.data, "sessionId");
    if native.is_none() && work.is_empty() {
        return Err(invalid());
    }
    let thread = buffer::Thread {
        kind: Arc::from(kind),
        cwd,
        project: text_field(&what.data, "project")
            .map(PathBuf::from)
            .filter(|dir| local(dir)),
    };
    let live = |ed: &Editor| resume::running(ed, kind, native?).map(|(_, b)| b);
    let mut start_error = None;
    let connection = if wanted
        && native.is_some_and(valid_id)
        && what.data["stopped"] != true
        && what.data["unavailable"] != true
        && core.read(|r| live(r.editor()).is_none())?
        && let Some(asker) = Asker::for_task(core, what.cancel.clone())?
    {
        // A missing custom adapter or an unanswered trust question must leave the draft editable.
        match prepare(core, asker, &thread, false).await {
            Err(CmdError::Cancelled | CmdError::Quit) => None,
            Err(CmdError::User(reason) | CmdError::UserLiteral(reason)) => {
                start_error = Some(reason.to_string());
                None
            }
            result => result?,
        }
    } else {
        None
    };
    what.cancel.check()?;
    core.update(|cx| {
        let live = live(cx.editor());
        // Never transplant an ACP draft into a terminal or a different checkout.
        if let Some(b) = live
            && buffer::thread(cx.editor(), b).is_some_and(|other| other.cwd == thread.cwd)
        {
            let ed = cx.editor();
            ed.flush(b);
            let current = Unsent::capture(ed, b).ok_or_else(hub::gone)?;
            if work.is_empty() || current == work || current.is_empty() {
                if let Some(settings) = what.data.get("settings")
                    && saved(ed, b).is_some_and(|s| value_to_json(&s.settings.to_value()) != *settings)
                {
                    ed.message("Kept the running agent's settings");
                }
                if current.is_empty() && !work.is_empty() {
                    work.restore(cx, b)?;
                }
                return reuse(cx.editor(), what, b);
            }
        }
        let mut record = native.map(|id| Saved::from_record(id, &what.data)).transpose()?;
        if live.is_some()
            && let Some(record) = &mut record
        {
            record.stopped = true;
        }
        if (live.is_some() || connection.is_none())
            && let Some(b) = stopped_copy(cx.editor(), &what.name, &thread, record.as_ref(), &work)
        {
            return reuse(cx.editor(), what, b);
        }
        let b = create(cx, thread, record, work)?;
        // Taking the name also installs the saved windows, overriding the default prompt position.
        let _ = prompt::go_to(cx, b);
        defer_windows(cx.editor(), b, &what.data);
        what.take_terminal_name(cx.editor(), b);
        if let Some(other) = live {
            status::stopped(cx, b, None, None);
            if buffer::thread(cx.editor(), other).is_none() {
                already_running(cx.editor(), other);
            } else {
                cx.editor()
                    .message("The running agent has another draft. Restored the saved draft separately");
            }
        } else if native.is_some_and(|id| !valid_id(id)) {
            buffer::note(cx, b, "Invalid saved ACP conversation");
        } else if what.data["unavailable"] == true {
            buffer::note(cx, b, &EndReason::MissingSession.to_string());
        } else if let Some(connection) = connection {
            connect(cx, b, connection);
        } else {
            status::stopped(cx, b, start_error, None);
        }
        Ok(b)
    })?
}

// An earlier restore can promote a queued prompt or stop a conflicting copy, changing the snapshot.
fn stopped_copy(
    ed: &mut Editor,
    name: &str,
    thread: &buffer::Thread,
    record: Option<&Saved>,
    work: &Unsent,
) -> Option<BufferId> {
    let candidates: Vec<_> = ed
        .buffers
        .iter()
        .filter_map(|(b, buf)| {
            (buffer::thread(ed, b) == Some(thread)
                && saved(ed, b) == record
                && (record.is_some() || buf.name().as_ref() == name)
                && hub::session_in(ed, b).is_none())
            .then_some(b)
        })
        .collect();
    candidates.into_iter().find(|&b| {
        ed.flush(b);
        Unsent::capture(ed, b).as_ref() == Some(work)
    })
}

fn draft_position(ed: &Editor, b: BufferId) -> Option<(usize, u32)> {
    let (_, start) = buffer::boundaries(ed, b)?;
    let buf = ed.buffers.get(b)?;
    Some(recorded_prefix(buf).unwrap_or_else(|| (start, buf.text().line_of(start))))
}

fn saved_position(data: &Json) -> (usize, u32) {
    let start = data["draftStart"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(usize::MAX);
    let line = data["draftLine"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(u32::MAX);
    (start, line)
}

fn reuse(ed: &mut Editor, what: &Restoring, b: BufferId) -> Result<BufferId, CmdError> {
    ed.flush(b);
    let position = draft_position(ed, b).ok_or_else(hub::gone)?;
    what.rebase_tail(ed, saved_position(&what.data), position);
    Ok(b)
}

fn defer_windows(ed: &mut Editor, b: BufferId, data: &Json) {
    if let Some(anchor) = buffer::prompt_anchor(ed, b) {
        defer_prefix(ed, b, saved_position(data), anchor);
    }
}

/// Restoring a session requires the same folder and project trust checks as starting one.
async fn prepare(
    core: &AsyncCx,
    asker: Asker,
    thread: &buffer::Thread,
    interactive: bool,
) -> Result<Option<session::Prepared>, CmdError> {
    // An existing ACP thread stays on ACP even if new sessions default to a terminal.
    let adapter = core.read(|r| launch::adapter(r.editor(), &thread.kind))??;
    let Some(choice) = launch::for_start(
        core,
        &thread.kind,
        &thread.cwd,
        adapter,
        &asker.cancel,
        interactive,
        core.read(|r| Place::now(r.editor()))?,
    )
    .await?
    else {
        return Ok(None);
    };
    session::prepare(core, asker, choice, &thread.kind, &thread.cwd).await
}

fn create(
    cx: &mut Cx<'_>,
    thread: buffer::Thread,
    record: Option<Saved>,
    work: Unsent,
) -> Result<BufferId, CmdError> {
    let b = buffer::create(cx, thread)?;
    if let Some(record) = record
        && let Some(buffer) = cx.editor().buffers.get_mut(b)
    {
        buffer.ext.insert(record);
    }
    if !work.is_empty() {
        work.restore(cx, b).inspect_err(|_| cx.editor().kill_buffer(b))?;
    }
    Ok(b)
}

/// Once the buffer holds a draft, even a failed start must leave it in place.
fn connect(cx: &mut Cx<'_>, b: BufferId, connection: session::Prepared) {
    if let Err(err) = session::launch(cx, b, connection) {
        buffer::note(cx, b, &err.to_string());
        status::stopped(cx, b, None, None);
    }
}

pub(super) fn retry_hint(ed: &Editor, b: BufferId) -> Option<&'static str> {
    match saved(ed, b).filter(|s| s.id.is_some()) {
        Some(s) if s.unavailable => None,
        Some(_) => Some(r"Reconnect: \[agents.acp_retry]"),
        None => Some(r"Retry (new session): \[agents.acp_retry]"),
    }
}

pub(crate) fn running(ed: &Editor, b: BufferId) -> bool {
    hub::session_in(ed, b)
        .and_then(|id| hub::acp_ref(ed, id))
        .is_some_and(|link| link.phase != session::Phase::Ended)
}

pub(crate) fn busy(ed: &Editor, id: SessionId) -> bool {
    hub::acp_ref(ed, id).is_some_and(|link| match link.phase {
        session::Phase::Ended => false,
        session::Phase::Ready => {
            link.turn.is_some() || !link.forms.is_empty() || link.changing.is_some() || link.next.is_some()
        }
        _ => true,
    })
}

pub(super) async fn new_conversation(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    start_fresh(core, inv, None).await
}

/// Only submitting a local slash command consumes the prompt. The named command keeps any draft.
pub(super) async fn start_fresh(core: &AsyncCx, inv: &Invocation, submitted: Option<&str>) -> CmdResult {
    let b = inv.buffer;
    let (thread, old, draft, ask) = core.update(|cx| {
        let ed = cx.editor();
        let thread = buffer::thread(ed, b)
            .cloned()
            .ok_or_else(|| CmdError::user("Start a new conversation in an ACP buffer"))?;
        let old = hub::session_in(ed, b);
        let draft = buffer::prompt(ed, b).ok_or_else(hub::gone)?;
        Ok::<_, CmdError>((thread, old, draft, old.is_some_and(|id| busy(ed, id))))
    })??;
    if ask && ask_about_buffer(core, Asker::of(inv), b, hub::kill_question).await? != ArgValue::Bool(true) {
        return Ok(());
    }
    let Some(connection) = prepare(core, Asker::of(inv), &thread, true).await? else {
        return Ok(());
    };
    core.update(|cx| {
        let ed = cx.editor();
        if hub::session_in(ed, b) != old
            || !ask && old.is_some_and(|id| busy(ed, id))
            || buffer::prompt(ed, b).as_ref() != Some(&draft)
            || submitted.is_some_and(|text| {
                text != draft
                    || super::commands::local(ed, b, text.trim()) != Some(super::commands::Local::Fresh)
            })
        {
            return Err(CmdError::user("The conversation changed. Try again."));
        }
        let mut fresh = Saved::default();
        if let Some(ready) = old.and_then(|id| hub::acp_ref(ed, id)?.ready.as_ref()) {
            for change in options::conversation_settings(ready) {
                fresh.remember(change);
            }
        } else if let Some(previous) = saved(ed, b) {
            fresh.settings.clone_from(&previous.model_and_effort);
            if let Some(key) = &previous.mode_key
                && let Some(value) = previous.settings.get(key)
            {
                fresh.mode_key = Some(Arc::clone(key));
                fresh.settings.insert(Arc::clone(key), value.clone());
            }
        }
        if crate::context::attaching(ed, b) {
            return Err(CmdError::user("A picture is still attaching"));
        }
        if submitted.is_some() {
            composer::clear(cx, b)?;
        }
        if let Some(id) = old {
            if let Some(next) = super::checkpoint::withdraw(cx, id) {
                prompt::dropped(cx, id, next, "the session ended");
            }
            prompt::drop_next(cx, id, "the session ended");
            hub::ended(cx, id, None);
        }
        let ed = cx.editor();
        ed.buffers.get_mut(b).ok_or_else(hub::gone)?.ext.insert(fresh);
        input::clear_status(ed, b);
        render::clear(cx, b);
        buffer::set_status(cx, b, "");
        prompt::go_to(cx, b)?;
        connect(cx, b, connection);
        Ok(())
    })?
}

/// Reconnect in place. The old connection can go, but the native id and the prompt belong to the buffer.
pub(super) async fn retry(core: &AsyncCx, inv: &Invocation, b: BufferId) -> CmdResult {
    let origin = core.update(|cx| Place::source(cx.editor(), inv))?;
    let visit_active = |cx: &mut Cx<'_>, place: Option<Place>| -> Result<bool, CmdError> {
        let ed = cx.editor();
        let Some(native) = native(ed, b) else {
            return Ok(false);
        };
        if !valid_id(&native) {
            return Err(CmdError::user("Invalid saved ACP conversation"));
        }
        let thread = buffer::thread(ed, b).ok_or_else(hub::gone)?;
        if let Some((_, other)) = resume::running(ed, &thread.kind, &native)
            && other != b
        {
            ed.flush(b);
            if Unsent::capture(ed, b).is_some_and(|work| !work.is_empty()) {
                return Err(CmdError::user("This conversation is running in another buffer"));
            }
            if origin.is_some() && place.is_none_or(|p| p.undisturbed(ed)) && Place::source(ed, inv) == origin
            {
                live::visit(cx, inv.frame, other)?;
            }
            already_running(cx.editor(), other);
            return Ok(true);
        }
        Ok(false)
    };
    if core.update(|cx| visit_active(cx, None))?? {
        return Ok(());
    }
    let thread = core.read(|r| {
        let ed = r.editor();
        if running(ed, b) {
            return Err(CmdError::user("The agent is still running"));
        }
        buffer::thread(ed, b)
            .cloned()
            .ok_or_else(|| CmdError::user("This buffer is no ACP thread"))
    })??;
    let Some(connection) = prepare(core, Asker::of(inv), &thread, true).await? else {
        return Ok(());
    };
    core.update(|cx| {
        // Another window could have reconnected while the folder question was open.
        if running(cx.editor(), b) || visit_active(cx, Some(connection.place))? {
            return Ok(());
        }
        if let Some(old) = hub::session_in(cx.editor(), b) {
            hub::ended(cx, old, None);
        }
        session::launch(cx, b, connection).map(drop)
    })?
}

pub(super) fn adapter_spec(
    ed: &Editor,
    kind: &str,
    cwd: &Path,
    adapter: &launch::Adapter,
    owner: Owner,
) -> AdapterSpec {
    AdapterSpec {
        program: (&*adapter.command).into(),
        args: adapter.args.iter().map(|arg| (&**arg).into()).collect(),
        env: session::environment(ed, cwd, adapter),
        cwd: cwd.to_path_buf(),
        label: format!("acp {kind}"),
        owner,
    }
}

#[derive(Clone)]
pub(crate) struct More {
    pub(crate) kind: Arc<str>,
    pub(crate) next: Arc<Continuation>,
}

/// List from home so opening the picker cannot launch adapters in the current project.
/// Closing the picker drops all adapter handles.
pub(crate) async fn list(
    core: &AsyncCx,
    mut kinds: Vec<Arc<str>>,
    next: Option<Arc<Continuation>>,
    sink: &CandidateSink,
    cancel: &CancelToken,
) -> bool {
    let env = core.services().env.build(ChildContext::Job, &[]);
    let Some(home) = ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(|name| ned_proc::env::var(&env, name))
        .map(PathBuf::from)
        .find(|dir| local(dir))
    else {
        return false;
    };
    kinds.sort();
    kinds.dedup();
    let Ok(adapters) = core.read(|r| launch::Adapters::configured(r.editor())) else {
        return false;
    };
    let mut listings: FuturesUnordered<_> = kinds
        .iter()
        .map(|kind| list_agent(core, kind, &home, &adapters, next.clone(), sink, cancel))
        .collect();
    let mut any = false;
    let mut failures = Vec::new();
    while let Some(result) = listings.next().await {
        match result {
            Ok(found) => any |= found,
            Err(why) => {
                // All adapters share the picker's one error line.
                failures.push(why);
                picker::report(
                    &core.services().core,
                    cancel,
                    SearchReport::Failed(failures.join(" · ")),
                );
            }
        }
    }
    any || !failures.is_empty()
}

async fn list_agent(
    core: &AsyncCx,
    kind: &Arc<str>,
    cwd: &Path,
    adapters: &launch::Adapters,
    next: Option<Arc<Continuation>>,
    sink: &CandidateSink,
    cancel: &CancelToken,
) -> Result<bool, String> {
    let services = core.services();
    let failed = |why: &str| {
        let why = buffer::first_line(why);
        format!("{}: {why}", buffer::shown(kind))
    };
    let Ok(adapter) = core.read(|r| adapters.require(r.editor(), kind)) else {
        return Ok(false);
    };
    let adapter = adapter.map_err(|err| failed(&err.to_string()))?;
    let Ok(Some(adapter)) = launch::resolve(
        core,
        kind,
        cwd,
        adapter,
        cancel,
        super::installer::Purpose::Installed,
    )
    .await
    else {
        return Ok(false);
    };
    let Ok(spec) = core.read(|r| adapter_spec(r.editor(), kind, cwd, &adapter, Owner::Feature("acp"))) else {
        return Ok(false);
    };
    let config = ConnConfig::new(
        format!("{kind} list"),
        Implementation::new("ned", env!("CARGO_PKG_VERSION")),
        cwd,
    )
    .with_open(next.map_or(Open::List, Open::ListFrom))
    .with_offload(Offload::on(services.cpu.clone()));
    let (send, mut pages) = ned_base::batch_reader::<Deltas>(DELTA_LIMITS);
    let adapter = process::spawn(
        &services.jobs,
        &services.rt,
        &spec,
        config,
        Arc::new(ListClient),
        send,
    );
    let mut any = false;
    while let Some(batch) = pages.recv().await {
        for delta in batch {
            let why = match delta {
                Delta::Started(start)
                    if !can_reopen(&start.capabilities)
                        || start.capabilities.session_capabilities.list.is_none() =>
                {
                    return Ok(false);
                }
                Delta::Sessions(rows) => {
                    let mut rows = rows.into_iter();
                    while !rows.as_slice().is_empty() {
                        let Ok(items) = core.read(|r| candidates(r.editor(), kind, rows.by_ref().take(100)))
                        else {
                            return Ok(any);
                        };
                        if items.is_empty() {
                            continue;
                        }
                        any = true;
                        if sink.push(CandidateBatch(items)).await.is_err() {
                            return Ok(any);
                        }
                    }
                    continue;
                }
                Delta::MoreSessions(next) => {
                    picker::report(&services.core, cancel, SearchReport::Cut);
                    let more = More {
                        kind: Arc::clone(kind),
                        next,
                    };
                    let row = Candidate::new(format!("More {kind} conversations…"))
                        .with_target(Target::Custom(Arc::new(more)));
                    let _ = sink.push(CandidateBatch(vec![row])).await;
                    return Ok(true);
                }
                Delta::AuthRequired { message, .. } => message,
                Delta::Ended(EndReason::Closed) => return Ok(any),
                Delta::Ended(reason) => {
                    // An adapter in agents.use_acp may not be installed.
                    if matches!(
                        adapter.job().start_error(),
                        Some(JobError::Spawn {
                            kind: ErrorKind::NotFound,
                            ..
                        })
                    ) {
                        return Ok(any);
                    }
                    reason.to_string()
                }
                _ => continue,
            };
            return Err(failed(&why));
        }
    }
    Ok(any)
}

/// TOML offset date-times use RFC 3339. A local time has no reliable meaning across hosts.
fn updated_at(value: &str) -> Option<SystemTime> {
    use toml::value::{Datetime, Offset};

    let stamp = value.parse::<Datetime>().ok()?;
    let date = stamp.date?;
    let time = stamp.time?;
    let offset = match stamp.offset? {
        Offset::Z => 0,
        Offset::Custom { minutes } => i64::from(minutes) * 60,
    };
    let days = ned_platform::time::days_from_civil(date.year.into(), date.month.into(), date.day.into());
    let seconds =
        days * 86_400 + i64::from(time.hour) * 3600 + i64::from(time.minute) * 60 + i64::from(time.second?)
            - offset;
    UNIX_EPOCH.checked_add(Duration::new(
        seconds.try_into().ok()?,
        time.nanosecond.unwrap_or(0),
    ))
}

fn candidates(ed: &Editor, kind: &Arc<str>, rows: impl Iterator<Item = SessionInfo>) -> Vec<Candidate> {
    let terminals: FxHashSet<_> = hub::each(ed)
        .filter(|s| matches!(s.surface, Surface::Terminal(_)) && hub::live_kind(ed, s.id, kind))
        .filter_map(|s| s.native_id.as_deref())
        .collect();
    let mut names = FxHashMap::default();
    for (b, buf) in ed.buffers.iter() {
        if let Some(thread) = buffer::thread(ed, b)
            && thread.kind == *kind
            && let Some(id) = saved(ed, b).and_then(|s| s.id.as_ref())
        {
            let key = (id.0.as_ref(), thread.cwd.as_path());
            if running(ed, b) || !names.contains_key(&key) {
                names.insert(key, buf.name());
            }
        }
    }
    rows.filter(|row| !terminals.contains(row.session_id.0.as_ref()))
        .map(|row| {
            let name = names
                .get(&(row.session_id.0.as_ref(), row.cwd.as_path()))
                .map(|name| name.to_string());
            resume::candidate(
                ed,
                Resumable {
                    acp: true,
                    kind: Arc::clone(kind),
                    native_id: row.session_id.to_string(),
                    cwd: row.cwd,
                    title: resume::short_title(&buffer::first_line(row.title.as_deref().unwrap_or_default())),
                    modified: row.updated_at.as_deref().and_then(updated_at),
                    name,
                    outside: false,
                },
            )
        })
        .collect()
}

fn already_running(ed: &mut Editor, b: BufferId) {
    if let Some(buf) = ed.buffers.get(b) {
        ed.message_literal(format!("{} is already running", buf.name()));
    }
}

/// Record the id before loading so a second visit can find a session still opening.
fn existing(ed: &Editor, kind: &str, cwd: &Path, native: &str) -> Option<BufferId> {
    ed.buffers
        .iter()
        .filter_map(|(b, _)| {
            let saved = saved(ed, b)?;
            let thread = buffer::thread(ed, b)?;
            (saved.id.as_ref()?.0.as_ref() == native && &*thread.kind == kind && thread.cwd == cwd)
                .then_some(b)
        })
        .min_by_key(|&b| !running(ed, b))
}

pub(crate) async fn pick(core: &AsyncCx, inv: &Invocation, row: &Resumable) -> CmdResult {
    let spec = core.read(|r| {
        hub::spec_for(
            r.editor(),
            hub::Request {
                kind: Some(Arc::clone(&row.kind)),
                argv: Vec::new(),
                cwd: Some(row.cwd.clone()),
                project: None,
                placement: None,
            },
        )
    })??;
    let mut thread = buffer::Thread {
        kind: spec.kind,
        cwd: spec.cwd,
        project: None,
    };
    let origin = core.update(|cx| Place::source(cx.editor(), inv))?;
    let show = |cx: &mut Cx<'_>, b, place: Option<Place>| {
        if !row.title.is_empty()
            && let Some(saved) = cx
                .editor()
                .buffers
                .get_mut(b)
                .and_then(|buf| buf.ext.get_mut::<Saved>())
            && saved.title.is_none()
        {
            saved.title = Some(Arc::from(buffer::shown(&row.title)));
        }
        if spec.placement == Placement::Hidden
            || origin.is_none()
            || place.is_some_and(|p| !p.undisturbed(cx.editor()))
            || Place::source(cx.editor(), inv) != origin
        {
            if hub::session_in(cx.editor(), b).is_none() {
                prompt::go_to_in(cx, b, std::iter::empty())?;
            }
            return Ok(());
        }
        let back = live::VisitFrom::Saved(crate::context::start_origin(cx.editor(), inv.view, inv.buffer)?);
        if let Some(id) = hub::session_in(cx.editor(), b)
            && matches!(hub::surface_of(cx.editor(), id), Some(Surface::Terminal(_)))
        {
            return crate::context::show_recipient(cx, back, id);
        }
        if spec.placement != Placement::Window {
            ned_term::placement::show(cx, b, spec.placement)
                .ok_or_else(|| CmdError::user("No window to show the agent in"))?;
        }
        let views = live::visit_draft(cx, back, b)?;
        prompt::go_to_in(cx, b, views)
    };
    let visit_active = |cx: &mut Cx<'_>, place: Option<Place>| -> Result<bool, CmdError> {
        let Some((_, b)) = resume::running(cx.editor(), &row.kind, &row.native_id) else {
            return Ok(false);
        };
        show(cx, b, place)?;
        if buffer::thread(cx.editor(), b).is_none() {
            already_running(cx.editor(), b);
        }
        Ok(true)
    };
    if core.update(|cx| visit_active(cx, None))?? {
        return Ok(());
    }
    let Some(connection) = prepare(core, Asker::of(inv), &thread, true).await? else {
        return Ok(());
    };
    core.update(|cx| {
        let place = Some(connection.place);
        if visit_active(cx, place)? {
            return Ok(());
        }
        if let Some(b) = existing(cx.editor(), &row.kind, &row.cwd, &row.native_id) {
            show(cx, b, place)?;
            if let Some(old) = hub::session_in(cx.editor(), b) {
                hub::ended(cx, old, None);
            }
            connect(cx, b, connection);
            return Ok(());
        }
        thread.project = hub::project_of(cx.editor(), &thread.cwd);
        // An unseen restored tab may already hold this conversation's draft and settings.
        let pending = placeholders(cx.editor(), "agent").into_iter().find(|(_, data)| {
            data["acp"] == *row.kind
                && data["sessionId"] == row.native_id
                && text_field(data, "cwd").map(Path::new) == Some(row.cwd.as_path())
        });
        let data = pending.as_ref().map_or(&Json::Null, |(_, data)| data);
        let work = if pending.is_some() {
            Unsent::decode(data)?
        } else {
            Unsent::default()
        };
        let mut record = Saved::from_record(&row.native_id, data)?;
        if record.mode_key.is_none()
            && record.refused_mode.is_none()
            && let Some((key, value, verify)) =
                preferences::mode(&cx.services().store, &row.kind, &row.native_id)
        {
            // Until confirmed, a previously refused request must not become a new conversation's mode.
            record.refused_mode = Some((key, value));
            record.verify_mode = verify;
        }
        let b = create(cx, thread, Some(record), work)?;
        show(cx, b, place).inspect_err(|_| cx.editor().kill_buffer(b))?;
        defer_windows(cx.editor(), b, data);
        if let Some((holder, _)) = pending {
            supersede(cx.editor(), holder, b);
        }
        connect(cx, b, connection);
        Ok(())
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_thread_inherits_recorded_values_or_infers_them_from_older_choices() {
        let mut data = json!({"settings": {
            "modelId": "slow", "reasoning_effort": "high", "mode": "ask", "fast-mode": "on"
        }});
        let old = Saved::from_record("native", &data).unwrap();
        assert_eq!(
            value_to_json(&old.model_and_effort.to_value()),
            json!({"modelId": "slow", "reasoning_effort": "high"})
        );
        data["modelAndEffort"] = json!({"engine": "fast", "depth": "low"});
        let saved = Saved::from_record("native", &data).unwrap();
        assert_eq!(
            value_to_json(&saved.model_and_effort.to_value()),
            data["modelAndEffort"]
        );
        assert_eq!(saved.settings, old.settings);
    }

    #[test]
    fn a_new_turn_after_reopen_preserves_the_review_base() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let cwd = PathBuf::from(ned_platform::test_tools::abs("/work"));
            let thread = buffer::Thread {
                kind: "demo".into(),
                cwd: cwd.clone(),
                project: None,
            };
            let b = create(cx, thread, None, Unsent::default()).expect("thread");
            let start = |cx: &mut Cx<'_>| hub::start_acp(cx, b, "demo".into(), None, cwd.clone());
            let id = start(cx);
            let buf = cx.editor().buffers.get_mut(b).unwrap();
            buf.ext.insert(Saved::from_record("native", &Json::Null).unwrap());
            let at = CheckpointRef {
                worktree: "work".into(),
                session: hub::checkpoint_key(cx.editor(), id).unwrap(),
                n: 1,
            };
            hub::record_checkpoint(cx, id, at.clone());
            cx.editor().flush(b);
            let data = save(cx.editor(), b).unwrap();
            hub::ended(cx, id, None);
            let saved = Saved::from_record("native", &data).unwrap();
            cx.editor().buffers.get_mut(b).unwrap().ext.insert(saved);
            let next = start(cx);
            hub::record_checkpoint(cx, next, CheckpointRef { n: 2, ..at.clone() });
            assert_eq!(hub::review_base(cx.editor(), next).unwrap(), at);
        });
    }

    #[test]
    fn session_times_need_a_date_and_a_zone() {
        let instant = Some(UNIX_EPOCH + Duration::from_millis(125));
        assert_eq!(updated_at("1970-01-01T00:00:00.125Z"), instant);
        assert_eq!(updated_at("1970-01-01T01:30:00.125+01:30"), instant);
        assert_eq!(updated_at("2026-12-29T00:15:33"), None);
        assert_eq!(updated_at("unknown"), None);
    }
}
