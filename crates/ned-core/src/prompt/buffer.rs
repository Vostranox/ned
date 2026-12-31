// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Prompt buffers start with a read-only label whose end is non-sticky so typing there inserts input.
//! The innermost prompt takes focus. Hold the asker's input lane before delivering an answer.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, CommandId, FrameId, InvocationId, KeymapId, Pos, PromptId, Version, ViewId};
use ned_display::Key;
use ned_platform::fs::ssh::RemoteName;
use ned_platform::path::Style;
use ned_store::StoreService;
use ned_text::{
    ChangeSet, DecorKind, DecorScope, Decoration, Gravity, HistoryPolicy, Placement, Selection, SelectionSet,
    SpanKeys, SpanPatch, SpanProps, Sticky, StyledText, Text, VRow,
};
use smallvec::SmallVec;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use super::completer::PromptCompleter;
use super::history::{History, HistoryLoader};
use super::keys::KEY_MAP;
use super::launch::{self, Carry};
use super::{Asker, Prompt};
use crate::buffer::{BufferFlags, BufferKind, BufferSpec, Visibility};
use crate::command::args::{ArgSpec, ArgValue, Args};
use crate::command::def::{CmdError, CmdResult};
use crate::command::history::{CommandHistory, Repeatable};
use crate::command::invocation::Invocation;
use crate::cx::Cx;
use crate::edit::EditError;
use crate::editor::{Editor, RouteChange};
use crate::event::kinds::EventKind;
use crate::keymap::describe::{BindingContext, KeyNames};
use crate::keymap::transient::{
    Keep, Transient, TransientId, end_one_shots, pop_transient, push_transient_for,
};
use crate::kill::Cursors;
use crate::list::header::GAP;
use crate::redisplay::echo::one_row;
use crate::registry::{RegisterError, Registrar};
use crate::view::view::ViewRole;

pub const PROMPT_MAP: &str = "prompt";

pub const YES_NO_MAP: &str = "yes-or-no";

pub const SHELL_MAP: &str = "prompt:shell-command";

/// Picker maps inherit this map, which must match `ned-complete`'s `SESSION_MAP`.
pub const CANDIDATES_MAP: &str = "picker";

pub const PROMPT_FACE: &str = "prompt-label";

pub const CHAIN_FACE: &str = "shadow";

pub const HINT_FACE: &str = "shadow";

const QUESTION_NAMESPACE: &str = "prompt.question";

const SECRET_CHAR: char = '*';

/// Taking the answer or dropping the wait releases the frame early.
/// Match `ned-complete`'s `SLOW_SEARCH`, the wait for the first rows.
const ANSWER_HOLD: Duration = Duration::from_millis(100);

#[derive(Clone, Debug)]
pub(crate) enum Kind {
    Text,
    File {
        must_exist: bool,
        dir_only: bool,
        locations: bool,
    },
    Buffer {
        must_exist: bool,
    },
    Command,
    Choose(Arc<[Arc<str>]>),
    Source,
    YesNo,
    Char,
    /// The origin window's keymaps complete a sequence.
    Key {
        sequence: bool,
    },
}

impl Kind {
    fn keymap(&self) -> &'static str {
        match self {
            Kind::YesNo => YES_NO_MAP,
            Kind::Char | Kind::Key { .. } => KEY_MAP,
            _ => PROMPT_MAP,
        }
    }

    fn completes(&self) -> bool {
        matches!(
            self,
            Kind::File { .. } | Kind::Buffer { .. } | Kind::Command | Kind::Choose(_) | Kind::Source
        )
    }

    /// A command-name prompt must leave the parent's input for the command it launches.
    fn is_child(&self) -> bool {
        !matches!(self, Kind::Command)
    }

    fn takes_carry(&self) -> bool {
        self.completes() && self.is_child()
    }

    fn reads_line(&self) -> bool {
        !matches!(self, Kind::YesNo | Kind::Char | Kind::Key { .. })
    }
}

#[derive(Debug)]
pub(crate) enum Reply {
    /// The answer and whether the picker showed annotations at submission.
    Done(Result<(ArgValue, bool), CmdError>),
    /// The prompt stays open while the asker checks that the file exists.
    Check(FileCheck),
}

#[derive(Debug)]
pub(crate) struct FileCheck {
    pub(super) answer: ArgValue,
    input: String,
    version: Version,
}

#[derive(Clone, Debug)]
pub(crate) struct Opening {
    pub(crate) command_context: Option<crate::command::CommandContext>,
    pub(crate) kind: Kind,
    pub(crate) label: String,
    /// Only fixed `\[command]` templates go here. Paths and user input belong in the literal label.
    pub(crate) keys: String,
    /// A key prompt has no editable input, so its hint can be part of the label.
    pub(crate) hint: String,
    pub(crate) initial: String,
    pub(crate) history: Option<Arc<str>>,
    pub(crate) dir: PathBuf,
    pub(crate) keymap: Option<Arc<str>>,
    pub(crate) default: Option<Arc<str>>,
    /// Whether untouched initial input can be submitted as an answer.
    pub(crate) seed_answers: bool,
    pub(crate) joins: Option<Arc<str>>,
    pub(crate) masked: bool,
    pub(crate) in_echo_area: bool,
    pub(crate) question: Option<Arc<str>>,
}

impl Opening {
    pub(crate) fn new(kind: Kind, label: &str, dir: PathBuf) -> Opening {
        Opening {
            command_context: None,
            kind,
            label: label.to_owned(),
            keys: String::new(),
            hint: String::new(),
            initial: String::new(),
            history: None,
            dir,
            keymap: None,
            default: None,
            seed_answers: false,
            joins: None,
            masked: false,
            in_echo_area: false,
            question: None,
        }
    }
}

struct AnswerLabel {
    literal: String,
    keys: String,
    /// The yes-or-no reminder, resolved with the displayed answers before input runs.
    reminder: Option<String>,
    context: Option<BindingContext>,
}

pub(super) struct BufferQuestion {
    pub buffer: BufferId,
    pub question: Box<dyn Fn(&str) -> String>,
}

impl BufferQuestion {
    pub fn label(&self, ed: &Editor) -> Option<String> {
        let name = ed.buffers.get(self.buffer)?.name();
        Some((self.question)(name))
    }
}

pub(super) fn track_question(ed: &mut Editor, id: PromptId, subject: BufferQuestion) {
    let version = ed
        .prompts
        .get(id)
        .and_then(|p| ed.buffers.get(p.buffer))
        .map(|b| b.version());
    if let Some(name) = ed.buffers.get(subject.buffer).map(|b| b.name().clone())
        && let Some(s) = session_mut(ed, id)
    {
        s.subject = Some(TrackedQuestion {
            subject,
            name,
            prefill: version.filter(|_| s.name_check.is_some()),
        });
    }
}

type NameCheck = Box<dyn Fn(&Editor, &str) -> Result<(), CmdError>>;
type MaskCheck = Rc<dyn Fn(&mut Editor) -> bool>;

struct TrackedQuestion {
    subject: BufferQuestion,
    name: Arc<str>,
    /// Only the untouched rename input follows a changing name.
    prefill: Option<Version>,
}

struct Trust {
    answers: Vec<Arc<str>>,
    since: Option<Instant>,
}

impl Trust {
    fn ready_at(&self) -> Option<Instant> {
        Some(self.since? + super::choice::REST)
    }

    fn offers(&self, name: &str) -> bool {
        self.answers.iter().any(|a| &**a == name)
    }

    fn accepts(&self, name: &str, now: Instant) -> bool {
        self.ready_at().is_some_and(|at| now >= at) && self.offers(name)
    }
}

struct Session {
    subject: Option<TrackedQuestion>,
    name_check: Option<NameCheck>,
    answer_label: Option<AnswerLabel>,
    asker: Asker,
    exit_question: bool,
    kind: Kind,
    input_start: Pos,
    dir: PathBuf,
    history: Option<History>,
    history_loader: Option<HistoryLoader>,
    commands: CommandHistory,
    recent_history: Option<Arc<str>>,
    reply: UnboundedSender<Reply>,
    /// Whether the asker's lane is open for this prompt: false while an answer is checked.
    lane_open: bool,
    keys: SmallVec<[Key; 4]>,
    completer: Option<Rc<dyn PromptCompleter>>,
    transient: Option<TransientId>,
    default: Option<Arc<str>>,
    history_adds: bool,
    asked_map: Option<Arc<str>>,
    seed_answers: bool,
    joins: Option<Arc<str>>,
    suspended: bool,
    carry: Option<(PromptId, Carry)>,
    label: Label,
    /// Byte length of the visible chain, excluding the prompt's own label.
    indicator: usize,
    secret: Option<Secret>,
    mask_when: Option<MaskCheck>,
    trust: Option<Trust>,
    awaiting_display: bool,
    closing: Vec<oneshot::Sender<()>>,
    question: Option<Arc<str>>,
    /// A key prompt inherits masking because it can outlive the secret prompt it reads for.
    masked: bool,
}

/// Store only `*` in the buffer to keep secrets out of snapshots, indexes, agents, kills and undo.
struct Secret {
    text: String,
    synced: Version,
}

struct Written {
    buffer: BufferId,
    input_start: Pos,
    end: Pos,
    label: Label,
    indicator: usize,
}

#[derive(Default)]
struct Sessions {
    map: HashMap<PromptId, Session>,
    keymaps: HashMap<BufferId, KeymapId>,
}

fn sessions(ed: &mut Editor) -> &mut Sessions {
    ed.ext.get_or_default::<Sessions>()
}

fn session(ed: &Editor, id: PromptId) -> Option<&Session> {
    ed.ext.get::<Sessions>()?.map.get(&id)
}

fn session_mut(ed: &mut Editor, id: PromptId) -> Option<&mut Session> {
    ed.ext.get_mut::<Sessions>()?.map.get_mut(&id)
}

pub(crate) fn command_history(ed: &mut Editor, id: PromptId) -> Option<&mut CommandHistory> {
    Some(&mut session_mut(ed, id)?.commands)
}

