// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Editable lists protect the gaps between fields. Only an open session takes edits.
//! Commit and abort queue outstanding changes and close the list before the first wait.
//! Dropping the wait leaves the operation running.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::panic::AssertUnwindSafe;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::FutureExt;
use futures_util::future::LocalBoxFuture;
use ned_base::{
    AnchorId, BufferId, CancelToken, InvocationId, ItemKey, KeymapId, ModeId, NamespaceId, Pos, StateId,
    SubId, UnitId,
};
use ned_display::Key;
use ned_platform::fs::Stat;
use ned_text::{
    AnchorTree, ChangeSet, Chunks, Decoration, Gravity, MergeKey, Selection, SpanKeys, SpanPatch, SpanProps,
    SpanTree, Sticky, Text,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use tokio::sync::{mpsc, oneshot};

use super::{REJECTED_FACE, behavior_of, grammar, provider};
use crate::buffer::lifecycle::{KeepUnsaved, PLAIN};
use crate::buffer::provider::Refresh;
use crate::buffer::{Buffer, BufferFlags};
use crate::command::StaticPlace;
use crate::command::args::{ArgValue, Args};
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx, ReadCx};
use crate::decor;
use crate::edit::commit::{self, BufferChange};
use crate::edit::open_tx::{Caps, EditError, Origin};
use crate::editor::{Editor, RouteChange};
use crate::event::bus::{Scope, Subscription};
use crate::event::kinds::EventKind;
use crate::files::save::EditedFile;
use crate::modal;
use crate::modal::state::StateKind;
use crate::prompt::keys::char_of;
use crate::prompt::{Asker, ask_about_buffer};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::task::{self, TaskScope};
use crate::value::{Callback, Handle, Value};

pub const REJECTED_NAMESPACE: &str = "list-edit";

const GUARD_MARK: &str = "list-guard";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FieldSpec {
    pub range: Range<Pos>,
    pub item: Option<ItemKey>,
    pub input: FieldInput,
}

impl FieldSpec {
    pub fn new(range: Range<Pos>, item: Option<ItemKey>) -> Self {
        Self {
            range,
            item,
            input: FieldInput::Insert,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum FieldInput {
    #[default]
    Insert,
    /// One character set per position. Space toggles between `-` and the first character.
    /// Invalid characters still advance point. Deletion writes `-` to preserve field width.
    Overwrite(Arc<[Arc<str>]>),
}

/// Bind permission characters individually so modal commands cannot take them.
pub const OVERWRITE_MAP: &str = "fixed-width-field";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FieldEdit {
    /// The field's index in [`EditTarget::fields`].
    pub field: usize,
    pub item: Option<ItemKey>,
    /// The text being replaced. A retry starts from the last accepted edit.
    pub old: Arc<str>,
    pub new: Arc<str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EditPolicy {
    OnCommit,
    /// On commit, keeping refused edits open for correction or abort.
    Retry,
    Live,
    /// At each edit, keeping refused edits open for correction or abort.
    LiveRetry,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitReport {
    pub applied: usize,
    /// Fields refused (their index in [`EditTarget::fields`]), with the reason.
    pub rejected: Vec<(usize, Arc<str>)>,
    /// Unsaved fields count as applied. Retrying would apply their changes twice.
    pub unsaved: Vec<(usize, Arc<str>)>,
}

impl CommitReport {
    pub async fn save_files(
        &mut self,
        core: &AsyncCx,
        files: Vec<(EditedFile, Vec<usize>)>,
        cancel: &CancelToken,
        command: &str,
    ) -> Vec<(BufferId, Stat)> {
        let mut written = Vec::new();
        for (file, fields) in files {
            let id = file.buffer;
            match file.save_with_stat(core, cancel).await {
                Ok((_, Some(stat))) => written.push((id, stat)),
                Ok((_, None)) => {}
                Err(err) => {
                    report(core, command, &err);
                    let why: Arc<str> = Arc::from(err.to_string());
                    self.unsaved
                        .extend(fields.into_iter().map(|field| (field, Arc::clone(&why))));
                }
            }
        }
        written
    }
}

pub trait EditTarget {
    /// Fields may arrive unsorted. Invalid ranges and overlaps are skipped.
    /// Leave a gap between fields. A shared insertion point makes setup fail.
    fn fields(&self, cx: &ReadCx<'_>, buf: BufferId) -> Vec<FieldSpec>;

    /// Called once the session's guards are in place, before the first edit.
    fn armed(&self, _ed: &mut Editor, _buf: BufferId) {}

    fn policy(&self) -> EditPolicy;

    fn single_line(&self) -> bool {
        false
    }

    fn commit(&self, cx: AsyncCx, edits: Vec<FieldEdit>) -> LocalBoxFuture<'static, CommitReport>;

    /// After a successful commit closes the session, finish any work that depends on it.
    fn committed(&self, _cx: AsyncCx, _cancel: CancelToken) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async { Ok(()) })
    }

    /// Check whether the target can still undo its edits before restoring the list.
    fn check_abort(&self, _ed: &Editor) -> CmdResult {
        Ok(())
    }

    /// Propagates one edit of a `Live` target; called from the session's queue with no borrow held.
    fn live(&self, cx: AsyncCx, e: FieldEdit) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        let _ = (cx, e);
        Box::pin(async { Ok(()) })
    }

    /// Called only after a successful reversal and the end of the session.
    fn aborted(&self, _cx: &mut Cx<'_>) -> CmdResult {
        Ok(())
    }

    /// Runs before any deferred refresh, when text outside fields can change again.
    fn ended(&self, _cx: &mut Cx<'_>, _buf: BufferId) {}

    /// Replaces the major chain during editing. Defaults to [`grammar::EDIT_MAP`].
    fn keymap(&self) -> Option<&str> {
        None
    }

    /// Overrides [`EditTarget::keymap`] in command states.
    fn command_keymap(&self) -> Option<&str> {
        None
    }
}

#[derive(Clone, Debug)]
struct Field {
    /// Its index in what the target's `fields` returned.
    index: usize,
    item: Option<ItemKey>,
    original: Range<Pos>,
    /// The text last queued (`Live`) or already applied in a partial commit (`Retry`).
    last: Option<Arc<str>>,
    input: FieldInput,
}

/// Gap `i` ends where field `i` starts. Offsets within a gap stay valid because gaps are read-only.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Guard {
    gap: usize,
    offset: Range<Pos>,
    marked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Closed,
    Arming,
    Open,
    Committing,
    Aborting,
    /// The target has finished. Keep the list closed until the last batch of guards is gone.
    Done,
}

impl Phase {
    fn refusal(self) -> Option<&'static str> {
        match self {
            Phase::Closed | Phase::Open => None,
            Phase::Arming => Some("The list is being made editable"),
            Phase::Committing | Phase::Aborting => Some("A commit or an abort of this list is under way"),
            Phase::Done => Some("The list's edit session is ending"),
        }
    }
}

/// Guards set or cleared per update to stay within the 16 ms core batch budget on large lists.
const GUARD_SLICE: usize = 2048;

const ANCHOR_SLICE: usize = 4096;

/// The 16 ms budget includes mapping edits into anchors, spans, decorations and items.
const RESTORE_SLICE: usize = 2048;

type Accepted = RefCell<BTreeMap<usize, FieldEdit>>;

enum Reversal {
    Reverted,
    /// Before reopening, put the list back in step with the fields the target kept.
    Refused {
        why: CmdError,
        kept: BTreeMap<usize, Arc<str>>,
    },
}

enum LiveMsg {
    Edit(FieldEdit),
    Revert(oneshot::Sender<Reversal>),
    /// Answered once everything queued before it reached the target.
    Barrier(oneshot::Sender<BTreeMap<usize, Arc<str>>>),
}

#[derive(Clone)]
struct LiveQueue {
    sender: mpsc::UnboundedSender<LiveMsg>,
    /// Only values actually accepted by the target, distinct from the last queued values.
    accepted: Rc<Accepted>,
}

struct EditSession {
    target: Rc<dyn EditTarget>,
    /// A shared snapshot keeps the originals without allocating a string per field.
    original: Text,
    /// Sorted by position, without overlaps.
    fields: Vec<Field>,
    /// The start and end anchor of each field; shared, so reading them needs no borrow of the session.
    anchors: Rc<[(AnchorId, AnchorId)]>,
    guards: Vec<Guard>,
    /// Positions in `fields`, sorted for binary search.
    overwrites: Rc<[usize]>,
    read_only: bool,
    state: StateId,
    keymap: Option<KeymapId>,
    command_keymap: Option<KeymapId>,
    phase: Phase,
    listening: Option<SubId>,
    live: Option<LiveQueue>,
    /// Live fields refused at the last commit, until a newer value is queued.
    retry_live: FxHashSet<usize>,
    deferred: Option<Refresh>,
}

/// `at` indexes the sorted session fields. `edit.field` indexes the target's original list.
struct Changed {
    at: usize,
    edit: FieldEdit,
}

struct Listeners(UnitId);

pub fn is_editing(ed: &Editor, buf: BufferId) -> bool {
    phase(ed, buf) != Phase::Closed
}

/// Fields as displayed before editing, including neighbours absent from the commit.
pub fn original_fields(buffer: &Buffer) -> Option<(&Text, impl ExactSizeIterator<Item = FieldSpec>)> {
    let session = session_of(buffer)?;
    let fields = session.fields.iter().map(|f| FieldSpec {
        item: f.item,
        range: f.original.clone(),
        input: f.input.clone(),
    });
    Some((&session.original, fields))
}

/// The user's current list text, for recovery if the buffer closes before commit.
pub fn edited_text(buffer: &Buffer) -> Option<Text> {
    let original = &session_of(buffer)?.original;
    (buffer.text() != original).then(|| buffer.text().clone())
}

/// Refused or pending live edits can still have their only copy in the list.
pub fn unwritten_text(buffer: &Buffer) -> Option<Text> {
    let s = session_of(buffer)?;
    match s.target.policy() {
        EditPolicy::OnCommit => edited_text(buffer),
        EditPolicy::Live | EditPolicy::LiveRetry => {
            s.undelivered(buffer).next().map(|_| buffer.text().clone())
        }
        // Proposal reviews make a recovery copy. Checkpoint reviews keep only the list.
        EditPolicy::Retry if buffer.ext.get::<KeepUnsaved>().is_some() => None,
        EditPolicy::Retry => s.changes(buffer).next().map(|_| buffer.text().clone()),
    }
}

/// Keep the exact text covered by an exit answer, including edits in an open transaction.
pub fn unwritten_lists(ed: &mut Editor) -> Vec<(BufferId, Text)> {
    ed.flush_all();
    ed.buffers
        .iter()
        .filter_map(|(id, b)| Some((id, unwritten_text(b)?)))
        .collect()
}

pub async fn confirm_discard(core: &AsyncCx, asker: &Asker, buf: BufferId) -> Result<bool, CmdError> {
    let pending = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buf);
        let b = ed.buffers.get(buf)?;
        let text = unwritten_text(b)?;
        let s = session_of(b)?;
        let count = if s.live.is_some() {
            s.undelivered(b).count()
        } else {
            s.changes(b).count()
        };
        Some((text, count))
    })?;
    let Some((text, count)) = pending else {
        return Ok(true);
    };
    let answer = ask_about_buffer(core, asker.clone(), buf, move |name| {
        let edits = if count == 1 { "edit" } else { "edits" };
        format!("Discard {count} unwritten {edits} in {name}?")
    })
    .await?;
    Ok(answer == ArgValue::Bool(true)
        && core.update(|cx| {
            let ed = cx.editor();
            ed.flush(buf);
            ed.buffers.get(buf).is_some_and(|b| b.text() == &text)
        })?)
}