pub(crate) fn open(
    cx: &mut Cx<'_>,
    asker: &Asker,
    mut opening: Opening,
    spec: Option<&ArgSpec>,
) -> Result<(PromptId, UnboundedReceiver<Reply>), CmdError> {
    if !cx.editor().frames.contains_key(asker.frame) {
        return Err(CmdError::user("The frame of the prompt is gone"));
    }
    let offered = super::choice::opening_offer(cx, asker)?;
    if let Some(map) = offered
        && opening.keymap.as_deref() == Some(super::choice::TRUST_MAP)
    {
        opening.keymap = Some(Arc::from(map));
    }
    let (parent, launched, carry) = parent_link(cx.editor(), asker, &opening.kind);
    if let Some(parent) = parent {
        launch::unpark(cx, parent);
    }
    let completer = cx.editor().reg.hooks.prompt_completer.clone();
    let reads_line = opening.kind.reads_line();
    let carded =
        reads_line && !opening.in_echo_area && completer.as_ref().is_some_and(|c| c.card(cx, parent));
    let cols = if carded {
        None
    } else {
        super::echo::cols(cx, asker.frame)
    };
    let ed = cx.editor();
    let covered = innermost(ed, asker.frame);
    let open_here = ed.frames.get(asker.frame).map_or(0, |f| f.echo.prompts.len());
    let depth = u8::try_from(open_here + 1).unwrap_or(u8::MAX);
    let written = prompt_buffer(ed, depth, parent.or(covered), &mut opening, cols);
    let buffer = written.buffer;
    let view = ed.create_view(buffer, ViewRole::Prompt, written.end);
    let id = ed.prompts.insert_with_key(|id| Prompt {
        id,
        buffer,
        view,
        depth,
        origin: asker.origin,
        parent,
        launched,
    });
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.kind = BufferKind::Prompt(id);
        if let Some(here) = opening.command_context.take() {
            b.ext.insert(here);
        }
    }
    if let Some(f) = ed.frames.get_mut(asker.frame) {
        f.echo.prompts.push(id);
        f.echo.opened += 1;
        f.echo.away = false;
        f.echo.message = None;
    }
    let completes = opening.kind.completes() && spec.is_some();
    let reads_keys = matches!(opening.kind, Kind::Char | Kind::Key { .. });
    let carry = parent.zip(carry);
    let replies = start_session(ed, id, written, asker, opening, carry);
    if offered == Some(super::choice::OFFER_MAP) {
        require_display(ed, id);
    }
    show_question(ed, id, None);
    super::echo::follow_question(ed, asker.frame);
    ed.routing_changed(RouteChange::Prompt);
    if let Some(keyboard) = &asker.keyboard {
        keyboard.hand_to(id);
    }
    if reads_keys {
        keys_above_every_layer(cx, id);
    }
    if session(cx.editor(), id).is_some_and(|s| s.exit_question) {
        cx.gate().unseen_exit.set(Some(id));
    }
    lane_opened(cx, asker.inv);
    enter_insert(cx, buffer);
    if let Some(covered) = covered {
        suspend(cx, covered);
    }
    match (completer, spec) {
        (Some(completer), Some(spec)) if completes => attach(cx, id, completer, spec, carded),
        (Some(completer), _) if reads_line => host(cx, id, completer, carded),
        _ => {}
    }
    Ok((id, replies))
}

pub(super) fn select_name(ed: &mut Editor, id: PromptId, check: NameCheck) {
    if let Some(s) = session_mut(ed, id) {
        s.name_check = Some(check);
    }
    select_prefill(ed, id);
}

fn select_prefill(ed: &mut Editor, id: PromptId) {
    if let Some(start) = session(ed, id).map(|s| s.input_start)
        && let Some(view) = ed.prompts.get(id).and_then(|p| ed.views.get_mut(p.view))
    {
        view.sels.update(|_, sel| sel.mark = Some(start));
        view.sels.set_region(ned_text::RegionState::Temporary);
    }
}

/// Without an invocation, a waiting launcher may own the prompt and must be allowed to time out again.
fn lane_opened(cx: &mut Cx<'_>, inv: Option<InvocationId>) {
    match inv {
        Some(inv) => cx.gate().prompt_opened(inv),
        None => cx.gate().unowned_prompt_opened(),
    }
}

fn parent_link(ed: &mut Editor, asker: &Asker, kind: &Kind) -> (Option<PromptId>, bool, Option<Carry>) {
    if let Some(parent) = of_view(ed, asker.origin) {
        return (Some(parent), false, None);
    }
    let Some(inv) = asker.inv else {
        return (None, false, None);
    };
    match launch::child_of(ed, inv, kind.is_child(), kind.takes_carry()) {
        Some((parent, carry)) => (Some(parent), true, carry),
        None => (None, false, None),
    }
}

fn prompt_buffer(
    ed: &mut Editor,
    depth: u8,
    outer: Option<PromptId>,
    opening: &mut Opening,
    cols: Option<u32>,
) -> Written {
    let label = Label {
        chain: outer
            .and_then(|id| session(ed, id))
            .map(chain_through)
            .unwrap_or_default(),
        own: std::mem::take(&mut opening.label),
        hint: std::mem::take(&mut opening.hint),
        cols,
        resized: None,
    };
    let shown = label.fit(&label.own, opening.kind.reads_line());
    let text = Text::from(format!("{}{}", shown.text, opening.initial).as_str());
    let end = text.len();
    let mut spec = BufferSpec::new(&format!("Minibuf-{depth}"), BufferKind::Scratch)
        .internal("prompt")
        .with_text(text)
        .in_dir(opening.dir.clone())
        .with_flags(BufferFlags::empty());
    if opening.masked {
        spec.history = HistoryPolicy::None;
        spec.flags |= BufferFlags::SECRET;
    }
    let buffer = ed.create_buffer(spec);
    let patches = shown.patches(ed);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        // The label is set up with the buffer, before any edit: not an undoable change.
        let spans = b.derived().spans;
        for (range, patch) in patches {
            spans.set(range, &patch);
        }
    }
    ed.queue_event(EventKind::BufferCreated, Some(buffer), Vec::new());
    Written {
        buffer,
        input_start: shown.text.len(),
        end,
        label,
        indicator: shown.indicator,
    }
}

struct Label {
    /// Steps above this prompt, oldest first. A label can itself contain ` › `.
    chain: Vec<Arc<str>>,
    own: String,
    hint: String,
    cols: Option<u32>,
    /// A line prompt's placeholder or tag after a resize. Rewriting its buffer would reset undo.
    resized: Option<String>,
}

fn chain_through(s: &Session) -> Vec<Arc<str>> {
    let mut chain = s.label.chain.clone();
    let name = s.label.own.trim_end().trim_end_matches(':').trim_end();
    let step = if s.masked || name.is_empty() {
        "…".to_owned()
    } else {
        one_row(name.to_owned(), 30)
    };
    chain.push(Arc::from(format!("{step} › ")));
    chain
}

struct ShownLabel {
    text: String,
    indicator: usize,
    hint_start: Option<usize>,
}

impl Label {
    fn fit(&self, own: &str, reads_line: bool) -> ShownLabel {
        let (mut text, indicator) = chained_label(&self.chain, own, reads_line, self.cols);
        let hint_start = append_hint(&mut text, &self.hint, self.cols);
        ShownLabel {
            text,
            indicator,
            hint_start,
        }
    }
}

impl ShownLabel {
    fn patches(&self, ed: &Editor) -> SmallVec<[(Range<Pos>, SpanPatch); 3]> {
        let mut patches = SmallVec::new();
        patches.push((0..self.text.len(), label_patch(ed.reg.faces.id(PROMPT_FACE))));
        if self.indicator > 0
            && let Some(face) = ed.reg.faces.id(CHAIN_FACE)
        {
            patches.push((0..self.indicator, face_patch(face)));
        }
        if let Some(start) = self.hint_start
            && let Some(face) = ed.reg.faces.id(HINT_FACE)
        {
            patches.push((start..self.text.len(), face_patch(face)));
        }
        patches
    }
}

/// Reserve twenty columns for typing in the echo area. Cards have no such limit.
fn chained_label(chain: &[Arc<str>], label: &str, reads_line: bool, cols: Option<u32>) -> (String, usize) {
    if chain.is_empty() {
        return (label.to_owned(), 0);
    }
    let room = cols.map(|cols| cols.saturating_sub(if reads_line { 20 } else { 0 }));
    let mut shown = String::new();
    for first in 0..=chain.len() {
        shown.clear();
        if first > 0 {
            shown.push_str("… › ");
        }
        for step in &chain[first..] {
            shown.push_str(step);
        }
        let indicator = shown.len();
        shown.push_str(label);
        if room.is_none_or(|room| super::echo::wrapped_rows(&shown, room, 2) == 1) {
            return (shown, indicator);
        }
    }
    (label.to_owned(), 0)
}

fn append_hint(label: &mut String, hint: &str, cols: Option<u32>) -> Option<usize> {
    if hint.is_empty() {
        return None;
    }
    let cols = cols.unwrap_or(u32::MAX);
    let rows = super::echo::wrapped_rows(label, cols, u32::MAX);
    let end = label.len();
    label.push_str(GAP);
    label.push_str(hint);
    if super::echo::wrapped_rows(label, cols, rows.saturating_add(1)) == rows {
        Some(end + GAP.len())
    } else {
        label.truncate(end);
        None
    }
}