pub fn is_aborting(ed: &Editor, buf: BufferId) -> bool {
    phase(ed, buf) == Phase::Aborting
}

fn phase(ed: &Editor, buf: BufferId) -> Phase {
    session(ed, buf).map_or(Phase::Closed, |s| s.phase)
}

pub(crate) fn single_line_fields(buffer: &Buffer) -> bool {
    buffer
        .ext
        .get::<EditSession>()
        .is_some_and(|s| s.target.single_line())
}

pub fn edit_map(ed: &Editor, buf: BufferId) -> Option<KeymapId> {
    let session = session(ed, buf)?;
    let kind = ed
        .buffers
        .get(buf)
        .and_then(|buffer| ed.reg.states.get(buffer.modal.state))
        .map(|state| state.kind);
    map_in_state(session.keymap, session.command_keymap, kind)
}

fn map_in_state(
    keymap: Option<KeymapId>,
    command_keymap: Option<KeymapId>,
    kind: Option<StateKind>,
) -> Option<KeymapId> {
    match kind {
        Some(StateKind::Command) => command_keymap.or(keymap),
        _ => keymap,
    }
}

#[derive(Debug, Default)]
struct Yielding(SmallVec<[ModeId; 4]>);

/// Skip this minor mode during editing so its browsing keys cannot intercept typing.
pub fn yields_to_edit(reg: &mut Registrar<'_>, mode: ModeId) {
    let yielding = &mut reg.editor().ext.get_or_default::<Yielding>().0;
    if yielding.contains(&mode) {
        return;
    }
    yielding.push(mode);
    reg.record(move |cx| {
        if let Some(Yielding(modes)) = cx.editor().ext.get_mut::<Yielding>() {
            modes.retain(|m| *m != mode);
        }
    });
}

pub(crate) fn yielding(ed: &Editor) -> &[ModeId] {
    ed.ext.get::<Yielding>().map_or(&[], |y| &y.0)
}

/// A refresh during editing would appear to change the fields.
pub(crate) fn defer_refresh(ed: &mut Editor, buf: BufferId, why: Refresh) -> bool {
    match session_mut(ed, buf) {
        Some(s) => {
            s.deferred = Some(why);
            true
        }
        None => false,
    }
}

fn session(ed: &Editor, buf: BufferId) -> Option<&EditSession> {
    session_of(ed.buffers.get(buf)?)
}

fn session_of(buffer: &Buffer) -> Option<&EditSession> {
    buffer.ext.get::<EditSession>()
}

fn session_mut(ed: &mut Editor, buf: BufferId) -> Option<&mut EditSession> {
    ed.buffers.get_mut(buf)?.ext.get_mut::<EditSession>()
}

/// Check every transaction, even undo and `with_writable`. The session uses `Cx::edit_session`.
pub(crate) fn check_open(ed: &Editor, buf: BufferId) -> Result<(), EditError> {
    match phase(ed, buf).refusal() {
        Some(why) => Err(EditError::ReadOnly(Arc::from(why))),
        None => Ok(()),
    }
}

fn range_of(anchors: &AnchorTree, ends: (AnchorId, AnchorId)) -> Range<Pos> {
    let start = anchors.pos(ends.0).unwrap_or(0);
    start..anchors.pos(ends.1).unwrap_or(start).max(start)
}

/// The buffer must be flushed.
fn ranges_among(buffer: &mut Buffer, which: Range<usize>) -> Vec<Range<Pos>> {
    let Some(ids) = session_of(buffer).map(|s| Rc::clone(&s.anchors)) else {
        return Vec::new();
    };
    let which = which.start.min(ids.len())..which.end.min(ids.len());
    let anchors = &*buffer.derived().anchors;
    ids[which].iter().map(|&ends| range_of(anchors, ends)).collect()
}

pub fn field_ranges(ed: &mut Editor, buf: BufferId) -> Vec<Range<Pos>> {
    ed.flush(buf);
    ed.buffers
        .get_mut(buf)
        .map(|b| ranges_among(b, 0..usize::MAX))
        .unwrap_or_default()
}

/// In an editable list a change must fit inside one field, including insertions
/// at property boundaries. Flush pending edits through the range first.
pub fn allows_range(buffer: &Buffer, range: &Range<Pos>) -> bool {
    let Some(session) = session_of(buffer) else {
        return true;
    };
    let anchors = buffer.anchors();
    let at = session
        .anchors
        .partition_point(|&ends| range_of(anchors, ends).end < range.start);
    session.anchors.get(at).is_some_and(|&ends| {
        let allowed = range_of(anchors, ends);
        allowed.start <= range.start && range.end <= allowed.end
    })
}

pub(crate) fn hides_span_keymap(ed: &Editor, buffer: &Buffer, map: KeymapId) -> bool {
    session_of(buffer).is_some() && ed.reg.keymaps.id(OVERWRITE_MAP) != Some(map)
}

pub(crate) fn is_field_map(ed: &Editor, buffer: &Buffer, map: KeymapId) -> bool {
    session_of(buffer).is_some() && ed.reg.keymaps.id(OVERWRITE_MAP) == Some(map)
}

fn holds(text: &Text, range: Range<Pos>, s: &str) -> bool {
    if range.len() != s.len() {
        return false;
    }
    let Some(slice) = text.get_slice(range) else {
        return false;
    };
    let mut rest = s.as_bytes();
    for chunk in slice.chunks() {
        let Some((head, tail)) = rest.split_at_checked(chunk.len()) else {
            return false;
        };
        if head != chunk.as_bytes() {
            return false;
        }
        rest = tail;
    }
    rest.is_empty()
}

impl EditSession {
    /// Fields reaching the edited part of the original. Both edges take insertions.
    /// Once the rope forgets the shared ends, every field is a candidate again.
    fn possibly_changed(&self, text: &Text) -> Range<usize> {
        // Undo can take an applied field back to its original text after a partial commit.
        if self.target.policy() == EditPolicy::Retry && self.fields.iter().any(|f| f.last.is_some()) {
            return 0..self.fields.len();
        }
        let Some((head, tail)) = text.shared_ends(&self.original) else {
            return 0..self.fields.len();
        };
        let end = self.original.len() - tail;
        if head > end {
            return 0..0;
        }
        let from = self.fields.partition_point(|f| f.original.end < head);
        let to = self.fields.partition_point(|f| f.original.start <= end);
        from..to
    }

    fn changes<'a>(&'a self, buffer: &'a Buffer) -> impl Iterator<Item = Changed> + 'a {
        self.possibly_changed(buffer.text()).filter_map(move |at| {
            let last = if self.target.policy() == EditPolicy::Retry {
                self.fields.get(at)?.last.as_ref()
            } else {
                None
            };
            self.change(buffer, at, last)
        })
    }

    /// Typing a field back to its original value still matters if the target saw the earlier edit.
    fn edited_or_queued(&self, buffer: &Buffer) -> impl Iterator<Item = usize> + '_ {
        let edited = self.possibly_changed(buffer.text());
        (0..self.fields.len()).filter(move |at| edited.contains(at) || self.fields[*at].last.is_some())
    }

    fn undelivered<'a>(&'a self, buffer: &'a Buffer) -> impl Iterator<Item = Changed> + 'a {
        let accepted = self.live.as_ref().map(|queue| queue.accepted.borrow());
        self.edited_or_queued(buffer).filter_map(move |at| {
            let last = accepted
                .as_ref()?
                .get(&self.fields[at].index)
                .map(|edit| &edit.new);
            self.change(buffer, at, last)
        })
    }

    /// Compare against `last` when present, otherwise the original. Flush the buffer first.
    fn change(&self, buffer: &Buffer, at: usize, last: Option<&Arc<str>>) -> Option<Changed> {
        let field = self.fields.get(at)?;
        let text = buffer.text();
        let range = range_of(buffer.anchors(), *self.anchors.get(at)?);
        let old = match last {
            Some(last) => Cow::Borrowed(last.as_ref()),
            None => self.original.slice(field.original.clone()).to_cow(),
        };
        if holds(text, range.clone(), &old) {
            return None;
        }
        let now = text.get_slice(range)?.to_cow();
        Some(Changed {
            at,
            edit: FieldEdit {
                field: field.index,
                item: field.item,
                old: Arc::from(old.as_ref()),
                new: Arc::from(now.as_ref()),
            },
        })
    }
}

fn changed(ed: &mut Editor, buf: BufferId) -> Vec<Changed> {
    ed.flush(buf);
    let Some(buffer) = ed.buffers.get(buf) else {
        return Vec::new();
    };
    let Some(session) = session_of(buffer) else {
        return Vec::new();
    };
    session.changes(buffer).collect()
}

fn pending(ed: &mut Editor, buf: BufferId, which: Option<Range<usize>>) -> Vec<Changed> {
    ed.flush(buf);
    let Some(buffer) = ed.buffers.get(buf) else {
        return Vec::new();
    };
    let Some(session) = session_of(buffer).filter(|s| s.live.is_some()) else {
        return Vec::new();
    };
    let since_last = |at: usize| session.change(buffer, at, session.fields.get(at)?.last.as_ref());
    match which {
        Some(which) => which.filter_map(since_last).collect(),
        None => session.edited_or_queued(buffer).filter_map(since_last).collect(),
    }
}

/// Commands can get ahead of change events. Keep the last queued value even on refusal.
fn queue_changes(ed: &mut Editor, buf: BufferId, which: Option<Range<usize>>) -> Vec<usize> {
    let edits = pending(ed, buf, which);
    let mut refused = Vec::new();
    let Some(session) = session_mut(ed, buf) else {
        return refused;
    };
    let Some(queue) = &session.live else {
        return refused;
    };
    let one_line = session.target.single_line();
    for c in edits {
        if one_line && c.edit.new.contains(['\r', '\n']) {
            refused.push(c.edit.field);
            continue;
        }
        let new = Arc::clone(&c.edit.new);
        let field = c.edit.field;
        if queue.sender.send(LiveMsg::Edit(c.edit)).is_ok() {
            session.fields[c.at].last = Some(new);
            session.retry_live.remove(&field);
        }
    }
    refused
}

pub async fn start(core: &AsyncCx, buf: BufferId) -> CmdResult {
    let target = core
        .read(|r| behavior_of(r.editor(), buf).and_then(|b| b.editable()))?
        .ok_or_else(|| CmdError::user("This list cannot be edited"))?;
    let started_by = core.invocation().map(|inv| inv.id);
    // Split setup across updates to keep large lists within the core batch budget.
    let specs = core.update(|cx| set_up(cx, buf, target))??;
    let (done, wait) = oneshot::channel();
    let task = core.clone();
    core.spawn(TaskScope::Detached, "list.edit", async move {
        // A cancelled setup must leave a running search alone. Once we start, finish every slice.
        let result = if done.is_closed() {
            Err(CmdError::Cancelled)
        } else {
            arm(&task, buf, specs, started_by).await
        };
        let result = match result {
            Ok(()) => task
                .update(|cx| armed(cx, buf))
                .map_err(CmdError::from)
                .and_then(|r| r),
            Err(err) => Err(give_up(&task, buf, err).await),
        };
        let _ = done.send(result);
    });
    wait.await.unwrap_or(Err(CmdError::Cancelled))
}

/// Read fields and close the list in the same update so ranges stay valid through setup.
fn set_up(cx: &mut Cx<'_>, buf: BufferId, target: Rc<dyn EditTarget>) -> Result<Vec<FieldSpec>, CmdError> {
    let ed = cx.editor();
    if is_editing(ed, buf) {
        return Err(CmdError::user("The list is being edited"));
    }
    commit::commit(ed, buf).map_err(|e| CmdError::user(e.to_string()))?;
    let specs = target.fields(&cx.reader(), buf);
    if specs.is_empty() {
        return Err(nothing_to_edit());
    }
    let buffer = cx
        .editor()
        .buffers
        .get_mut(buf)
        .ok_or_else(|| CmdError::user("The list was killed"))?;
    buffer.ext.insert(EditSession {
        target,
        original: buffer.text().clone(),
        fields: Vec::new(),
        anchors: Rc::from([]),
        guards: Vec::new(),
        overwrites: Rc::from([]),
        read_only: buffer.flags.contains(BufferFlags::READ_ONLY),
        state: buffer.modal.state,
        keymap: None,
        command_keymap: None,
        phase: Phase::Arming,
        listening: None,
        live: None,
        retry_live: FxHashSet::default(),
        deferred: None,
    });
    Ok(specs)
}

async fn arm(
    core: &AsyncCx,
    buf: BufferId,
    specs: Vec<FieldSpec>,
    started_by: Option<InvocationId>,
) -> CmdResult {
    let ranges = core.update(|cx| begin(cx, buf, specs, started_by))??;
    tokio::task::yield_now().await;
    anchor_all(core, buf, &ranges).await?;
    guard_all(core, buf, true).await?;
    overlay_all(core, buf, true).await
}

fn nothing_to_edit() -> CmdError {
    CmdError::user("This list has nothing to edit")
}

/// Preserve the target's original field indices when sorting by position.
fn usable(text: &Text, specs: Vec<FieldSpec>) -> Vec<(usize, FieldSpec)> {
    let mut fields: Vec<(usize, FieldSpec)> = specs.into_iter().enumerate().collect();
    // Keep empty fields at the same start visible to the shared-edge check in begin.
    fields.sort_by_key(|(_, f)| (f.range.start, !f.range.is_empty()));
    let mut boundaries = Boundaries::new(text);
    let mut end = 0;
    fields.retain(|(_, f)| {
        let fits = f.range.start >= end
            && f.range.start <= f.range.end
            && boundaries.at(f.range.start)
            && boundaries.at(f.range.end);
        if fits {
            end = f.range.end;
        }
        fits
    });
    fields
}

/// Most positions arrive in order, so one forward walk through the chunks usually suffices.
struct Boundaries<'a> {
    text: &'a Text,
    chunks: Chunks<'a>,
    chunk: &'a str,
    start: Pos,
}

impl<'a> Boundaries<'a> {
    fn new(text: &'a Text) -> Self {
        let mut chunks = text.chunks(0..text.len());
        let chunk = chunks.next().unwrap_or_default();
        Self {
            text,
            chunks,
            chunk,
            start: 0,
        }
    }

    fn at(&mut self, p: Pos) -> bool {
        if p >= self.text.len() {
            return p == self.text.len();
        }
        if p < self.start {
            return self.text.floor_char_boundary(p) == p;
        }
        while p >= self.start + self.chunk.len() {
            let Some(next) = self.chunks.next() else {
                return false;
            };
            self.start += self.chunk.len();
            self.chunk = next;
        }
        self.chunk.is_char_boundary(p - self.start)
    }
}

fn begin(
    cx: &mut Cx<'_>,
    buf: BufferId,
    specs: Vec<FieldSpec>,
    started_by: Option<InvocationId>,
) -> Result<Vec<Range<Pos>>, CmdError> {
    let ed = cx.editor();
    let buffer = ed
        .buffers
        .get_mut(buf)
        .ok_or_else(|| CmdError::user("The list was killed"))?;
    let text = buffer.text().clone();
    let usable = usable(&text, specs);
    if usable.is_empty() {
        return Err(nothing_to_edit());
    }
    let ranges: Vec<Range<Pos>> = usable.iter().map(|(_, f)| f.range.clone()).collect();
    // Both ends take insertions. At a shared edge both fields would claim
    // the same text, even when replacing just one field up to that edge.
    if ranges.windows(2).any(|pair| pair[0].end == pair[1].start) {
        return Err(CmdError::user("Editable fields must be separated by text"));
    }
    let guards = guards(buffer.spans(), &ranges, text.len());
    let fields: Vec<Field> = usable
        .into_iter()
        .map(|(index, f)| Field {
            index,
            item: f.item,
            original: f.range,
            last: None,
            input: f.input,
        })
        .collect();
    let overwrites: Rc<[usize]> = fields
        .iter()
        .enumerate()
        .filter(|(_, f)| matches!(f.input, FieldInput::Overwrite(_)))
        .map(|(at, _)| at)
        .collect();
    let session = session_mut(ed, buf).ok_or_else(not_editing)?;
    session.fields = fields;
    session.guards = guards;
    session.overwrites = overwrites;
    let target = Rc::clone(&session.target);
    let live = matches!(target.policy(), EditPolicy::Live | EditPolicy::LiveRetry).then(|| {
        // Share one undo group per source, even for sessions started outside a command.
        // Saving a source or committing another edit there starts a new undo group.
        let id = started_by.unwrap_or_else(|| cx.editor().cmdloop.new_invocation());
        spawn_deliveries(cx, Rc::clone(&target), MergeKey::Invocation(id, 0))
    });
    let ed = cx.editor();
    let listening = live.is_some().then(|| listen(ed, buf));
    let keymaps = &ed.reg.keymaps;
    let keymap = target
        .keymap()
        .and_then(|name| keymaps.id(name))
        .or_else(|| keymaps.id(grammar::EDIT_MAP));
    let command_keymap = target.command_keymap().and_then(|name| keymaps.id(name));
    if let Some(buffer) = ed.buffers.get_mut(buf) {
        buffer.flags.insert(BufferFlags::READ_ONLY);
    }
    if let Some(session) = session_mut(ed, buf) {
        session.keymap = keymap;
        session.command_keymap = command_keymap;
        session.listening = listening;
        session.live = live;
    }
    Ok(ranges)
}