fn start_session(
    ed: &mut Editor,
    id: PromptId,
    written: Written,
    asker: &Asker,
    opening: Opening,
    carry: Option<(PromptId, Carry)>,
) -> UnboundedReceiver<Reply> {
    let (reply, replies) = unbounded_channel();
    let keymap = ed
        .reg
        .keymaps
        .id(opening.keymap.as_deref().unwrap_or(opening.kind.keymap()));
    let buffer = written.buffer;
    // `Initial::Masked` never supplies initial text, so the empty secret is already in sync.
    let secret = opening
        .masked
        .then(|| ed.buffers.get(buffer).map(|b| b.version()))
        .flatten()
        .map(|synced| Secret {
            text: String::new(),
            synced,
        });
    let parent = ed.prompts.get(id).and_then(|prompt| prompt.parent);
    let reads_for_secret = !opening.kind.reads_line() && parent.is_some_and(|parent| is_secret(ed, parent));
    let sessions = sessions(ed);
    sessions.map.insert(
        id,
        Session {
            subject: None,
            name_check: None,
            answer_label: (!opening.keys.is_empty()).then(|| AnswerLabel {
                literal: written.label.own.clone(),
                keys: opening.keys,
                reminder: None,
                context: None,
            }),
            asker: asker.clone(),
            exit_question: super::EXIT_QUESTIONS.try_with(|_| ()).is_ok(),
            kind: opening.kind,
            input_start: written.input_start,
            dir: opening.dir,
            history: opening.history.map(History::new),
            history_loader: None,
            commands: CommandHistory::default(),
            recent_history: None,
            reply,
            lane_open: asker.inv.is_some(),
            keys: SmallVec::new(),
            completer: None,
            transient: None,
            default: opening.default,
            history_adds: true,
            asked_map: opening.keymap,
            seed_answers: opening.seed_answers,
            joins: opening.joins,
            suspended: false,
            carry,
            label: written.label,
            indicator: written.indicator,
            masked: secret.is_some() || reads_for_secret,
            secret,
            mask_when: None,
            trust: None,
            awaiting_display: false,
            closing: Vec::new(),
            question: opening.question,
        },
    );
    if let Some(keymap) = keymap {
        sessions.keymaps.insert(buffer, keymap);
    }
    replies
}

/// Layer 1000 keeps key reads above state, override and span maps. Scope it to this view
/// so it cannot shadow a newer prompt.
fn keys_above_every_layer(cx: &mut Cx<'_>, id: PromptId) {
    let ed = cx.editor();
    let asked = session(ed, id).and_then(|s| s.asked_map.clone());
    let keymap = ed.reg.keymaps.id(asked.as_deref().unwrap_or(KEY_MAP));
    let (Some(keymap), Some(view)) = (keymap, ed.prompts.get(id).map(|p| p.view)) else {
        return;
    };
    let open = move |ed: &Editor| ed.prompts.contains_key(id);
    let transient = push_transient_for(
        cx,
        Transient {
            keymap,
            keep: Keep::Pred(Rc::new(open)),
            timeout: None,
            on_exit: None,
            echo: None,
        },
        view,
    );
    if let Some(session) = session_mut(cx.editor(), id) {
        session.transient = Some(transient);
    }
}

fn attach(cx: &mut Cx<'_>, id: PromptId, completer: Rc<dyn PromptCompleter>, spec: &ArgSpec, carded: bool) {
    match completer.attach(cx, id, spec) {
        Ok(()) => {
            if let Some(session) = session_mut(cx.editor(), id) {
                session.completer = Some(completer);
            }
        }
        Err(err) => {
            cx.editor().report_error("completion", &err);
            host(cx, id, completer, carded);
        }
    }
}

fn host(cx: &mut Cx<'_>, id: PromptId, completer: Rc<dyn PromptCompleter>, card: bool) {
    completer.host(cx, id, card);
    if let Some(session) = session_mut(cx.editor(), id) {
        session.completer = Some(completer);
    }
}

fn enter_insert(cx: &mut Cx<'_>, buffer: BufferId) {
    let Some(insert) = crate::modal::state::named(cx.editor(), "insert") else {
        return;
    };
    if let Err(err) = crate::modal::enter(cx, buffer, insert) {
        tracing::warn!(target: "ned_core", "a prompt cannot enter insert: {err}");
    }
}

pub(super) fn holds_echo(ed: &Editor, frame: FrameId) -> bool {
    let Some(id) = innermost(ed, frame) else {
        return false;
    };
    session(ed, id).is_some_and(|s| s.question.is_some() || !s.kind.reads_line())
        && ed
            .prompts
            .get(id)
            .is_some_and(|p| ed.frames[frame].echo.host_of(p.view).is_none())
}

pub fn question(ed: &Editor, id: PromptId) -> Option<Arc<str>> {
    session(ed, id)?.question.clone()
}

pub(super) fn needs_full_display(ed: &Editor, id: PromptId) -> bool {
    session(ed, id)
        .is_some_and(|s| s.question.is_some() || s.asked_map.as_deref() == Some(super::choice::OFFER_MAP))
}

pub fn show_question(ed: &mut Editor, id: PromptId, fill: Option<ned_base::FaceId>) {
    let Some(question) = question(ed, id) else {
        return;
    };
    let ns = crate::decor::namespace(ed, QUESTION_NAMESPACE);
    let Some(b) = ed.prompts.get(id).and_then(|p| ed.buffers.get_mut(p.buffer)) else {
        return;
    };
    let rows = question
        .trim_end()
        .lines()
        .map(|line| VRow {
            indent: 0,
            text: StyledText::plain(line, None),
            face: fill,
            extend: fill.is_some(),
        })
        .collect();
    let above = Decoration {
        range: 0..0,
        kind: DecorKind::VirtualLines {
            placement: Placement::Above,
            rows,
            wrap: true,
            embed: None,
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    };
    b.derived().decor.replace(ns, None, vec![above]);
}

/// Check before committing a selection. Never accept an answer to a partially hidden question.
pub fn refuse_unread(cx: &mut Cx<'_>, id: PromptId) -> bool {
    if awaiting_display(cx.editor(), id) {
        return true;
    }
    if question(cx.editor(), id).is_none() || super::echo::shows_whole(cx, id) {
        return false;
    }
    unread(cx, id);
    true
}

fn unread(cx: &mut Cx<'_>, id: PromptId) {
    tell(cx, id, "[Enlarge the window to read the whole question first]");
}

fn label_patch(face: Option<ned_base::FaceId>) -> SpanPatch {
    SpanPatch {
        keys: SpanKeys::READ_ONLY | SpanKeys::FACE | SpanKeys::FIELD,
        props: SpanProps {
            read_only: Some(true),
            face,
            field: Some(Arc::from("prompt")),
            sticky: Sticky {
                front: SpanKeys::READ_ONLY,
                rear_nonsticky: SpanKeys::all(),
            },
            ..SpanProps::default()
        },
    }
}

/// Gives the chain or hint its face without changing the label's read-only field.
fn face_patch(face: ned_base::FaceId) -> SpanPatch {
    SpanPatch {
        keys: SpanKeys::FACE,
        props: SpanProps {
            face: Some(face),
            ..SpanProps::default()
        },
    }
}

pub(crate) fn close(cx: &mut Cx<'_>, id: PromptId, answer: Option<Result<ArgValue, CmdError>>) {
    cx.gate().release_question(id);
    let mut annotated = false;
    if let Some(completer) = session(cx.editor(), id).and_then(|s| s.completer.clone()) {
        annotated = matches!(answer, Some(Ok(_))) && completer.annotates(cx.editor(), id);
        completer.detach(cx, id);
    }
    let ed = cx.editor();
    let frame = frame_of(ed, id);
    let Some(prompt) = ed.prompts.remove(id) else {
        return;
    };
    let session = sessions(ed).map.remove(&id);
    sessions(ed).keymaps.remove(&prompt.buffer);
    launch::forget_parked(ed, id);
    if let Some(owner) = frame.and_then(|f| ed.frames.get_mut(f)) {
        owner.echo.prompts.retain(|p| *p != id);
        owner.echo.away = false;
    }
    if let Some(frame) = frame
        && !holds_echo(ed, frame)
        && let Some(owner) = ed.frames.get_mut(frame)
        && let Some(held) = owner.echo.held.take()
    {
        let look = owner.echo.held_look.take();
        if owner.echo.message.is_none() {
            owner.echo.message = Some(held);
            owner.echo.look = look;
        }
    }
    ed.kill_buffer(prompt.buffer);
    if ed.views.remove(prompt.view).is_some() {
        ed.view_closed(prompt.view);
    }
    ed.routing_changed(RouteChange::Prompt);
    end_one_shots(cx, prompt.view);
    let Some(session) = session else {
        uncover(cx, &prompt, frame, None);
        return;
    };
    if let Some(transient) = session.transient {
        pop_transient(cx, transient);
    }
    if session.lane_open
        && let Some(inv) = session.asker.inv
    {
        cx.gate().prompt_closed(inv);
    }
    let waiting = session.asker.inv.filter(|_| matches!(answer, Some(Ok(_))));
    if let Some(answer) = answer {
        let answered = answer.is_ok();
        let reply = Reply::Done(answer.map(|value| (value, annotated)));
        // A cancelled asker has no receiver and needs no frame hold.
        if session.reply.send(reply).is_ok() && answered {
            // Avoid flashing the underlying window before the asker opens the next prompt.
            cx.gate().hold_frame(id, ANSWER_HOLD);
        }
    }
    uncover(cx, &prompt, frame, waiting);
}

/// Park the parent while the launcher acts on the child's answer.
fn uncover(cx: &mut Cx<'_>, prompt: &Prompt, frame: Option<FrameId>, launcher: Option<InvocationId>) {
    let ed = cx.editor();
    if launch::closing(ed) {
        return;
    }
    let Some(frame) = frame else {
        return;
    };
    let top = innermost(ed, frame);
    let running = launcher.is_some_and(|inv| launch::launched_from(ed, inv).is_some());
    if prompt.launched
        && running
        && let Some(parent) = prompt.parent.filter(|p| top == Some(*p))
    {
        launch::park(ed, parent);
        return;
    }
    if let Some(top) = top {
        resume(cx, top);
    }
}

pub(crate) fn suspend(cx: &mut Cx<'_>, id: PromptId) {
    let Some(s) = session_mut(cx.editor(), id).filter(|s| !s.suspended) else {
        return;
    };
    s.suspended = true;
    if let Some(trust) = &mut s.trust {
        trust.since = None;
    }
    if let Some(completer) = s.completer.clone() {
        completer.suspend(cx, id);
    }
}

pub(crate) fn resume(cx: &mut Cx<'_>, id: PromptId) {
    let Some(s) = session_mut(cx.editor(), id).filter(|s| s.suspended) else {
        return;
    };
    s.suspended = false;
    let completer = s.completer.clone();
    if let Some(frame) = frame_of(cx.editor(), id) {
        super::echo::follow_question(cx.editor(), frame);
    }
    if let Some(completer) = completer {
        completer.resume(cx, id);
    }
}

pub(crate) fn frame_of(ed: &Editor, id: PromptId) -> Option<FrameId> {
    ed.frames
        .iter()
        .find(|(_, f)| f.echo.prompts.contains(&id))
        .map(|(frame, _)| frame)
        .or_else(|| launch::parked_frame(ed, id))
}

pub fn asker_inv(ed: &Editor, id: PromptId) -> Option<InvocationId> {
    session(ed, id)?.asker.inv
}

/// A launcher's first child can inherit input if it completes. Secrets never pass to children.
pub fn take_carry(ed: &mut Editor, id: PromptId) -> Option<(PromptId, Carry)> {
    let (parent, carry) = session_mut(ed, id)?.carry.take()?;
    (!is_secret(ed, parent)).then_some((parent, carry))
}

pub fn label(ed: &Editor, id: PromptId) -> Option<String> {
    let prompt = ed.prompts.get(id)?;
    let text = ed.buffers.get(prompt.buffer)?.text();
    let session = session(ed, id)?;
    let start = session.input_start.min(text.len());
    Some(text.slice(session.indicator.min(start)..start).to_string())
}

pub fn shown_label(ed: &Editor, id: PromptId) -> Option<Cow<'_, str>> {
    let s = session(ed, id)?;
    if let Some(label) = &s.label.resized {
        return Some(Cow::Borrowed(label));
    }
    let text = ed.buffers.get(ed.prompts.get(id)?.buffer)?.text();
    Some(text.slice(0..s.input_start.min(text.len())).to_cow())
}

/// The UI acknowledges the first frame in order with its keys. An answer
/// queued before the question or choices appeared must not commit them.
pub fn require_display(ed: &mut Editor, id: PromptId) {
    if let Some(s) = session_mut(ed, id) {
        s.awaiting_display = true;
    }
}

pub(crate) fn displayed(ed: &mut Editor, id: PromptId, now: Instant) {
    if let Some(s) = session_mut(ed, id).filter(|s| s.awaiting_display) {
        s.awaiting_display = false;
        if let Some(trust) = &mut s.trust {
            // A frame can wait for the UI. Only time after it was seen counts.
            trust.since = trust.since.map(|_| now);
        }
    }
}

pub(super) fn awaiting_display(ed: &Editor, id: PromptId) -> bool {
    session(ed, id).is_some_and(|s| s.awaiting_display)
}

pub(super) fn guard_trust(ed: &mut Editor, id: PromptId, answers: &[&str]) {
    if let Some(s) = session_mut(ed, id) {
        s.trust = Some(Trust {
            answers: answers.iter().copied().map(Arc::from).collect(),
            since: None,
        });
    }
}

/// Focus can leave and return in one batch without an intervening frame.
pub(crate) fn focus_changed(ed: &mut Editor) {
    let active = ed.focused_frame().and_then(|frame| {
        let f = ed.frames.get(frame)?;
        f.echo
            .prompts
            .last()
            .copied()
            .filter(|_| f.focused && !f.echo.away)
    });
    for (&id, s) in &mut sessions(ed).map {
        if Some(id) != active
            && let Some(trust) = &mut s.trust
        {
            trust.since = None;
        }
    }
}

/// Start the trust interval only for the prompt that actually owns the keyboard.
/// Return the question whose first display needs acknowledgement from the UI.
pub(crate) fn note_shown(
    ed: &mut Editor,
    frame: FrameId,
    shown: Option<ViewId>,
    now: Instant,
) -> Option<PromptId> {
    let id = innermost(ed, frame)?;
    let focused = shown.is_some() && ed.focused_view(frame) == shown;
    let s = session_mut(ed, id)?;
    if !focused || s.suspended {
        if let Some(trust) = &mut s.trust {
            trust.since = None;
        }
        return None;
    }
    if let Some(trust) = &mut s.trust {
        trust.since.get_or_insert(now);
    }
    s.awaiting_display.then_some(id)
}

/// The earliest answer to a visible trust question, unless another key restarts the wait.
pub fn trust_ready_at(ed: &Editor, id: PromptId) -> Option<Instant> {
    session(ed, id)
        .filter(|s| !s.awaiting_display)?
        .trust
        .as_ref()?
        .ready_at()
}

pub(super) fn trust_offers(ed: &Editor, id: PromptId, name: &str) -> bool {
    session(ed, id)
        .and_then(|s| s.trust.as_ref())
        .is_some_and(|trust| trust.offers(name))
}

/// An unrelated key restarts the quiet period without exposing the window below.
pub(super) fn trust_key(cx: &mut Cx<'_>, id: PromptId) -> bool {
    let now = cx.services().clock.now();
    let Some(trust) = session_mut(cx.editor(), id).and_then(|s| s.trust.as_mut()) else {
        return false;
    };
    if trust.since.is_some() {
        trust.since = Some(now);
    }
    true
}

pub fn is_secret(ed: &Editor, id: PromptId) -> bool {
    session(ed, id).is_some_and(|s| s.secret.is_some())
}

/// Also covers key reads inside a secret prompt. Keep these keys out of lossage, macros and messages.
pub fn is_masked(ed: &Editor, view: ViewId) -> bool {
    of_view(ed, view).is_some_and(|id| masks(ed, id))
}

pub fn in_secret(ed: &Editor, inv: &Invocation) -> bool {
    inv.prompt.is_some_and(|id| masks(ed, id))
}

fn masks(ed: &Editor, id: PromptId) -> bool {
    session(ed, id).is_some_and(|s| s.masked)
}

/// The last repeatable command that acted on this prompt. A picker's keys only choose its answer.
pub(super) fn repeatable(ed: &Editor, id: PromptId) -> Option<&Repeatable> {
    let session = session(ed, id).filter(|s| !s.kind.completes())?;
    session.commands.last_repeatable.as_ref()
}

pub(crate) fn exit_frame(ed: &Editor) -> Option<FrameId> {
    ed.frames.iter().find_map(|(frame, f)| {
        f.echo
            .prompts
            .iter()
            .any(|&id| session(ed, id).is_some_and(|s| s.exit_question))
            .then_some(frame)
    })
}

/// Quitting from the Dock may ask in one window while the user brings another forward.
pub fn question_elsewhere(ed: &Editor, frame: FrameId) -> Option<(FrameId, ViewId)> {
    if !ed.frames.get(frame)?.echo.prompts.is_empty() {
        return None;
    }
    let shown =
        |id: FrameId| crate::server::frontend_of(ed, id).is_some() && !crate::server::quick_hidden(ed, id);
    ed.frames
        .iter()
        .filter(|(id, _)| *id != frame && shown(*id))
        .find_map(|(id, f)| {
            let prompt = *f.echo.prompts.last().filter(|_| !f.echo.away)?;
            session(ed, prompt).filter(|s| s.exit_question && !s.kind.reads_line())?;
            Some((id, ed.prompts.get(prompt)?.view))
        })
}

pub(crate) fn watch_mask(
    ed: &mut Editor,
    id: PromptId,
    hidden: impl Fn(&mut Editor) -> bool + 'static,
) -> Rc<Cell<bool>> {
    let masked = Rc::new(Cell::new(is_secret(ed, id)));
    if let Some(s) = session_mut(ed, id).filter(|s| !s.masked) {
        let result = Rc::clone(&masked);
        s.mask_when = Some(Rc::new(move |ed| {
            result.set(result.get() || hidden(ed));
            result.get()
        }));
    }
    masked
}

pub(crate) fn watching(ed: &Editor, view: ViewId) -> bool {
    of_view(ed, view)
        .and_then(|id| session(ed, id))
        .is_some_and(|s| s.mask_when.is_some())
}

/// The label and stars move cursors without changing where a pending paste belongs.
pub(crate) struct MaskTransition {
    pub before: (Version, Cursors),
    pub after: (Version, Cursors),
}

fn check_mask(cx: &mut Cx<'_>, id: PromptId) -> Option<()> {
    let ed = cx.editor();
    let check = session(ed, id)?.mask_when.clone()?;
    if !check(ed) {
        return None;
    }
    let prompt = ed.prompts.get(id)?;
    let (buffer, view) = (prompt.buffer, prompt.view);
    let before = (input_version(ed, id)?, Cursors::of(ed.views.get(view)?));
    crate::command::lossage::forget_view(ed, view);
    crate::command::kbd_macro::forget_view(ed, view);
    let text = input(ed, id)?;
    let b = ed.buffers.get_mut(buffer)?;
    b.flags.insert(BufferFlags::SECRET);
    b.set_history_policy(HistoryPolicy::None);
    set_history(ed, id, super::history::NONE, None);
    let start = session(ed, id)?.input_start;
    let synced = write_stars(cx, id, start, text.chars().count()).ok()?;
    let s = session_mut(cx.editor(), id)?;
    s.mask_when = None;
    s.masked = true;
    s.secret = Some(Secret { text, synced });
    let _ = set_label(cx, id, "Password: ");
    let ed = cx.editor();
    let after = (input_version(ed, id)?, Cursors::of(ed.views.get(view)?));
    let b = ed.buffers.get_mut(buffer)?;
    b.ext.insert(MaskTransition { before, after });
    Some(())
}

/// Mask typed characters before the batch publishes anything.
pub(crate) fn sync_secrets(cx: &mut Cx<'_>) {
    let Some(sessions) = cx.editor().ext.get::<Sessions>() else {
        return;
    };
    let secret: SmallVec<[PromptId; 1]> = sessions
        .map
        .iter()
        .filter(|(_, s)| s.secret.is_some() || s.mask_when.is_some())
        .map(|(id, _)| *id)
        .collect();
    for id in secret {
        sync_secret(cx, id);
    }
}