/// Opposite anchor gravities let the field grow at either end.
async fn anchor_all(core: &AsyncCx, buf: BufferId, ranges: &[Range<Pos>]) -> CmdResult {
    let mut anchors: Vec<(AnchorId, AnchorId)> = Vec::with_capacity(ranges.len());
    for (i, slice) in ranges.chunks(ANCHOR_SLICE).enumerate() {
        if i > 0 {
            tokio::task::yield_now().await;
        }
        core.update(|cx| {
            let buffer = cx
                .editor()
                .buffers
                .get_mut(buf)
                .ok_or_else(|| CmdError::user("The list was killed"))?;
            let tree = buffer.derived().anchors;
            anchors.extend(slice.iter().map(|r| {
                (
                    tree.create(r.start, Gravity::Left),
                    tree.create(r.end, Gravity::Right),
                )
            }));
            Ok::<_, CmdError>(())
        })??;
    }
    core.update(|cx| {
        let session = session_mut(cx.editor(), buf).ok_or_else(not_editing)?;
        session.anchors = Rc::from(anchors);
        Ok(())
    })?
}

fn armed(cx: &mut Cx<'_>, buf: BufferId) -> CmdResult {
    let ed = cx.editor();
    let buffer = ed
        .buffers
        .get_mut(buf)
        .ok_or_else(|| CmdError::user("The list was killed"))?;
    let session = buffer.ext.get_mut::<EditSession>().ok_or_else(not_editing)?;
    let target = Rc::clone(&session.target);
    session.phase = Phase::Open;
    buffer.flags.remove(BufferFlags::READ_ONLY);
    target.armed(ed, buf);
    clear_marks(ed, buf);
    // Edit fields like plain files. The list's own initial state is for browsing.
    let state = modal::initial::mode_initial_state(ed, PLAIN);
    if let Err(err) = modal::enter(cx, buf, state) {
        cx.editor().report_error("list.edit", &CmdError::from(err));
    }
    let ed = cx.editor();
    ed.routing_changed(RouteChange::Keymap);
    ed.message("Editing the list: \\<list-edit>\\[list.edit_commit] commits, \\[list.edit_abort] aborts");
    Ok(())
}

/// Skip existing read-only runs so cleanup leaves them intact. Alternate marks keep guards
/// from merging across an empty field, which would make it impossible to type there.
fn guards(spans: &SpanTree, fields: &[Range<Pos>], len: Pos) -> Vec<Guard> {
    let mut read_only = spans
        .runs(0..len)
        .filter(|(_, props)| props.read_only == Some(true))
        .map(|(run, _)| run)
        .peekable();
    let mut out: Vec<Guard> = Vec::new();
    let mut gap_start = 0;
    for gap in 0..=fields.len() {
        let gap_end = fields.get(gap).map_or(len, |f| f.start).max(gap_start);
        let mut pieces: SmallVec<[Range<Pos>; 2]> = SmallVec::new();
        if gap_start < gap_end {
            let mut at = gap_start;
            while let Some(run) = read_only.peek().filter(|run| run.start < gap_end).cloned() {
                if run.end > gap_start {
                    let (s, e) = (run.start.max(gap_start), run.end.min(gap_end));
                    if at < s {
                        pieces.push(at..s);
                    }
                    at = at.max(e);
                }
                if run.end > gap_end {
                    // It reaches past the field into the next gap, which reads it again.
                    break;
                }
                read_only.next();
            }
            if at < gap_end {
                pieces.push(at..gap_end);
            }
        }
        for piece in pieces {
            let marked = out.len() % 2 == 1;
            out.push(Guard {
                gap,
                offset: piece.start - gap_start..piece.end - gap_start,
                marked,
            });
        }
        gap_start = fields.get(gap).map_or(len, |f| f.end.max(gap_start));
    }
    out
}

#[cfg(feature = "test-hooks")]
pub struct PauseGuardRemoval(pub oneshot::Sender<()>, pub oneshot::Receiver<()>);

async fn guard_all(core: &AsyncCx, buf: BufferId, on: bool) -> CmdResult {
    let count = core.read(|r| session(r.editor(), buf).map_or(0, |s| s.guards.len()))?;
    let mut from = 0;
    while from < count {
        let to = (from + GUARD_SLICE).min(count);
        core.update(|cx| guard(cx, buf, from..to, on))??;
        from = to;
        if from < count {
            tokio::task::yield_now().await;
            #[cfg(feature = "test-hooks")]
            if !on
                && let Some(PauseGuardRemoval(ready, resume)) =
                    core.update(|cx| cx.editor().buffers.get_mut(buf)?.ext.remove())?
            {
                let _ = ready.send(());
                let _ = resume.await;
            }
        }
    }
    Ok(())
}

fn guard(cx: &mut Cx<'_>, buf: BufferId, which: Range<usize>, on: bool) -> CmdResult {
    let ed = cx.editor();
    ed.flush(buf);
    let buffer = ed.buffers.get(buf).ok_or_else(not_editing)?;
    let session = buffer.ext.get::<EditSession>().ok_or_else(not_editing)?;
    // A gap starts at the preceding field's end. Only removal needs to follow edits.
    let guards: Vec<_> = session.guards[which]
        .iter()
        .map(|g| {
            let start = g.gap.checked_sub(1).map_or(0, |i| match session.anchors.get(i) {
                Some(ends) if !on => buffer.anchors().pos(ends.1).unwrap_or(0),
                _ => session.fields[i].original.end,
            });
            (start + g.offset.start..start + g.offset.end, g.marked)
        })
        .collect();
    let mut tx = cx
        .edit_session(buf, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(|e| CmdError::user(e.to_string()))?;
    let mark: Arc<str> = Arc::from(GUARD_MARK);
    for (range, marked) in guards {
        let mut keys = SpanKeys::READ_ONLY;
        if marked {
            keys |= SpanKeys::FIELD;
        }
        let props = if on {
            SpanProps {
                read_only: Some(true),
                field: marked.then(|| Arc::clone(&mark)),
                sticky: Sticky {
                    front: SpanKeys::empty(),
                    rear_nonsticky: keys,
                },
                ..SpanProps::default()
            }
        } else {
            SpanProps::default()
        };
        tx.set_span(range, SpanPatch { keys, props })
            .map_err(|e| CmdError::user(e.to_string()))?;
    }
    Ok(())
}

async fn overlay_all(core: &AsyncCx, buf: BufferId, on: bool) -> CmdResult {
    let overwrites = core.read(|r| session(r.editor(), buf).map(|s| Rc::clone(&s.overwrites)))?;
    let Some(overwrites) = overwrites.filter(|o| !o.is_empty()) else {
        return Ok(());
    };
    let map = core.read(|r| r.editor().reg.keymaps.id(OVERWRITE_MAP))?;
    for (i, slice) in overwrites.chunks(GUARD_SLICE).enumerate() {
        if i > 0 {
            tokio::task::yield_now().await;
        }
        core.update(|cx| {
            let ed = cx.editor();
            ed.flush(buf);
            let buffer = ed.buffers.get_mut(buf).ok_or_else(not_editing)?;
            let ranges: Vec<Range<Pos>> = slice
                .iter()
                .filter_map(|&at| ranges_among(buffer, at..at + 1).pop())
                .collect();
            let mut tx = cx
                .edit_session(buf, Caps::WRITABLE | Caps::NO_UNDO)
                .map_err(|e| CmdError::user(e.to_string()))?;
            for range in ranges {
                tx.set_span(range, overwrite_patch(on, map))
                    .map_err(|e| CmdError::user(e.to_string()))?;
            }
            Ok::<_, CmdError>(())
        })??;
    }
    Ok(())
}

/// Text typed after a field does not inherit the keymap. The read-only flag is sticky at both
/// ends to prevent insertions at the field's edges.
fn overwrite_patch(on: bool, map: Option<KeymapId>) -> SpanPatch {
    let props = if on {
        SpanProps {
            keymap: map,
            read_only: Some(true),
            sticky: Sticky {
                front: SpanKeys::READ_ONLY,
                rear_nonsticky: SpanKeys::KEYMAP,
            },
            ..SpanProps::default()
        }
    } else {
        SpanProps::default()
    };
    SpanPatch {
        keys: SpanKeys::KEYMAP | SpanKeys::READ_ONLY,
        props,
    }
}

fn overwrite(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let typed = typed_char(inv, args)
        .ok_or_else(|| CmdError::user("list.edit_overwrite runs from a printable key"))?;
    let ed = cx.editor();
    let buf = inv.buffer;
    ed.flush(buf);
    let head = primary_head(ed, inv)?;
    let buffer = ed.buffers.get_mut(buf).ok_or_else(not_editing)?;
    let (field, sets) =
        overwrite_field_at(buffer, head)?.ok_or_else(|| CmdError::user("No field to overwrite here"))?;
    let text = buffer.text();
    let place = text
        .get_slice(field.start..head)
        .map_or(0, |s| s.to_cow().chars().count());
    let current = text
        .get_slice(head..text.len())
        .and_then(|s| s.to_cow().chars().next())
        .unwrap_or('-');
    let set = sets.get(place).map(|s| &**s).unwrap_or("");
    let new = match typed {
        ' ' if current != '-' => Some('-'),
        ' ' => set.chars().next(),
        c if set.contains(c) => Some(c),
        _ => None,
    };
    if let Some(new) = new.filter(|&c| c != current) {
        let next = head + current.len_utf8();
        set_places(cx, buf, head..next, new.encode_utf8(&mut [0; 4]))?;
    }
    put_point(cx.editor(), inv, head + new.unwrap_or(current).len_utf8());
    Ok(())
}

/// Individually bound permission keys bypass the printable slot, so they may carry no text.
fn typed_char(inv: &Invocation, args: &Args) -> Option<char> {
    match args.get(0) {
        Some(ArgValue::Text(text) | ArgValue::Value(Value::Str(text))) => text.chars().next(),
        _ => inv
            .keys
            .keys()
            .last()
            .copied()
            .filter(Key::is_printable)
            .and_then(char_of),
    }
}

fn clear_backward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    clear(cx, inv, inv.prefix.numeric().saturating_neg())
}