pub(crate) fn sync_secret_of(cx: &mut Cx<'_>, view: ViewId) {
    if let Some(id) = of_view(cx.editor(), view).filter(|id| is_secret(cx.editor(), *id)) {
        sync_secret(cx, id);
    }
}

fn sync_secret(cx: &mut Cx<'_>, id: PromptId) -> Option<String> {
    check_mask(cx, id);
    let ed = cx.editor();
    let buffer = ed.prompts.get(id)?.buffer;
    ed.flush(buffer);
    let session = session(ed, id)?;
    let (secret, start) = (session.secret.as_ref()?, session.input_start);
    let b = ed.buffers.get(buffer)?;
    let version = b.version();
    if version == secret.synced {
        return Some(secret.text.clone());
    }
    // If the change log dropped edits, the remaining `*`s cannot identify the original characters.
    let typed = b
        .changes()
        .since(secret.synced)
        .map(|changes| typed_into(&secret.text, &changes, start));
    let Some(text) = typed else {
        tracing::warn!(target: "ned_core", "a secret prompt lost track of its input; it starts again");
        if set_input(cx, id, "").is_ok() {
            crate::edit::commit::commit_buffer(cx, buffer);
            let ed = cx.editor();
            let synced = ed.buffers.get(buffer).map_or(version, |b| b.version());
            if let Some(secret) = session_mut(ed, id).and_then(|s| s.secret.as_mut()) {
                secret.text.clear();
                secret.synced = synced;
            }
        }
        tell(cx, id, "[Secret lost: type it again]");
        return Some(String::new());
    };
    let synced = match write_stars(cx, id, start, text.chars().count()) {
        Ok(synced) => synced,
        Err(err) => {
            // Left unsynced, the next sync reads the same changes again.
            tracing::warn!(target: "ned_core", "a secret prompt cannot hide its input: {err}");
            return Some(text);
        }
    };
    if let Some(secret) = session_mut(cx.editor(), id).and_then(|s| s.secret.as_mut()) {
        secret.text.clone_from(&text);
        secret.synced = synced;
    }
    Some(text)
}

fn typed_into(old: &str, changes: &ChangeSet, start: Pos) -> String {
    let chars: Vec<char> = old.chars().collect();
    let mut text = String::with_capacity(old.len());
    let mut at = 0;
    for edit in changes.edits() {
        // A `*` is one byte: the edit's range in the input counts characters of the secret.
        let from = edit.at.start.saturating_sub(start).clamp(at, chars.len());
        let to = edit.at.end.saturating_sub(start).clamp(from, chars.len());
        text.extend(&chars[at..from]);
        text.push_str(&edit.text);
        at = to;
    }
    text.extend(&chars[at..]);
    text
}

fn write_stars(cx: &mut Cx<'_>, id: PromptId, start: Pos, count: usize) -> Result<Version, EditError> {
    let ed = cx.editor();
    let (buffer, view) = ed
        .prompts
        .get(id)
        .map(|p| (p.buffer, p.view))
        .ok_or(EditError::NoBuffer)?;
    let b = ed.buffers.get(buffer).ok_or(EditError::NoBuffer)?;
    let text = b.text();
    let start = start.min(text.len());
    let input = text.slice(start..text.len()).to_string();
    if input.len() == count && input.chars().all(|c| c == SECRET_CHAR) {
        return Ok(b.version());
    }
    // Every character becomes one byte: a position keeps its place among the characters.
    let to_stars = |pos: Pos| match pos.checked_sub(start) {
        Some(offset) => start + input.get(..offset).map_or(count, |before| before.chars().count()),
        None => pos,
    };
    let sels: SmallVec<[Selection; 1]> = ed
        .views
        .get(view)
        .map(|v| {
            v.sels
                .as_slice()
                .iter()
                .map(|s| Selection {
                    head: to_stars(s.head),
                    mark: s.mark.map(to_stars),
                    ..*s
                })
                .collect()
        })
        .unwrap_or_default();
    let stars: String = std::iter::repeat_n(SECRET_CHAR, count).collect();
    {
        let mut tx = cx.edit_with(
            buffer,
            crate::edit::Origin::Provider,
            crate::edit::Caps::WRITABLE | crate::edit::Caps::NO_UNDO,
        )?;
        tx.replace(start..start + input.len(), &stars)?;
    }
    let ed = cx.editor();
    ed.flush(buffer);
    if let Some(v) = ed.views.get_mut(view) {
        for (i, sel) in sels.into_iter().enumerate() {
            v.sels.set(i, sel);
        }
    }
    crate::edit::commit::commit_buffer(cx, buffer);
    cx.editor()
        .buffers
        .get(buffer)
        .map(|b| b.version())
        .ok_or(EditError::NoBuffer)
}

/// A killed prompt buffer leaves its asker waiting until we cancel the prompt.
pub(crate) fn sweep(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let gone: SmallVec<[PromptId; 1]> = ed
        .prompts
        .iter()
        .filter(|(_, p)| !ed.views.contains_key(p.view) || ed.buffers.get(p.buffer).is_none())
        .map(|(id, _)| id)
        .collect();
    for id in gone {
        close(cx, id, None);
    }
}

pub fn default(ed: &Editor, id: PromptId) -> Option<Arc<str>> {
    session(ed, id)?.default.clone()
}

/// Keep the starting directory selected so `prompt.submit_input` accepts it unchanged.
pub fn seed_answers(ed: &Editor, id: PromptId) -> bool {
    session(ed, id).is_some_and(|s| s.seed_answers)
}

/// Return raw input so the reader can split the list before expanding paths.
pub fn read_file_list(ed: &mut Editor, id: PromptId) {
    if let Some(s) = session_mut(ed, id)
        && matches!(
            s.kind,
            Kind::File {
                must_exist: false,
                ..
            }
        )
    {
        s.kind = Kind::Source;
    }
}

pub fn joined(ed: &Editor, id: PromptId) -> Option<Arc<str>> {
    session(ed, id)?.joins.clone()
}

pub fn asked_map(ed: &Editor, id: PromptId) -> Option<Arc<str>> {
    session(ed, id)?.asked_map.clone()
}

pub fn local_map(ed: &Editor, b: BufferId) -> Option<KeymapId> {
    ed.ext.get::<Sessions>()?.keymaps.get(&b).copied()
}

pub fn set_local_map(ed: &mut Editor, id: PromptId, map: KeymapId) -> bool {
    let Some(buffer) = ed.prompts.get(id).map(|p| p.buffer) else {
        return false;
    };
    sessions(ed).keymaps.insert(buffer, map);
    ed.routing_changed(RouteChange::Keymap);
    true
}

pub fn history(ed: &Editor, id: PromptId) -> Option<Arc<str>> {
    session(ed, id)?.history.as_ref().map(History::name)
}

pub fn history_entries(ed: &Editor, store: &StoreService, id: PromptId) -> Option<Vec<Arc<str>>> {
    Some(session(ed, id)?.history.as_ref()?.read(store))
}

/// A prompt with history supplied by another process can open before the list arrives.
pub fn defer_history(ed: &mut Editor, id: PromptId, load: HistoryLoader) {
    if let Some(s) = session_mut(ed, id) {
        s.history_loader = Some(load);
    }
}

pub(super) fn history_loader(ed: &Editor, id: PromptId) -> Option<HistoryLoader> {
    session(ed, id)?.history_loader.clone()
}

/// `recent` also records answers without adding its other entries to prompt navigation.
pub fn set_history(ed: &mut Editor, id: PromptId, name: &str, recent: Option<Arc<str>>) -> bool {
    let Some(s) = session_mut(ed, id) else {
        return false;
    };
    if name == super::history::NONE {
        s.history = None;
        s.history_loader = None;
    } else if s.history.as_ref().is_none_or(|h| *h.name() != *name) {
        s.history = Some(History::new(Arc::from(name)));
        s.history_loader = None;
    }
    s.recent_history = recent;
    true
}

/// `prompt.history_next` offers `future` past the prompt's own input.
pub fn set_history_view(
    ed: &mut Editor,
    id: PromptId,
    view: Option<super::history::HistoryView>,
    future: Rc<[Arc<str>]>,
) -> bool {
    let Some(s) = session_mut(ed, id) else {
        return false;
    };
    let Some(history) = s.history.as_mut() else {
        return false;
    };
    s.history_loader = None;
    history.set_view(view, future);
    true
}

/// Project file pickers read relative names without writing them back into file history.
pub fn set_history_adds(ed: &mut Editor, id: PromptId, adds: bool) -> bool {
    let Some(s) = session_mut(ed, id) else {
        return false;
    };
    s.history_adds = adds;
    true
}

/// Refit the chain before the echo area measures the prompt at its new width.
pub(super) fn fit_to_width(cx: &mut Cx<'_>, id: PromptId, cols: Option<u32>) {
    let ed = cx.editor();
    let Some(s) = session_mut(ed, id) else {
        return;
    };
    if s.label.cols == cols || s.label.chain.is_empty() {
        return;
    }
    s.label.cols = cols;
    let shown = s.label.fit(&s.label.own, s.kind.reads_line());
    let completer = s.completer.clone();
    if let Some(buffer) = ed.prompts.get(id).map(|p| p.buffer) {
        ed.flush(buffer);
    }
    if shown_label(ed, id).as_deref() == Some(shown.text.as_str()) {
        return;
    }
    if let Some(completer) = completer {
        if let Some(s) = session_mut(ed, id) {
            s.label.resized = Some(shown.text);
        }
        completer.redraw_label(cx, id);
        return;
    }
    if let Err(err) = replace_label(cx, id, &shown) {
        tracing::warn!(target: "ned_core", "a prompt cannot fit its label: {err}");
    }
}

pub fn set_label(cx: &mut Cx<'_>, id: PromptId, label: &str) -> Result<(), EditError> {
    let s = session(cx.editor(), id).ok_or(EditError::NoBuffer)?;
    let shown = s.label.fit(label, s.kind.reads_line());
    replace_label(cx, id, &shown)?;
    if let Some(s) = session_mut(cx.editor(), id) {
        label.clone_into(&mut s.label.own);
        s.label.resized = None;
    }
    Ok(())
}

fn replace_label(cx: &mut Cx<'_>, id: PromptId, shown: &ShownLabel) -> Result<(), EditError> {
    let ed = cx.editor();
    let prompt = ed.prompts.get(id).ok_or(EditError::NoBuffer)?;
    let (buffer, view) = (prompt.buffer, prompt.view);
    let s = session(ed, id).ok_or(EditError::NoBuffer)?;
    let input_start = s.input_start;
    let patches = shown.patches(ed);
    // A label edit must not be read back as part of the secret on the next sync.
    if s.secret.is_some() {
        sync_secret(cx, id);
    }
    {
        let mut tx = cx.edit_with(
            buffer,
            crate::edit::Origin::Provider,
            crate::edit::Caps::WRITABLE | crate::edit::Caps::NO_UNDO,
        )?;
        tx.replace(0..input_start, &shown.text)?;
        for (range, patch) in patches {
            tx.set_span(range, patch)?;
        }
    }
    let version = crate::edit::commit::commit_buffer(cx, buffer);
    let ed = cx.editor();
    if let Some(s) = session_mut(ed, id) {
        s.indicator = shown.indicator;
        s.input_start = shown.text.len();
        if let (Some(secret), Some(version)) = (&mut s.secret, version) {
            secret.synced = version;
        }
    }
    // A cursor at the input's start can move to the start of the replacement.
    keep_in_input(ed, view);
    Ok(())
}

pub fn input_start(ed: &Editor, view: ViewId) -> Option<Pos> {
    let id = of_view(ed, view)?;
    session(ed, id).map(|s| s.input_start)
}

/// Clamp after motion so typing cannot hit the read-only label.
pub(crate) fn keep_in_input(ed: &mut Editor, view: ViewId) {
    let Some(start) = input_start(ed, view) else {
        return;
    };
    if let Some(v) = ed.views.get_mut(view) {
        v.sels.update(|_, s| {
            s.head = s.head.max(start);
            s.mark = s.mark.map(|mark| mark.max(start));
        });
    }
}

/// Resolves, with an error, when open prompt `id` closes.
pub(crate) fn closed(ed: &mut Editor, id: PromptId) -> Option<oneshot::Receiver<()>> {
    let (closing, closed) = oneshot::channel();
    session_mut(ed, id)?.closing.push(closing);
    Some(closed)
}

pub fn innermost(ed: &Editor, frame: FrameId) -> Option<PromptId> {
    ed.frames.get(frame)?.echo.prompts.last().copied()
}

pub fn of_view(ed: &Editor, view: ViewId) -> Option<PromptId> {
    ed.prompts.iter().find(|(_, p)| p.view == view).map(|(id, _)| id)
}

pub(crate) fn prompt_of(ed: &Editor, inv: &Invocation) -> Option<PromptId> {
    of_view(ed, inv.view).or_else(|| innermost(ed, inv.frame))
}

/// Secret input reads as `*`s. Only `prompt.submit` returns the text.
pub fn input(ed: &Editor, id: PromptId) -> Option<String> {
    let prompt = ed.prompts.get(id)?;
    let text = ed.buffers.get(prompt.buffer)?.text();
    let session = session(ed, id)?;
    let start = session.input_start.min(text.len());
    let input = text.slice(start..text.len()).to_string();
    Some(match session.secret {
        Some(_) => std::iter::repeat_n(SECRET_CHAR, input.chars().count()).collect(),
        None => input,
    })
}

pub fn set_input(cx: &mut Cx<'_>, id: PromptId, input: &str) -> Result<(), EditError> {
    let ed = cx.editor();
    let (buffer, view) = ed
        .prompts
        .get(id)
        .map(|p| (p.buffer, p.view))
        .ok_or(EditError::NoBuffer)?;
    let start = session(ed, id)
        .map(|s| s.input_start)
        .ok_or(EditError::NoBuffer)?;
    ed.flush(buffer);
    let end = ed
        .buffers
        .get(buffer)
        .map(|b| b.text().len())
        .ok_or(EditError::NoBuffer)?;
    cx.edit(buffer)?.replace(start..end, input)?;
    let ed = cx.editor();
    ed.flush(buffer);
    if let Some(v) = ed.views.get_mut(view) {
        v.sels = SelectionSet::new(start + input.len());
    }
    Ok(())
}

/// Call [`refuse_unread`] before committing. Completion can make the input longer than what was shown.
pub fn accept(cx: &mut Cx<'_>, id: PromptId, answer: ArgValue) {
    if awaiting_display(cx.editor(), id) {
        return;
    }
    if session(cx.editor(), id).is_some_and(|s| s.trust.is_some()) {
        // Scripted input can supply the raw key instead of dispatching its command.
        let name = match answer {
            ArgValue::Text(name) => Some(name),
            ArgValue::Keys(keys) => keys.keys().first().and_then(|&key| {
                let ed = cx.editor();
                let map = session(ed, id)?.asked_map.as_deref()?;
                super::choice::answer_bound_to(ed, map, key)
            }),
            _ => None,
        };
        if let Some(name) = name {
            finish_choice(cx, id, name);
        } else {
            trust_key(cx, id);
        }
        return;
    }
    check_mask(cx, id);
    if let Some(input) = input(cx.editor(), id) {
        remember(cx, id, &input, Some(&answer));
        note_named_args(cx, id, &answer, &input);
    }
    close(cx, id, Some(Ok(answer)));
}

#[derive(Debug, Default)]
struct NamedArgs(rustc_hash::FxHashMap<InvocationId, (CommandId, Args)>);

fn note_named_args(cx: &mut Cx<'_>, id: PromptId, answer: &ArgValue, input: &str) {
    let ArgValue::Command(command) = *answer else {
        return;
    };
    let ed = cx.editor();
    let asker = session(ed, id).and_then(|s| s.asker.inv);
    let named = asker
        .zip(crate::help::call_named(ed, input.trim()))
        .and_then(|(inv, (named, args))| {
            (named == command && !args.0.is_empty()).then_some((inv, command, args))
        });
    if let Some(inv) = asker {
        forget_named_args(ed, inv);
    }
    if let Some((inv, command, args)) = named {
        ed.ext
            .get_or_default::<NamedArgs>()
            .0
            .insert(inv, (command, args));
    }
}

/// A command name can supply arguments, e.g. `python-mode` runs `mode.set_major` with `python`.
pub fn named_args(ed: &mut Editor, inv: InvocationId, command: CommandId) -> Option<Args> {
    let pending = &mut ed.ext.get_mut::<NamedArgs>()?.0;
    if pending.get(&inv)?.0 != command {
        return None;
    }
    pending.remove(&inv).map(|(_, args)| args)
}

pub(crate) fn forget_named_args(ed: &mut Editor, inv: InvocationId) {
    if let Some(pending) = ed.ext.get_mut::<NamedArgs>() {
        pending.0.remove(&inv);
    }
}

pub fn dismiss(cx: &mut Cx<'_>, id: PromptId) {
    close(cx, id, Some(Err(CmdError::Cancelled)));
}

pub fn abort_innermost(cx: &mut Cx<'_>) -> bool {
    cx.editor()
        .focused_frame()
        .is_some_and(|frame| abort_in_frame(cx, frame))
}

pub fn abort_in_frame(cx: &mut Cx<'_>, frame: FrameId) -> bool {
    let Some(id) = innermost(cx.editor(), frame) else {
        return false;
    };
    close(cx, id, Some(Err(CmdError::Quit)));
    true
}

pub(crate) fn file_checks(ed: &Editor, id: PromptId) -> (bool, bool) {
    match session(ed, id).map(|s| &s.kind) {
        Some(Kind::File {
            dir_only, locations, ..
        }) => (*dir_only, *locations),
        _ => (false, false),
    }
}

fn input_version(ed: &mut Editor, id: PromptId) -> Option<Version> {
    let buffer = ed.prompts.get(id)?.buffer;
    ed.flush(buffer);
    Some(ed.buffers.get(buffer)?.version())
}

/// Accept only the input that was checked. Editing it leaves the prompt open, even on a failed check.
pub(crate) fn checked(
    cx: &mut Cx<'_>,
    id: PromptId,
    check: &FileCheck,
    found: Result<bool, CmdError>,
) -> Result<bool, CmdError> {
    let ed = cx.editor();
    let current =
        input_version(ed, id) == Some(check.version) && input(ed, id).as_ref() == Some(&check.input);
    if current {
        match found {
            Ok(true) => {
                remember(cx, id, &check.input, None);
                close(cx, id, None);
                return Ok(true);
            }
            Err(err) => {
                close(cx, id, None);
                return Err(err);
            }
            Ok(false) => {}
        }
    }
    let Some(session) = session_mut(ed, id) else {
        return Ok(false);
    };
    session.lane_open = true;
    let inv = session.asker.inv;
    lane_opened(cx, inv);
    if current {
        tell(cx, id, "[No match]");
    }
    Ok(false)
}

enum Decision {
    Accept(ArgValue),
    Check(ArgValue),
    Refuse(Arc<str>),
    AskYesNo,
}

/// Use the same invocation site for selected rows and typed names.
pub fn command_answer<'a>(ed: &'a Editor, id: PromptId, input: &str) -> Result<CommandId, &'a str> {
    const NO_MATCH: &str = "[No match]";
    let command = crate::help::command_named(ed, input.trim()).ok_or(NO_MATCH)?;
    let def = ed.reg.commands.get(command).ok_or(NO_MATCH)?;
    let buffer = ed
        .prompts
        .get(id)
        .and_then(|p| ed.buffers.get(p.buffer))
        .ok_or(NO_MATCH)?;
    // An exact name can still reach dispatch for its system-specific refusal.
    if def.unavailable.is_none()
        && let Some(here) = buffer.ext.get::<crate::command::CommandContext>()
        && !here.accepts(def)
    {
        return Err(if def.flags.contains(crate::CmdFlags::PLACEHOLDER) {
            &def.doc
        } else {
            NO_MATCH
        });
    }
    Ok(command)
}