fn clear_forward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    clear(cx, inv, inv.prefix.numeric())
}

/// Backspace at the first place would edit the read-only gap.
fn clear(cx: &mut Cx<'_>, inv: &Invocation, n: i64) -> CmdResult {
    if n == 0 {
        return Ok(());
    }
    let ed = cx.editor();
    let buf = inv.buffer;
    ed.flush(buf);
    let head = primary_head(ed, inv)?;
    let buffer = ed.buffers.get_mut(buf).ok_or_else(not_editing)?;
    let (field, _) =
        overwrite_field_at(buffer, head)?.ok_or_else(|| CmdError::user("No field to overwrite here"))?;
    let shown = buffer
        .text()
        .get_slice(field.clone())
        .map(|s| s.to_cow().into_owned())
        .unwrap_or_default();
    let bounds: SmallVec<[Pos; 16]> = shown
        .char_indices()
        .map(|(i, _)| field.start + i)
        .chain([field.end])
        .collect();
    let at = bounds.partition_point(|&p| p < head);
    let count = usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX);
    let places = if n < 0 {
        at.saturating_sub(count)..at
    } else {
        at..at.saturating_add(count).min(bounds.len().saturating_sub(1))
    };
    let Some((from, to)) = bounds
        .get(places.start)
        .zip(bounds.get(places.end))
        .map(|(&from, &to)| (from, to))
        .filter(|(from, to)| from < to)
    else {
        return Err(CmdError::user("Text is read-only"));
    };
    let cleared = shown
        .get(from - field.start..to - field.start)
        .is_some_and(|s| s.bytes().all(|b| b == b'-'));
    if !cleared {
        set_places(cx, buf, from..to, &"-".repeat(places.len()))?;
    }
    put_point(cx.editor(), inv, from);
    Ok(())
}

/// Bypass only the field's protection. Read-only or loading buffers still refuse the edit.
fn set_places(cx: &mut Cx<'_>, buf: BufferId, range: Range<Pos>, new: &str) -> CmdResult {
    let buffer = cx.editor().buffers.get(buf).ok_or_else(not_editing)?;
    if buffer
        .flags
        .intersects(BufferFlags::READ_ONLY | BufferFlags::LOADING)
    {
        return Err(CmdError::user(format!("Buffer is read-only: {}", buffer.name())));
    }
    let map = cx.editor().reg.keymaps.id(OVERWRITE_MAP);
    let origin = cx.runtime().origin.get().unwrap_or(Origin::User);
    let end = range.start + new.len();
    cx.edit_with(buf, origin, Caps::WRITABLE)
        .and_then(|mut tx| {
            // Set over the old places first, so that undoing the edit gives them back their properties:
            // the undo record restores span changes, never the spans of deleted text.
            tx.set_span(range.clone(), overwrite_patch(true, map))?;
            tx.replace(range.clone(), new)?;
            tx.set_span(range.start..end, overwrite_patch(true, map))
        })
        .map_err(|e| CmdError::user(e.to_string()))?;
    // The caller puts point in the text the edit made, not through its mapping.
    cx.editor().flush(buf);
    Ok(())
}

fn primary_head(ed: &Editor, inv: &Invocation) -> Result<Pos, CmdError> {
    ed.views
        .get(inv.view)
        .map(|v| v.sels.primary().head)
        .ok_or_else(|| CmdError::user("No window here"))
}

fn put_point(ed: &mut Editor, inv: &Invocation, at: Pos) {
    if let Some(view) = ed.views.get_mut(inv.view) {
        let primary = view.sels.primary_index();
        view.sels.set(primary, Selection::at(at));
    }
}

type OverwriteField = (Range<Pos>, Arc<[Arc<str>]>);

/// Flush before searching the field anchors.
fn overwrite_field_at(buffer: &mut Buffer, head: Pos) -> Result<Option<OverwriteField>, CmdError> {
    let session = buffer.ext.get::<EditSession>().ok_or_else(not_editing)?;
    let (ids, overwrites) = (Rc::clone(&session.anchors), Rc::clone(&session.overwrites));
    let anchors = &*buffer.derived().anchors;
    let i = overwrites.partition_point(|&at| {
        ids.get(at)
            .is_some_and(|&ends| range_of(anchors, ends).end <= head)
    });
    let Some((at, range)) = overwrites
        .get(i)
        .and_then(|&at| Some((at, range_of(anchors, *ids.get(at)?))))
        .filter(|(_, range)| range.start <= head && head < range.end)
    else {
        return Ok(None);
    };
    let session = buffer.ext.get::<EditSession>().ok_or_else(not_editing)?;
    Ok(match &session.fields.get(at).map(|f| &f.input) {
        Some(FieldInput::Overwrite(sets)) => Some((range, Arc::clone(sets))),
        _ => None,
    })
}

/// Only cleanup may follow this point, even if clearing a guard fails.
fn begin_cleanup(ed: &mut Editor, buf: BufferId) {
    if let Some(buffer) = ed.buffers.get_mut(buf)
        && let Some(session) = buffer.ext.get_mut::<EditSession>()
    {
        session.phase = Phase::Done;
        buffer.flags.insert(BufferFlags::READ_ONLY);
    }
}

async fn finish(core: &AsyncCx, buf: BufferId) -> Result<Option<Refresh>, CmdError> {
    if let Err(err) = guard_all(core, buf, false).await {
        tracing::debug!(target: "ned_core", "unguarding a list: {err}");
    }
    if let Err(err) = overlay_all(core, buf, false).await {
        tracing::debug!(target: "ned_core", "taking a list's overwrite maps off: {err}");
    }
    Ok(core.update(|cx| end(cx, buf))?)
}

async fn give_up(core: &AsyncCx, buf: BufferId, err: CmdError) -> CmdError {
    let _ = core.update(|cx| begin_cleanup(cx.editor(), buf));
    let deferred = finish(core, buf).await.ok().flatten();
    refresh_later(core, buf, deferred);
    err
}

fn end(cx: &mut Cx<'_>, buf: BufferId) -> Option<Refresh> {
    let ed = cx.editor();
    let buffer = ed.buffers.get_mut(buf)?;
    let session = buffer.ext.remove::<EditSession>()?;
    let tree = buffer.derived().anchors;
    for &(start, end) in session.anchors.iter() {
        tree.release(start);
        tree.release(end);
    }
    if !session.read_only {
        buffer.flags.remove(BufferFlags::READ_ONLY);
    }
    if let Some(id) = session.listening {
        ed.reg.subscriptions.remove(id);
    }
    if let Err(err) = modal::enter(cx, buf, session.state) {
        cx.editor().report_error("list.edit", &CmdError::from(err));
    }
    cx.editor().routing_changed(RouteChange::Keymap);
    session.target.ended(cx, buf);
    session.deferred
}

struct Work {
    target: Rc<dyn EditTarget>,
    queue: Option<LiveQueue>,
    /// Fields refused before delivery.
    refused: Vec<usize>,
}