fn decide(ed: &Editor, id: PromptId, input: &str) -> Option<Decision> {
    let session = session(ed, id)?;
    Some(match &session.kind {
        Kind::Text => Decision::Accept(ArgValue::Text(Arc::from(input))),
        Kind::File {
            must_exist,
            locations,
            ..
        } => {
            // A share's start (`//` on Windows) names no folder yet: no answer.
            let rest = &input[ned_platform::path::restart_in(input, Style::HOST)..];
            if ned_platform::path::is_share_start_in(rest, Style::HOST) {
                return Some(Decision::Refuse("[Incomplete]".into()));
            }
            let input = if input.is_empty() {
                session.default.as_deref().unwrap_or(input)
            } else {
                input
            };
            let path = if *locations && let Some((base, _)) = ned_base::FileLocation::split(input) {
                let mut path = file_of(base, &session.dir);
                path.as_mut_os_string().push(&input[base.len()..]);
                path
            } else {
                file_of(input, &session.dir)
            };
            match (must_exist, path.as_os_str().is_empty()) {
                (true, true) => Decision::Refuse("[No match]".into()),
                (true, false) => Decision::Check(ArgValue::Path(path)),
                (false, _) => Decision::Accept(ArgValue::Path(path)),
            }
        }
        Kind::Buffer { must_exist } => match buffer_answer(ed, session, input) {
            Some(b) => Decision::Accept(ArgValue::Buffer(b)),
            None if *must_exist => Decision::Refuse("[No match]".into()),
            None => Decision::Accept(ArgValue::Text(Arc::from(input))),
        },
        Kind::Command => match command_answer(ed, id, input) {
            Ok(c) => Decision::Accept(ArgValue::Command(c)),
            Err(why) => Decision::Refuse(why.into()),
        },
        // An explicit empty choice wins. Otherwise the default can be outside the choices.
        Kind::Choose(items) => match (items.iter().find(|i| ***i == *input), &session.default) {
            (Some(item), _) => Decision::Accept(ArgValue::Text(Arc::clone(item))),
            (None, Some(default)) if input.is_empty() => {
                Decision::Accept(ArgValue::Text(Arc::clone(default)))
            }
            (None, _) => Decision::Refuse("[No match]".into()),
        },
        Kind::Source => Decision::Accept(ArgValue::Text(Arc::from(input))),
        Kind::YesNo => Decision::AskYesNo,
        Kind::Char | Kind::Key { .. } => return None,
    })
}

/// Empty input takes the offered buffer, or the window's most recent other buffer when none was offered.
fn buffer_answer(ed: &Editor, session: &Session, input: &str) -> Option<BufferId> {
    if !input.is_empty() {
        return ed.buffers.by_name(input);
    }
    if let Some(name) = &session.default {
        return ed.buffers.by_name(name);
    }
    let window = ed.views.get(session.asker.origin)?;
    let current = window.buffer;
    window
        .history
        .previous
        .iter()
        .rev()
        .map(|e| e.buffer)
        .find(|b| *b != current && ed.buffers.get(*b).is_some())
        .or_else(|| {
            let defaults = crate::buffer::kind::Defaults::of(ed);
            ed.buffers
                .iter()
                .find(|(id, b)| *id != current && defaults.visibility(&b.props) == Visibility::Listed)
                .map(|(id, _)| id)
        })
}

/// `//` and `/~` restart a path. Windows preserves a share's leading `//`
/// and also accepts a drive after a separator as a fresh start.
/// Completion and submission share path restart rules. A remote name ending at its hops means home.
pub fn file_of(input: &str, dir: &Path) -> PathBuf {
    let active = &input[ned_platform::path::restart_in(input, Style::HOST)..];
    let input = ned_platform::path::prompt_path_in(active, Style::HOST);
    let input = &*input;
    // Joining incomplete `//` or `/wsl:` to `dir` on Windows would turn it into a local path.
    let share_start = ned_platform::path::is_share_start_in(input, Style::HOST);
    let awaits_host = ned_platform::fs::ssh::host_start(input) == Some(input.len());
    if share_start || awaits_host {
        return PathBuf::from(input);
    }
    let path = crate::files::visit::resolve_path(dir, Path::new(input));
    match RemoteName::parse(&path) {
        Some(name) if name.path().as_os_str().is_empty() => name.with_path(Path::new("~")).to_path(),
        _ => path,
    }
}

fn remember(cx: &mut Cx<'_>, id: PromptId, input: &str, answer: Option<&ArgValue>) {
    let Some(s) = session(cx.editor(), id).filter(|s| s.history_adds) else {
        return;
    };
    let Some(name) = s.history.as_ref().map(History::name) else {
        return;
    };
    let recent = s.recent_history.clone();
    if &*name == super::history::COMMANDS
        && let Some(ArgValue::Command(command)) = answer
        && cx.editor().reg.commands.get(*command).is_some_and(|def| {
            def.unavailable.is_some() || def.flags.contains(crate::command::CmdFlags::NO_HISTORY)
        })
    {
        return;
    }
    if let Some(recent) = recent {
        super::history::add_once(cx, &recent, input);
    }
    super::history::add(cx, &name, input);
}

pub(crate) fn submit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let id = prompt_of(cx.editor(), inv).ok_or_else(not_in_prompt)?;
    if refuse_unread(cx, id) {
        return Ok(());
    }
    refresh_subject(cx, id);
    let input = match sync_secret(cx, id) {
        Some(secret) => secret,
        None => input(cx.editor(), id).ok_or_else(not_in_prompt)?,
    };
    let ed = cx.editor();
    if let Some(check) = session(ed, id).and_then(|s| s.name_check.as_ref())
        && let Err(err) = super::clean_name(&input).and_then(|name| check(ed, name))
    {
        tell(cx, id, &err.to_string());
        return Ok(());
    }
    match decide(cx.editor(), id, &input).ok_or_else(|| CmdError::user("This prompt reads a key"))? {
        Decision::Accept(answer) => {
            remember(cx, id, &input, Some(&answer));
            note_named_args(cx, id, &answer, &input);
            close(cx, id, Some(Ok(answer)));
        }
        Decision::Check(answer) => check(cx, id, answer, input),
        Decision::Refuse(why) => tell(cx, id, &why),
        Decision::AskYesNo => remind_yes_no(cx, id),
    }
    Ok(())
}

/// Hold the asker's lane so keys typed after submission wait for validation.
fn check(cx: &mut Cx<'_>, id: PromptId, answer: ArgValue, input: String) {
    let ed = cx.editor();
    let Some(version) = input_version(ed, id) else {
        return;
    };
    let Some(session) = session_mut(ed, id) else {
        return;
    };
    let inv = session.asker.inv.filter(|_| session.lane_open);
    session.lane_open = false;
    // A closed channel means the asker stopped waiting; the prompt then goes with its token.
    let _ = session.reply.send(Reply::Check(FileCheck {
        answer,
        input,
        version,
    }));
    if let Some(inv) = inv {
        cx.gate().prompt_closed(inv);
    }
}

pub(crate) fn tell(cx: &mut Cx<'_>, id: PromptId, why: &str) {
    // A reminder about an invalid answer belongs to the question itself.
    let ed = cx.editor();
    if let Some(frame) = session(ed, id).map(|s| s.asker.frame)
        && innermost(ed, frame) == Some(id)
        && let Some(f) = ed.frames.get_mut(frame)
    {
        f.echo.message = Some(Arc::from(why));
    }
}

fn remind_yes_no(cx: &mut Cx<'_>, id: PromptId) {
    if let Some(text) = session(cx.editor(), id).and_then(|s| s.answer_label.as_ref()?.reminder.clone()) {
        tell(cx, id, &text);
    }
}

/// Expands only the fixed answer template. The question can contain a literal filename.
pub(super) fn refresh_label(core: &crate::AsyncCx, id: PromptId) -> Result<(), CmdError> {
    let changes = core.read(|r| {
        let ed = r.editor();
        let session = session(ed, id)?;
        let template = session.answer_label.as_ref()?;
        let view = ed.prompts.get(id)?.view;
        let mut names = KeyNames::live(r, core, view);
        let next = format!("{}{}", template.literal, names.substitute(&template.keys));
        if label(ed, id).as_deref() == Some(&next) {
            return None;
        }
        let reminder =
            matches!(session.kind, Kind::YesNo).then(|| names.substitute(ANSWER_YES_OR_NO).into_owned());
        Some((next, reminder))
    })?;
    if let Some((label, reminder)) = changes {
        core.update(|cx| {
            if let Some(template) = session_mut(cx.editor(), id).and_then(|s| s.answer_label.as_mut()) {
                template.reminder = reminder;
            }
            set_label(cx, id, &label)
        })?
        .map_err(|e| CmdError::user(e.to_string()))?;
    }
    Ok(())
}

fn refresh_subject(cx: &mut Cx<'_>, id: PromptId) {
    let ed = cx.editor();
    let Some(s) = session(ed, id) else { return };
    let Some(tracked) = &s.subject else { return };
    let Some(name) = ed.buffers.get(tracked.subject.buffer).map(|b| b.name().clone()) else {
        return;
    };
    if name == tracked.name {
        return;
    }
    let next = (tracked.subject.question)(&name);
    let prefill = tracked.prefill;
    let completer = s.completer.clone();
    let Some(buffer) = ed.prompts.get(id).map(|p| p.buffer) else {
        return;
    };
    ed.flush(buffer);
    let untouched = ed
        .buffers
        .get(buffer)
        .is_some_and(|b| Some(b.version()) == prefill);
    let current = label(ed, id).unwrap_or_default();
    let Some(s) = session_mut(ed, id) else { return };
    if let Some(tracked) = &mut s.subject {
        tracked.name = name.clone();
        tracked.prefill = None;
    }
    let mut label = next.clone();
    if let Some(template) = &mut s.answer_label {
        label.push_str(current.strip_prefix(&template.literal).unwrap_or_default());
        template.literal = next;
    }
    if set_label(cx, id, &label).is_err() {
        return;
    }
    if untouched && set_input(cx, id, &name).is_ok() {
        let ed = cx.editor();
        select_prefill(ed, id);
        let version = ed.buffers.get(buffer).map(|b| b.version());
        if let Some(tracked) = session_mut(ed, id).and_then(|s| s.subject.as_mut()) {
            tracked.prefill = version;
        }
    }
    if let Some(completer) = completer {
        completer.label_changed(cx, id, &label);
    }
}

fn refresh_answer_keys(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let open: SmallVec<[_; 1]> = ed
        .prompts
        .iter()
        .filter_map(|(id, p)| {
            let s = session(ed, id)?;
            (s.subject.is_some() || s.answer_label.is_some()).then_some((id, p.view))
        })
        .collect();
    for (id, view) in open {
        refresh_subject(cx, id);
        let Some(old) = session(cx.editor(), id)
            .and_then(|s| s.answer_label.as_ref())
            .map(|t| t.context.clone())
        else {
            continue;
        };
        let context = BindingContext::capture(cx.editor(), view);
        if context != old {
            if let Some(template) = session_mut(cx.editor(), id).and_then(|s| s.answer_label.as_mut()) {
                template.context = context;
            }
            cx.spawn(
                crate::runtime::task::TaskScope::QuitScoped,
                "prompt.answer_keys",
                move |core| {
                    Box::pin(async move {
                        let _ = refresh_label(&core, id);
                    })
                },
            );
        }
    }
}

const ANSWER_YES_OR_NO: &str = "Please answer \\[prompt.answer_yes] or \\[prompt.answer_no].";

pub(crate) fn not_in_prompt() -> CmdError {
    CmdError::user("Not in a prompt")
}

/// Advancing the quit generation here would cancel the outer prompt too.
pub(crate) fn abort(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let id = prompt_of(cx.editor(), inv).ok_or_else(not_in_prompt)?;
    close(cx, id, Some(Err(CmdError::Quit)));
    Ok(())
}

/// Close the outermost prompt first so none of the chain reappears on the way.
pub(crate) fn abort_all(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let id = prompt_of(ed, inv).ok_or_else(not_in_prompt)?;
    let mut chain = vec![id];
    while let Some(parent) = chain.last().and_then(|p| ed.prompts.get(*p)?.parent) {
        if chain.contains(&parent) {
            break;
        }
        chain.push(parent);
    }
    for id in chain.into_iter().rev() {
        close(cx, id, Some(Err(CmdError::Quit)));
    }
    Ok(())
}

pub fn started_from(ed: &Editor, inv: Option<InvocationId>, view: ViewId) -> Option<PromptId> {
    inv.and_then(|inv| launch::launched_from(ed, inv))
        .or_else(|| of_view(ed, view))
}

fn answer(cx: &mut Cx<'_>, inv: &Invocation, yes: bool) -> CmdResult {
    let ed = cx.editor();
    let id = prompt_of(ed, inv).ok_or_else(not_in_prompt)?;
    if !session(ed, id).is_some_and(|s| matches!(s.kind, Kind::YesNo)) {
        return Err(CmdError::user("Not a yes-or-no prompt"));
    }
    if awaiting_display(ed, id) {
        return Ok(());
    }
    close(cx, id, Some(Ok(ArgValue::Bool(yes))));
    Ok(())
}

pub(crate) fn answer_yes(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    answer(cx, inv, true)
}

pub(crate) fn answer_no(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    answer(cx, inv, false)
}

/// A bound answer returns its command name so rebinding the key preserves its meaning.
pub(crate) fn answer_choice(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let id = prompt_of(ed, inv).ok_or_else(not_in_prompt)?;
    let asks = session(ed, id)
        .is_some_and(|s| matches!(s.kind, Kind::Key { sequence: false }) && s.asked_map.is_some());
    if !asks {
        return Err(CmdError::user("Not in a question"));
    }
    let name = Arc::clone(ed.reg.commands.name_of(inv.command).ok_or_else(not_in_prompt)?);
    finish_choice(cx, id, name);
    Ok(())
}

fn finish_choice(cx: &mut Cx<'_>, id: PromptId, name: Arc<str>) {
    if awaiting_display(cx.editor(), id) {
        return;
    }
    let now = cx.services().clock.now();
    if let Some(trust) = session_mut(cx.editor(), id).and_then(|s| s.trust.as_mut()) {
        // A key before the first frame must never start the clock.
        let accepts = trust.accepts(&name, now);
        trust.since = trust.since.map(|_| now);
        if !accepts {
            return;
        }
        if &*name == super::choice::YES && !super::echo::shows_whole(cx, id) {
            unread(cx, id);
            return;
        }
    }
    close(cx, id, Some(Ok(ArgValue::Text(name))));
}

pub(crate) fn refuse(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let id = prompt_of(cx.editor(), inv).ok_or_else(not_in_prompt)?;
    remind_yes_no(cx, id);
    Ok(())
}

pub(crate) fn key_reader(
    ed: &Editor,
    inv: &Invocation,
) -> Option<(PromptId, Kind, SmallVec<[Key; 4]>, ViewId)> {
    let id = prompt_of(ed, inv)?;
    let session = session(ed, id)?;
    Some((
        id,
        session.kind.clone(),
        session.keys.clone(),
        session.asker.origin,
    ))
}

pub(crate) fn read_prefix(cx: &mut Cx<'_>, id: PromptId, keys: SmallVec<[Key; 4]>) {
    let Some(session) = session_mut(cx.editor(), id) else {
        return;
    };
    let shown = keys.iter().map(ToString::to_string).collect::<Vec<_>>().join(" ");
    session.keys = keys;
    if let Err(err) = set_input(cx, id, &format!("{shown}-")) {
        tracing::warn!(target: "ned_core", "a key prompt cannot echo its keys: {err}");
    }
}

pub(crate) fn walk_history(
    cx: &mut Cx<'_>,
    id: PromptId,
    step: impl FnOnce(&mut History, &StoreService, &str) -> Result<String, &'static str>,
) -> Result<String, &'static str> {
    // `prompt.history_next` returns to a refined search's whole input, both filter and frozen query.
    let completer = cx.editor().reg.hooks.prompt_completer.clone();
    let current = completer
        .and_then(|c| c.whole_input(cx.editor(), id))
        .or_else(|| input(cx.editor(), id))
        .unwrap_or_default();
    let store = cx.services().store.clone();
    let session = session_mut(cx.editor(), id).ok_or("No history")?;
    let history = session.history.as_mut().ok_or("No history")?;
    step(history, &store, &current)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.background("prompt.answer_keys", refresh_answer_keys);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_history_respects_the_selected_commands_flags() {
        use crate::prompt::{Asker, history, open_in};
        let t = crate::server::tests::TestCore::new();
        let local = tokio::task::LocalSet::new();
        let _guard = local.enter();
        let asker = Asker::for_task(&t.core, ned_base::CancelToken::detached())
            .unwrap()
            .unwrap();
        let spec = ArgSpec::Command {
            prompt: "Command: ".into(),
            query: crate::command::CommandQuery::All,
        };
        let (id, _) = open_in(&t.core, &asker, &spec, None, None, None, None).unwrap();
        t.update(|cx| {
            for name in ["prefix.universal", "file.recover_session"] {
                let cmd = cx.editor().reg.commands.id(name).unwrap();
                remember(cx, id, name, Some(&ArgValue::Command(cmd)));
            }
            assert_eq!(
                history::entries(cx, history::COMMANDS),
                [Arc::<str>::from("file.recover_session")]
            );
        });
    }

    #[test]
    fn another_invocation_cannot_consume_named_arguments() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let ed = cx.editor();
            let id = ed.cmdloop.new_invocation();
            let other = ed.cmdloop.new_invocation();
            let cmd = ed.reg.commands.id("prefix.universal").unwrap();
            ed.ext
                .get_or_default::<NamedArgs>()
                .0
                .insert(id, (cmd, Args::default()));
            assert!(named_args(ed, other, cmd).is_none());
            let other_cmd = ed.reg.commands.id("prefix.negative").unwrap();
            assert!(named_args(ed, id, other_cmd).is_none());
            assert!(named_args(ed, id, cmd).is_some());
        });
    }

    #[test]
    fn file_names_restart_at_double_slashes_and_tildes() {
        let dir = Path::new("/work/src");
        assert_eq!(
            file_of("/work/src/main.rs", dir),
            PathBuf::from("/work/src/main.rs")
        );
        assert_eq!(file_of("/work/src//etc/hosts", dir), PathBuf::from("/etc/hosts"));
        assert_eq!(file_of("lib.rs", dir), PathBuf::from("/work/src/lib.rs"));
        if let Some(home) = ned_platform::dirs::home() {
            let expected = home.join("notes");
            assert_eq!(
                file_of("/work/src/~/notes", dir).to_string_lossy(),
                ned_platform::path::shown(&expected)
            );
        }
        assert_eq!(file_of("", dir), dir, "an empty input names the directory");
        assert_eq!(
            file_of("lib/", dir),
            PathBuf::from("/work/src/lib/"),
            "a directory part"
        );
        assert_eq!(file_of("/work//etc/", dir), PathBuf::from("/etc/"));
    }

    #[test]
    fn a_remote_name_without_a_path_is_the_hosts_home() {
        let dir = Path::new("/work/src");
        let read = |input: &str| file_of(input, dir).into_os_string();
        assert_eq!(read("/ssh:h:"), "/ssh:h:~", "TRAMP's home");
        assert_eq!(read("/ssh:me@h|ssh:in:"), "/ssh:me@h|ssh:in:~");
        assert_eq!(read("/ssh:h:/"), "/ssh:h:/", "the root");
        assert_eq!(read("/ssh:h:notes"), "/ssh:h:notes");
        assert_eq!(read("/ssh:"), "/ssh:", "no host yet");
    }
}