/// Queue all changes before closing the list, even if change events have yet to arrive.
fn occupy(ed: &mut Editor, buf: BufferId, what: Phase) -> Result<Work, CmdError> {
    let active = session(ed, buf).ok_or_else(not_editing)?;
    if let Some(why) = active.phase.refusal() {
        return Err(CmdError::user(why));
    }
    if what == Phase::Aborting {
        active.target.check_abort(ed)?;
    }
    commit::commit(ed, buf).map_err(|e| CmdError::user(e.to_string()))?;
    // A second commit can retry a refusal even without typing. Compare only
    // those fields against the accepted values. Newer edits may still be in flight.
    if what == Phase::Committing
        && let Some(s) = session_mut(ed, buf)
        && !s.retry_live.is_empty()
        && let Some(queue) = &s.live
    {
        let accepted = queue.accepted.borrow();
        for field in &mut s.fields {
            if s.retry_live.contains(&field.index) {
                field.last = accepted.get(&field.index).map(|edit| Arc::clone(&edit.new));
            }
        }
        s.retry_live.clear();
    }
    let refused = queue_changes(ed, buf, None);
    let session = session_mut(ed, buf).ok_or_else(not_editing)?;
    session.phase = what;
    Ok(Work {
        target: Rc::clone(&session.target),
        queue: session.live.clone(),
        refused,
    })
}

fn delivery_stopped() -> CmdError {
    CmdError::user("Live edit delivery stopped")
}

async fn drained(queue: &LiveQueue) -> Result<BTreeMap<usize, Arc<str>>, CmdError> {
    let (done, wait) = oneshot::channel();
    queue
        .sender
        .send(LiveMsg::Barrier(done))
        .map_err(|_| delivery_stopped())?;
    wait.await.map_err(|_| delivery_stopped())
}

/// A stopped delivery task leaves no record of which edits the target accepted.
async fn reverse(queue: &LiveQueue) -> Result<Reversal, CmdError> {
    let (reply, verdict) = oneshot::channel();
    queue
        .sender
        .send(LiveMsg::Revert(reply))
        .map_err(|_| delivery_stopped())?;
    verdict.await.map_err(|_| delivery_stopped())
}

/// Live targets receive already applied edits so they can save their sources.
/// Retry policies leave refused fields open for correction.
pub async fn commit(core: &AsyncCx, buf: BufferId) -> Result<CommitReport, CmdError> {
    let work = core.update(|cx| occupy(cx.editor(), buf, Phase::Committing))??;
    let cancel = core.work_cancel().unwrap_or_else(CancelToken::detached);
    core.run_to_end("list.commit", commit_closed(core.clone(), buf, work, cancel))
        .await
}

async fn commit_closed(
    core: AsyncCx,
    buf: BufferId,
    work: Work,
    cancel: CancelToken,
) -> Result<CommitReport, CmdError> {
    let core = &core;
    let mut rejected = match &work.queue {
        None => BTreeMap::new(),
        Some(queue) => match drained(queue).await {
            Ok(rejected) => rejected,
            Err(stopped) => return Err(give_up(core, buf, stopped).await),
        },
    };
    rejected.extend(
        work.refused
            .into_iter()
            .map(|field| (field, Arc::from("Line break"))),
    );
    let policy = work.target.policy();
    let mut accepted = Vec::new();
    let edits: Vec<_> = core
        .update(|cx| changed(cx.editor(), buf))?
        .into_iter()
        .filter(|c| !rejected.contains_key(&c.edit.field))
        .map(|c| {
            if policy == EditPolicy::Retry {
                accepted.push((c.at, Arc::clone(&c.edit.new)));
            }
            c.edit
        })
        .collect();
    // Do not save a partial live batch. Abort still needs to be able to undo accepted fields,
    // and the refused text may exist only in the list.
    let refused_live = !rejected.is_empty();
    let apply = async {
        if refused_live {
            CommitReport {
                applied: edits.len(),
                ..CommitReport::default()
            }
        } else {
            work.target.commit(core.clone(), edits).await
        }
    };
    let mut report = match AssertUnwindSafe(apply).catch_unwind().await {
        Ok(report) => report,
        Err(panic) => {
            // The target may have changed files before it panicked. Close without offering it a retry.
            let segment = core.runtime().segment.get();
            task::contain_panic(core, segment, "list.commit", ned_base::trace::report(&*panic));
            return Err(give_up(core, buf, CmdError::Cancelled).await);
        }
    };
    // The refused fields are marked while the session's anchors still find them.
    report.rejected.extend(rejected);
    core.update(|cx| mark_rejected(cx.editor(), buf, &report))?;
    let retry = refused_live || matches!(policy, EditPolicy::Retry | EditPolicy::LiveRetry);
    let deferred = if retry && !report.rejected.is_empty() {
        // Live delivery already tracks accepted values. Only a partial commit moves
        // the originals that a retry or abort uses.
        let refused: FxHashSet<_> = report.rejected.iter().map(|&(field, _)| field).collect();
        core.update(|cx| {
            if let Some(s) = session_mut(cx.editor(), buf) {
                s.phase = Phase::Open;
                for (at, text) in accepted {
                    let field = &mut s.fields[at];
                    if !refused.contains(&field.index) {
                        field.last = Some(text);
                    }
                }
                if refused_live {
                    s.retry_live = refused;
                }
            }
        })?;
        None
    } else {
        core.update(|cx| begin_cleanup(cx.editor(), buf))?;
        finish(core, buf).await?
    };
    core.update(|cx| {
        let applied = report.applied;
        let message = match (report.unsaved.len(), report.rejected.len()) {
            (0, 0) => format!("Applied {applied} edits"),
            (0, refused) => format!("Applied {applied} edits, {refused} refused"),
            (unsaved, 0) => format!("Applied {applied} edits, {unsaved} not saved"),
            (unsaved, refused) => format!("Applied {applied} edits, {unsaved} not saved, {refused} refused"),
        };
        cx.editor().message(message);
        // The commit may have changed the source lines shown as context.
        super::look::reread_context(cx, buf);
    })?;
    refresh_later(core, buf, deferred);
    if report.rejected.is_empty() {
        work.target.committed(core.clone(), cancel).await?;
    }
    Ok(report)
}

/// If a live target refuses reversal, restore what it kept and reopen for correction.
pub async fn abort(core: &AsyncCx, buf: BufferId) -> CmdResult {
    let work = core.update(|cx| occupy(cx.editor(), buf, Phase::Aborting))??;
    core.run_to_end("list.abort", abort_closed(core.clone(), buf, work))
        .await
}

/// Keep the session and guards until both the target and the list have taken the edits back.
async fn abort_closed(core: AsyncCx, buf: BufferId, work: Work) -> CmdResult {
    let core = &core;
    let mut reversal = match &work.queue {
        Some(queue) => match reverse(queue).await {
            Ok(outcome) => outcome,
            Err(stopped) => return Err(give_up(core, buf, stopped).await),
        },
        None => Reversal::Reverted,
    };
    let edits = core.update(|cx| {
        let ed = cx.editor();
        if let Reversal::Refused { kept, .. } = &mut reversal {
            // A refused abort can still have reversed some fields.
            let session = session_mut(ed, buf).ok_or_else(not_editing)?;
            for field in &mut session.fields {
                field.last = kept.remove(&field.index);
            }
            Ok::<_, CmdError>(pending(ed, buf, None))
        } else {
            Ok(changed(ed, buf))
        }
    })??;
    let reversed = match reversal {
        Reversal::Reverted => Ok(()),
        Reversal::Refused { why, .. } => Err(why),
    };
    let reset_live = work.queue.is_some() && reversed.is_ok();
    if let Err(err) = restore_all(core, buf, edits).await.and(reversed) {
        core.update(|cx| {
            let session = session_mut(cx.editor(), buf).ok_or_else(not_editing)?;
            if reset_live {
                for field in &mut session.fields {
                    field.last = None;
                }
            }
            session.phase = Phase::Open;
            Ok::<_, CmdError>(())
        })??;
        return Err(err);
    }
    core.update(|cx| {
        begin_cleanup(cx.editor(), buf);
        if work.queue.is_some() {
            clear_marks(cx.editor(), buf);
        }
    })?;
    let deferred = finish(core, buf).await?;
    let result = core.update(|cx| work.target.aborted(cx))?;
    refresh_later(core, buf, deferred);
    match &result {
        Ok(()) => core.update(|cx| cx.editor().message("Edits abandoned"))?,
        // The command that requested the abort may no longer be waiting.
        Err(err) => report(core, "list.edit_abort", err),
    }
    result
}

/// Check the final size before restoring any field. If a slice would overflow, restore
/// the shrinking fields first, keeping each pass in field order.
fn restore_order(len: usize, edits: &mut [Changed]) -> Result<usize, EditError> {
    let mut bytes = len as u64;
    let mut peak = bytes;
    for slice in edits.chunks(RESTORE_SLICE) {
        for c in slice {
            bytes = bytes
                .checked_sub(c.edit.new.len() as u64)
                .ok_or(EditError::Stale)?;
            bytes = bytes
                .checked_add(c.edit.old.len() as u64)
                .ok_or(EditError::TooLarge)?;
        }
        peak = peak.max(bytes);
    }
    crate::edit::open_tx::check_size(usize::try_from(bytes).map_err(|_| EditError::TooLarge)?)?;
    if peak < crate::files::visit::MAX_TEXT_BYTES {
        return Ok(0);
    }
    let grows = |c: &Changed| c.edit.old.len() > c.edit.new.len();
    edits.sort_by_key(grows);
    Ok(edits.partition_point(|c| !grows(c)))
}

async fn restore_all(core: &AsyncCx, buf: BufferId, mut edits: Vec<Changed>) -> CmdResult {
    let split = if edits.len() > RESTORE_SLICE {
        let len = core.read(|r| r.editor().buffers.get(buf).map(|b| b.text().len()))?;
        restore_order(len.ok_or_else(not_editing)?, &mut edits).map_err(crate::edit::prepared::refused)?
    } else {
        0
    };
    let (first, rest) = edits.split_at(split);
    let slices = first.chunks(RESTORE_SLICE).chain(rest.chunks(RESTORE_SLICE));
    for (i, slice) in slices.enumerate() {
        if i > 0 {
            tokio::task::yield_now().await;
        }
        core.update(|cx| restore(cx, buf, slice))??;
    }
    Ok(())
}

fn refresh_later(core: &AsyncCx, buf: BufferId, why: Option<Refresh>) {
    let Some(why) = why else {
        return;
    };
    let task_core = core.clone();
    core.spawn(TaskScope::Detached, "list.refresh", async move {
        if let Err(err) = provider::refresh(&task_core, buf, why).await {
            report(&task_core, "list.refresh", &err);
        }
    });
}

/// Apply the whole batch at once so anchors and spans need mapping only once.
fn restore(cx: &mut Cx<'_>, buf: BufferId, edits: &[Changed]) -> CmdResult {
    let ed = cx.editor();
    ed.flush(buf);
    let buffer = ed.buffers.get(buf).ok_or_else(not_editing)?;
    let session = session_of(buffer).ok_or_else(not_editing)?;
    let mut change = ChangeSet::builder(buffer.text().len());
    let mut previous_end = 0;
    for c in edits {
        let ends = session.anchors.get(c.at).ok_or_else(not_editing)?;
        let range = range_of(buffer.anchors(), *ends);
        // A writable provider can replace the protected gaps after setup.
        if range.start < previous_end || range.end > buffer.text().len() {
            return Err(CmdError::user(
                "Cannot restore overlapping or invalid list fields",
            ));
        }
        previous_end = range.end;
        change.replace_shared(range, &c.edit.old);
    }
    cx.edit_session(buf, Caps::WRITABLE)
        .and_then(|mut tx| tx.apply_changes(&change.build()))
        .map_err(|e| CmdError::user(e.to_string()))?;
    // The mapping is this update's work, not the next one's.
    cx.editor().flush(buf);
    Ok(())
}

fn not_editing() -> CmdError {
    CmdError::user("The list is not being edited")
}

/// Refusal marks survive cleanup so they remain visible until the next session or render.
fn mark_rejected(ed: &mut Editor, buf: BufferId, report: &CommitReport) {
    if report.rejected.is_empty() {
        clear_marks(ed, buf);
        return;
    }
    ed.flush(buf);
    let ns = decor::namespace(ed, REJECTED_NAMESPACE);
    let Some(face) = ed.reg.faces.id(REJECTED_FACE) else {
        return;
    };
    let Some(buffer) = ed.buffers.get(buf) else {
        return;
    };
    let Some(session) = buffer.ext.get::<EditSession>() else {
        return;
    };
    let rejected: FxHashSet<usize> = report.rejected.iter().map(|&(index, _)| index).collect();
    let marks = session
        .fields
        .iter()
        .zip(session.anchors.iter())
        .filter(|(field, _)| rejected.contains(&field.index))
        .map(|(_, &ends)| Decoration {
            priority: 50,
            ..Decoration::highlight(range_of(buffer.anchors(), ends), face)
        })
        .collect();
    replace_marks(ed, buf, ns, marks);
}

pub(crate) fn clear_marks(ed: &mut Editor, buf: BufferId) {
    if let Some(ns) = ed.reg.namespaces.id(REJECTED_NAMESPACE) {
        replace_marks(ed, buf, ns, Vec::new());
    }
}

fn replace_marks(ed: &mut Editor, buf: BufferId, ns: NamespaceId, marks: Vec<Decoration>) {
    if let Some(buffer) = ed.buffers.get_mut(buf) {
        buffer.derived().decor.replace(ns, None, marks);
    }
}

/// A drain reports only the newest change per buffer, so merged changes require checking all fields.
fn propagate(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let changes: Vec<&BufferChange> = args
        .iter()
        .filter_map(|arg| match arg {
            Value::Handle(Handle::Payload(payload)) => payload.downcast_ref::<BufferChange>(),
            _ => None,
        })
        .collect();
    for (i, change) in changes.iter().enumerate() {
        if changes[i + 1..].iter().any(|c| c.buffer == change.buffer) {
            continue;
        }
        let alone = changes[..i].iter().all(|c| c.buffer != change.buffer);
        send_live(cx.editor(), change, alone);
    }
    Ok(Value::Nil)
}

/// Only a single change at the current version can narrow the search. Include both field edges.
fn touched(ed: &mut Editor, buf: BufferId, change: &BufferChange, alone: bool) -> Range<usize> {
    ed.flush(buf);
    let Some(buffer) = ed.buffers.get_mut(buf) else {
        return 0..0;
    };
    let current = alone && buffer.version() == change.version;
    let Some(ids) = session_of(buffer).map(|s| Rc::clone(&s.anchors)) else {
        return 0..0;
    };
    let edits = change.changes.edits().len();
    if !current || edits == 0 {
        return 0..ids.len();
    }
    let first = change.changes.post_range(0).start;
    let last = change.changes.post_range(edits - 1).end;
    let anchors = &*buffer.derived().anchors;
    let from = ids.partition_point(|&ends| range_of(anchors, ends).end < first);
    let to = from + ids[from..].partition_point(|&ends| range_of(anchors, ends).start <= last);
    from..to
}

fn send_live(ed: &mut Editor, change: &BufferChange, alone: bool) {
    let buf = change.buffer;
    if session(ed, buf).is_none_or(|s| s.live.is_none() || s.phase != Phase::Open) {
        return;
    }
    let which = touched(ed, buf, change, alone);
    queue_changes(ed, buf, Some(which));
}

fn spawn_deliveries(cx: &mut Cx<'_>, target: Rc<dyn EditTarget>, key: MergeKey) -> LiveQueue {
    let (sender, inbox) = mpsc::unbounded_channel();
    let queue = LiveQueue {
        sender,
        accepted: Rc::default(),
    };
    let accepted = Rc::clone(&queue.accepted);
    cx.spawn(TaskScope::Detached, "list.live", move |core| {
        Box::pin(async move {
            let deliveries = Box::pin(deliver(core.clone(), target, inbox, accepted));
            task::merging(&core, key, deliveries).await;
        })
    });
    queue
}

/// Merge queued edits per field, keeping the first `old` and last `new`.
async fn deliver(
    core: AsyncCx,
    target: Rc<dyn EditTarget>,
    mut inbox: mpsc::UnboundedReceiver<LiveMsg>,
    accepted: Rc<Accepted>,
) {
    let mut refused = BTreeMap::<usize, Arc<str>>::new();
    let mut held: Option<LiveMsg> = None;
    let mut batch = Vec::new();
    let mut positions = FxHashMap::default();
    loop {
        let msg = match held.take() {
            Some(msg) => msg,
            None => match inbox.recv().await {
                Some(msg) => msg,
                None => return,
            },
        };
        match msg {
            LiveMsg::Edit(first) => {
                merge(&mut batch, &mut positions, first);
                while let Ok(next) = inbox.try_recv() {
                    match next {
                        LiveMsg::Edit(e) => merge(&mut batch, &mut positions, e),
                        other => {
                            held = Some(other);
                            break;
                        }
                    }
                }
                positions.clear();
                for mut e in batch.drain(..) {
                    let mut entry = accepted
                        .borrow()
                        .get(&e.field)
                        .cloned()
                        .unwrap_or_else(|| FieldEdit {
                            new: Arc::clone(&e.old),
                            ..e.clone()
                        });
                    e.old = Arc::clone(&entry.new);
                    if e.old != e.new
                        && let Err(err) = target.live(core.clone(), e.clone()).await
                    {
                        refused.insert(e.field, Arc::from(err.to_string()));
                        report(&core, "list.live", &err);
                    } else {
                        entry.new = e.new;
                        refused.remove(&e.field);
                    }
                    accepted.borrow_mut().insert(e.field, entry);
                }
            }
            LiveMsg::Revert(reply) => {
                let outcome = revert(&core, &target, &accepted).await;
                // The list will either close or restore what the target kept.
                refused.clear();
                let _ = reply.send(outcome);
            }
            LiveMsg::Barrier(done) => {
                // The session now owns these refusals. Returning to an accepted
                // value before the next commit needs no delivery to clear one.
                let _ = done.send(std::mem::take(&mut refused));
            }
        }
    }
}

// Keep the order and source text of the first edits without rescanning the
// whole batch for each cursor in a large list.
fn merge(batch: &mut Vec<FieldEdit>, positions: &mut FxHashMap<usize, usize>, e: FieldEdit) {
    let at = *positions.entry(e.field).or_insert(batch.len());
    if let Some(queued) = batch.get_mut(at) {
        queued.new = e.new;
    } else {
        batch.push(e);
    }
}

/// Undo accepted edits. On refusal, reapply those already undone and tell the list
/// exactly which values the target kept.
async fn revert(core: &AsyncCx, target: &Rc<dyn EditTarget>, accepted: &Accepted) -> Reversal {
    let edits: Vec<_> = accepted
        .borrow()
        .values()
        .filter(|e| e.new != e.old)
        .cloned()
        .collect();
    for (i, e) in edits.iter().enumerate() {
        let back = FieldEdit {
            field: e.field,
            item: e.item,
            old: Arc::clone(&e.new),
            new: Arc::clone(&e.old),
        };
        if let Err(why) = target.live(core.clone(), back).await {
            for e in &edits[..i] {
                if let Err(err) = target.live(core.clone(), e.clone()).await {
                    accepted.borrow_mut().remove(&e.field);
                    report(core, "list.live", &err);
                }
            }
            let kept = accepted
                .borrow()
                .values()
                .map(|e| (e.field, Arc::clone(&e.new)))
                .collect();
            return Reversal::Refused { why, kept };
        }
    }
    accepted.borrow_mut().clear();
    Reversal::Reverted
}

fn report(core: &AsyncCx, what: &str, err: &CmdError) {
    if let Err(reentrant) = core.update(|cx| cx.editor().report_error(what, err)) {
        tracing::error!(target: "ned_core", "{reentrant}");
    }
}

/// Only live sessions subscribe. They remove their own subscriptions, so rollback has nothing to undo.
fn listen(ed: &mut Editor, buf: BufferId) -> SubId {
    let unit = match ed.ext.get::<Listeners>() {
        Some(listeners) => listeners.0,
        None => {
            let unit = ed.units.open("list editing");
            ed.ext.insert(Listeners(unit));
            unit
        }
    };
    ed.subscribe(Subscription {
        id: SubId::default(),
        kind: EventKind::BufferChanged,
        priority: 0,
        scope: Scope::Buffer(buf),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(propagate)),
        owner: unit,
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        "list.edit_overwrite",
        "In an overwrite field of a list being edited (`list.edit_toggle`): type a character into the \
         overwrite field at point: one of its place's set, or SPC to toggle.",
        Handler::Sync(overwrite),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&["fixed-width-field"]),
        "list.edit_overwrite_clear_backward",
        "In an overwrite field of a list being edited (`list.edit_toggle`): clear the overwrite place before \
         point to -, moving point onto it; with a prefix, N places.",
        Handler::Sync(clear_backward),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&["fixed-width-field"]),
        "list.edit_overwrite_clear",
        "In an overwrite field of a list being edited (`list.edit_toggle`): clear the overwrite place under \
         point to -, point staying; with a prefix, N places.",
        Handler::Sync(clear_forward),
    ))?;
    reg.keymap(OVERWRITE_MAP);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_live_edits_keep_the_first_order_and_last_text() {
        let mut batch = Vec::new();
        let mut positions = FxHashMap::default();
        for (field, old, new) in [(4, "a", "b"), (1, "x", "y"), (4, "b", "c"), (1, "y", "x")] {
            merge(
                &mut batch,
                &mut positions,
                FieldEdit {
                    field,
                    item: None,
                    old: Arc::from(old),
                    new: Arc::from(new),
                },
            );
        }
        let edits: Vec<_> = batch.iter().map(|e| (e.field, &*e.old, &*e.new)).collect();
        assert_eq!(edits, [(4, "a", "c"), (1, "x", "x")]);
    }

    #[test]
    fn abort_makes_room_across_slices_and_keeps_a_refused_session_open() {
        if usize::BITS <= u32::BITS {
            return;
        }
        struct Fields;
        impl EditTarget for Fields {
            fn fields(&self, _: &ReadCx<'_>, _: BufferId) -> Vec<FieldSpec> {
                (0..=RESTORE_SLICE)
                    .map(|i| FieldSpec::new(2 * i + 1..2 * i + 2, None))
                    .collect()
            }
            fn policy(&self) -> EditPolicy {
                EditPolicy::OnCommit
            }
            fn commit(&self, _: AsyncCx, _: Vec<FieldEdit>) -> LocalBoxFuture<'static, CommitReport> {
                unreachable!()
            }
        }
        let t = crate::server::tests::TestCore::new();
        let text = crate::edit::open_tx::tests::near_limit();
        let len = text.len();
        let (b, fields) = t.update(|cx| {
            let b = cx
                .editor()
                .create_buffer(crate::buffer::BufferSpec::scratch("list").with_text(text));
            (b, set_up(cx, b, Rc::new(Fields)).unwrap())
        });
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            arm(&t.core, b, fields, None).await.unwrap();
            t.update(|cx| {
                armed(cx, b).unwrap();
                let mut edits = ChangeSet::builder(len);
                for i in 0..RESTORE_SLICE {
                    edits.delete(2 * i + 1..2 * i + 2);
                }
                edits.insert(2 * RESTORE_SLICE + 1, &"z".repeat(RESTORE_SLICE - 2));
                // Extra text outside the fields leaves too little room even after shrinking.
                edits.insert(len, "!!");
                cx.edit_with(b, Origin::Provider, Caps::WRITABLE)
                    .unwrap()
                    .apply_changes(&edits.build())
                    .unwrap();
            });
            assert!(abort(&t.core, b).await.is_err());
            t.update(|cx| {
                assert_eq!(phase(cx.editor(), b), Phase::Open);
                assert!(cx.edit(b).unwrap().delete(0..1).is_err());
            });
            t.update(|cx| {
                cx.edit_with(b, Origin::Provider, Caps::WRITABLE)
                    .unwrap()
                    .delete(len - 2..len)
                    .unwrap();
            });
            abort(&t.core, b).await.unwrap();
            t.read(|ed| {
                assert!(!is_editing(ed, b));
                let text = ed.buffers.get(b).unwrap().text();
                assert_eq!(text.len(), len);
                assert!(holds(
                    text,
                    1..2 * RESTORE_SLICE + 2,
                    &"x".repeat(2 * RESTORE_SLICE + 1)
                ));
            });
        });
    }

    #[test]
    fn a_dead_live_queue_never_acknowledges_commit_or_abort() {
        let (sender, inbox) = mpsc::unbounded_channel();
        let queue = LiveQueue {
            sender,
            accepted: Rc::default(),
        };
        drop(inbox);
        let t = crate::server::tests::TestCore::new();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            assert!(drained(&queue).await.is_err());
            assert!(reverse(&queue).await.is_err());
        });
    }

    #[test]
    fn a_refusal_does_not_become_the_next_edits_source() {
        struct Target;
        impl EditTarget for Target {
            fn fields(&self, _: &ReadCx<'_>, _: BufferId) -> Vec<FieldSpec> {
                vec![]
            }
            fn policy(&self) -> EditPolicy {
                EditPolicy::Live
            }
            fn commit(&self, _: AsyncCx, _: Vec<FieldEdit>) -> LocalBoxFuture<'static, CommitReport> {
                unreachable!()
            }
            fn live(&self, _: AsyncCx, e: FieldEdit) -> LocalBoxFuture<'static, CmdResult> {
                assert_eq!(&*e.old, "a");
                Box::pin(async move {
                    if &*e.new == "b" {
                        Err(CmdError::user("refused"))
                    } else {
                        Ok(())
                    }
                })
            }
        }
        let t = crate::server::tests::TestCore::new();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let queue = t.update(|cx| {
                let id = cx.editor().cmdloop.new_invocation();
                spawn_deliveries(cx, Rc::new(Target), MergeKey::Invocation(id, 0))
            });
            for (old, new, errors) in [("a", "b", 1), ("b", "c", 0)] {
                assert!(
                    queue
                        .sender
                        .send(LiveMsg::Edit(FieldEdit {
                            field: 0,
                            item: None,
                            old: Arc::from(old),
                            new: Arc::from(new)
                        }))
                        .is_ok()
                );
                assert_eq!(drained(&queue).await.unwrap().len(), errors);
            }
        });
    }

    #[test]
    fn fields_are_ordered_kept_apart_and_on_character_boundaries() {
        let text = Text::from("éa bc de");
        let spec = |range: Range<Pos>| FieldSpec::new(range, None);
        let fields = usable(
            &text,
            vec![spec(7..9), spec(1..3), spec(3..6), spec(5..7), spec(0..2)],
        );
        let kept: Vec<(usize, Range<Pos>)> = fields.iter().map(|(i, f)| (*i, f.range.clone())).collect();
        assert_eq!(
            kept,
            vec![(4, 0..2), (2, 3..6), (0, 7..9)],
            "1..3 starts inside `é` and 5..7 overlaps 3..6; the indices are the target's"
        );
    }

    #[test]
    fn guards_skip_read_only_text_and_differ_where_they_touch() {
        let read_only = SpanPatch {
            keys: SpanKeys::READ_ONLY,
            props: SpanProps {
                read_only: Some(true),
                ..SpanProps::default()
            },
        };
        for (runs, fields, len, expected) in [
            (
                &[(0, 2)][..],
                &[4..6, 8..8][..],
                12,
                &[(0, 2..4, false), (1, 0..2, true), (2, 0..4, false)][..],
            ),
            (
                &[(3, 8), (10, 11), (15, 16)][..],
                &[2..4, 7..9, 14..17][..],
                18,
                &[
                    (0, 0..2, false),
                    (2, 0..1, true),
                    (2, 2..5, false),
                    (3, 0..1, true),
                ][..],
            ),
        ] {
            let mut spans = SpanTree::new();
            for &(start, end) in runs {
                spans.set(start..end, &read_only);
            }
            let found: Vec<_> = guards(&spans, fields, len)
                .into_iter()
                .map(|g| (g.gap, g.offset, g.marked))
                .collect();
            assert_eq!(found, expected, "{fields:?}");
        }
    }
}
