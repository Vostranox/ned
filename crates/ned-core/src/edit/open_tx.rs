// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Edits change the rope immediately. Flush before reading anchors, spans, decorations,
//! items or selections unless the read ends before the first pending edit.
//! Independent edits can share one flush.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::{
    BufferId, CallerId, CommandId, ErrorKind, InvocationId, Kinded, Pos, SessionId, UnitId, Version, ViewId,
};
use ned_text::anchor::AnchorSnapshot;
use ned_text::{Assoc, ChangeSet, MergeKey, PreparedChange, SelSnapshot, SpanOp, SpanPatch, Text};

use super::merge::{Changes, Mark};
use super::{commit, readonly};
use crate::cx::Cx;
use crate::diagnostics::store::SetRanges;
use crate::editor::Editor;
use crate::list::locations::LocationSnapshot;
use crate::registry::{RegisterError, Registrar};
use crate::select::each::ScriptCheckpoint;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TxOwner {
    /// The running segment of an invocation; commits when the segment's poll returns.
    Segment(InvocationId),
    /// An explicit `buf:transaction(fn)` (cannot yield).
    Explicit,
    /// One API or Lua call outside any command; commits when its `update` ends.
    Call,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    User,
    Lua(UnitId),
    Api(CallerId),
    Agent(SessionId),
    Disk,
    Git,
    Terminal,
    Provider,
}

impl Origin {
    /// The origin name shared by Lua (`ev.origin`), ned-api and the logs.
    pub fn label(self) -> &'static str {
        match self {
            Origin::User => "user",
            Origin::Lua(_) => "lua",
            Origin::Api(_) => "api",
            Origin::Agent(_) => "agent",
            Origin::Disk => "disk",
            Origin::Git => "git",
            Origin::Terminal => "terminal",
            Origin::Provider => "provider",
        }
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct Caps: u8 {
        /// `WRITABLE` bypasses read-only checks even for spans, but never the loading check.
        const WRITABLE = 1;
        const NO_UNDO = 1 << 1;
        /// Undo navigation is logged without creating a node.
        const NAVIGATE = 1 << 2;
        /// Undo must never restore the text between this edit and the preceding commit.
        const AMEND = 1 << 3;
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    #[error("no such buffer")]
    NoBuffer,
    #[error("{0}")]
    ReadOnly(Arc<str>),
    /// Also covers offsets inside a character.
    #[error("range {0:?} is outside the text")]
    BadRange(Range<Pos>),
    #[error("The edit would make the buffer 4 GiB or larger")]
    TooLarge,
    #[error("async call inside transaction")]
    AsyncInTransaction,
    #[error("the text changed since")]
    Stale,
}

impl Kinded for EditError {
    fn kind(&self) -> ErrorKind {
        match self {
            EditError::NoBuffer => ErrorKind::NotFound,
            EditError::ReadOnly(_) => ErrorKind::ReadOnly,
            EditError::BadRange(_) => ErrorKind::InvalidArgument,
            EditError::TooLarge => ErrorKind::TooLarge,
            EditError::AsyncInTransaction => ErrorKind::Internal,
            EditError::Stale => ErrorKind::Conflict,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TxSpec {
    pub(crate) owner: TxOwner,
    pub(crate) origin: Origin,
    pub(crate) caps: Caps,
    pub(crate) merge: Option<MergeKey>,
    pub(crate) view: Option<ViewId>,
    pub(crate) command: Option<CommandId>,
}

#[derive(Debug)]
pub(crate) enum Step {
    Text(ChangeSet),
    /// The prepared change (its inverse is kept by the transaction's changes).
    Prepared,
    /// Positions lost when mapping through a deletion or replacement.
    Anchors(AnchorSnapshot),
    /// Ranges in prepared lists that follow this buffer.
    Locations(LocationSnapshot),
    /// `end` is in the coordinates at the time of the span change.
    Span {
        inverse: SpanOp,
        end: Pos,
    },
}

/// A checkpoint copies handles to the changes and inverses in closed batches.
/// The per-selection executor takes one before each body so a failure rolls back only that body's edits.
#[derive(Clone, Debug)]
pub(crate) struct Checkpoint {
    serial: u64,
    steps: usize,
    changes: Mark,
    pub(crate) places: Places,
}

/// Inverse edits cannot recover positions collapsed by a deletion.
#[derive(Clone, Debug, Default)]
pub(crate) struct Places {
    pub(crate) views: Vec<(ViewId, SelSnapshot)>,
    /// The diagnostics set since the buffer's last commit.
    pub(crate) diagnostics: SetRanges,
}

static NEXT_TX: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub struct OpenTx {
    /// A checkpoint from a previous transaction on this buffer must never match.
    serial: u64,
    owner: TxOwner,
    origin: Origin,
    caps: Caps,
    merge: Option<MergeKey>,
    command: Option<CommandId>,
    /// The view whose selections the undo record keeps.
    view: Option<ViewId>,
    /// Region rules count edits in nested explicit transactions toward the invoking command.
    during: Option<InvocationId>,
    /// The buffer's version at the first text edit (it does not change while a transaction is open).
    before_version: Version,
    sels_before: SelSnapshot,
    places_before: Places,
    changes: Option<Changes>,
    unchanged: ChangeSet,
    /// Record inverses oldest first so rollback can replay them in reverse.
    steps: Vec<Step>,
    span_steps: usize,
}

impl OpenTx {
    pub(crate) fn new(spec: TxSpec, len: usize, sels_before: SelSnapshot, places_before: Places) -> Self {
        let during = match spec.owner {
            TxOwner::Segment(inv) => Some(inv),
            TxOwner::Explicit | TxOwner::Call => None,
        };
        Self {
            serial: NEXT_TX.fetch_add(1, Ordering::Relaxed),
            owner: spec.owner,
            origin: spec.origin,
            caps: spec.caps,
            merge: spec.merge,
            command: spec.command,
            view: spec.view,
            during,
            before_version: Version::ZERO,
            sels_before,
            places_before,
            changes: None,
            unchanged: ChangeSet::empty(len),
            steps: Vec::new(),
            span_steps: 0,
        }
    }

    pub fn owner(&self) -> TxOwner {
        self.owner
    }

    pub fn origin(&self) -> Origin {
        self.origin
    }

    pub fn caps(&self) -> Caps {
        self.caps
    }

    /// The text edits so far, composed on first use and cached until the next text edit or rewind.
    pub fn applied(&self) -> &ChangeSet {
        self.changes.as_ref().map_or(&self.unchanged, Changes::applied)
    }

    /// The buffer's version at the first text edit, or [`Version::ZERO`] before it.
    pub fn before_version(&self) -> Version {
        self.before_version
    }

    pub(crate) fn set_caps(&mut self, caps: Caps) {
        self.caps = caps;
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.changes.as_ref().is_none_or(Changes::is_empty) && self.span_steps == 0
    }

    pub(crate) fn pending(&self) -> &ChangeSet {
        self.changes.as_ref().map_or(&self.unchanged, Changes::pending)
    }

    pub(crate) fn take_pending(&mut self) -> ChangeSet {
        self.changes
            .as_mut()
            .map_or_else(|| self.unchanged.clone(), Changes::take_pending)
    }

    pub(crate) fn lowest_pending(&self) -> Option<Pos> {
        self.changes.as_ref()?.lowest_pending()
    }

    fn must_flush_before(&self, at: &Range<Pos>) -> bool {
        self.changes.as_ref().is_some_and(|c| !c.joins(at))
    }

    fn has_pending(&self) -> bool {
        self.changes.as_ref().is_some_and(Changes::has_pending)
    }

    pub(crate) fn checkpoint(&self, places: Places) -> Checkpoint {
        Checkpoint {
            serial: self.serial,
            steps: self.steps.len(),
            changes: self.changes.as_ref().map(Changes::mark).unwrap_or_default(),
            places,
        }
    }

    pub(crate) fn view(&self) -> Option<ViewId> {
        self.view
    }

    pub(crate) fn has(&self, cp: &Checkpoint) -> bool {
        cp.serial == self.serial
    }

    fn changes_from(&mut self, len: usize, version: Version) -> &mut Changes {
        if self.changes.is_none() {
            self.before_version = version;
        }
        self.changes.get_or_insert_with(|| Changes::new(len))
    }

    fn record_edit(&mut self, len: usize, version: Version, edit: MadeEdit, inverse: ChangeSet) {
        let MadeEdit { at, text, removed } = edit;
        self.changes_from(len, version)
            .record_edit(at, text, removed, len);
        self.steps.push(Step::Text(inverse));
    }

    fn record_fill(&mut self, edit: MadeEdit, inverse: ChangeSet) {
        if let Some(changes) = &mut self.changes {
            changes.fill_deletion(edit.text);
        }
        self.steps.push(Step::Text(inverse));
    }

    fn record_set(&mut self, len: usize, version: Version, cs: ChangeSet, inverse: ChangeSet) {
        self.changes_from(len, version).record_set(cs, inverse.clone());
        self.steps.push(Step::Text(inverse));
    }

    /// Commit maps the inverse into the coordinates before the transaction.
    pub(crate) fn record_span(&mut self, inverse: SpanOp, end: Pos) {
        self.steps.push(Step::Span { inverse, end });
        self.span_steps += 1;
    }

    pub(crate) fn changed_since(&self, cp: &Checkpoint) -> bool {
        self.steps.len() > cp.steps
    }

    pub(crate) fn attribute_to(&mut self, inv: Option<InvocationId>) {
        self.during = inv;
    }

    /// Requires a flushed checkpoint. The caller must replay the returned inverses, newest first.
    pub(crate) fn rewind(&mut self, cp: Checkpoint) -> Vec<Step> {
        let undone: Vec<Step> = self.steps.drain(cp.steps.min(self.steps.len())..).rev().collect();
        let undone = self.resolve_prepared(undone);
        self.span_steps -= undone.iter().filter(|s| matches!(s, Step::Span { .. })).count();
        if let Some(changes) = &mut self.changes {
            changes.rewind(cp.changes);
        }
        undone
    }

    pub(crate) fn into_rollback(mut self) -> Rolled {
        let steps: Vec<Step> = std::mem::take(&mut self.steps).into_iter().rev().collect();
        Rolled {
            steps: self.resolve_prepared(steps),
            view: self.view,
            sels_before: self.sels_before,
            places_before: std::mem::take(&mut self.places_before),
        }
    }

    fn resolve_prepared(&self, steps: Vec<Step>) -> Vec<Step> {
        steps
            .into_iter()
            .map(|step| match step {
                Step::Prepared => self
                    .changes
                    .as_ref()
                    .and_then(Changes::prepared_inverse)
                    .map_or(Step::Prepared, |inverse| Step::Text(inverse.clone())),
                step => step,
            })
            .collect()
    }

    /// Undo restores spans after reverting the text, so it needs their pre-edit positions.
    pub(crate) fn into_record(self) -> TxRecord {
        let records_node = !self.caps.intersects(Caps::NO_UNDO | Caps::NAVIGATE);
        let span_ops = if records_node && self.span_steps > 0 {
            let prepared = self.changes.as_ref().and_then(Changes::prepared_inverse);
            pre_image_span_ops(&self.steps, prepared)
        } else {
            Vec::new()
        };
        // A span-only transaction still needs a change set with the buffer's original length.
        let unchanged = self.unchanged;
        let (applied, inverse) = self
            .changes
            .map_or_else(|| (unchanged.clone(), unchanged), Changes::finish);
        TxRecord {
            applied,
            inverse,
            span_ops,
            spans_changed: records_node && self.span_steps > 0,
            sels_before: self.sels_before,
            merge: self.merge,
            command: self.command,
            origin: self.origin,
            caps: self.caps,
            view: self.view,
            during: self.during,
        }
    }
}

/// Walk backwards to map each span through the text edits preceding it. Mapping preserves
/// bound order, so each edit can skip spans ending before it. This avoids a quadratic scan
/// when each cursor inserts text and sets a span.
/// Return the inverses in creation order, oldest first.
fn pre_image_span_ops(steps: &[Step], prepared: Option<&ChangeSet>) -> Vec<SpanOp> {
    // (creation order, operation, upper bound), sorted by bound.
    let mut ops: Vec<(usize, SpanOp, Pos)> = Vec::new();
    // Merge consecutive span changes in one batch to avoid repeated insertions.
    let mut fresh: Vec<(usize, SpanOp, Pos)> = Vec::new();
    for (made, step) in steps.iter().enumerate().rev() {
        let inverse = match step {
            Step::Anchors(_) | Step::Locations(_) => continue,
            Step::Span { inverse, end } => {
                fresh.push((made, inverse.clone(), *end));
                continue;
            }
            Step::Text(inverse) => inverse,
            Step::Prepared => match prepared {
                Some(inverse) => inverse,
                None => continue,
            },
        };
        merge_by_bound(&mut ops, &mut fresh);
        let Some(lowest) = inverse.edits().first().map(|e| e.at.start) else {
            continue;
        };
        let reached = ops.partition_point(|(_, _, bound)| *bound < lowest);
        for (_, op, bound) in &mut ops[reached..] {
            *op = op.map(inverse);
            *bound = inverse.map(*bound, Assoc::After);
        }
    }
    ops.append(&mut fresh);
    ops.sort_unstable_by_key(|(made, _, _)| *made);
    ops.into_iter().map(|(_, op, _)| op).collect()
}

/// The backward sweep visits last-to-first edits in text order. Leave the prefix in place
/// so each cursor's operation can usually append.
fn merge_by_bound(ops: &mut Vec<(usize, SpanOp, Pos)>, fresh: &mut Vec<(usize, SpanOp, Pos)>) {
    fresh.sort_by_key(|(_, _, bound)| *bound);
    let Some(&(_, _, lowest)) = fresh.first() else {
        return;
    };
    let old = ops.split_off(ops.partition_point(|(_, _, bound)| *bound <= lowest));
    ops.reserve(old.len() + fresh.len());
    let mut old = old.into_iter().peekable();
    let mut new = fresh.drain(..).peekable();
    loop {
        let take_old = match (old.peek(), new.peek()) {
            (Some(a), Some(b)) => a.2 <= b.2,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        let next = if take_old { old.next() } else { new.next() };
        ops.extend(next);
    }
}

#[derive(Debug)]
struct MadeEdit {
    at: Range<Pos>,
    text: Arc<str>,
    removed: Arc<str>,
}

fn first_text(cs: &ChangeSet) -> Arc<str> {
    cs.edits()
        .first()
        .map_or_else(|| Arc::from(""), |e| Arc::clone(&e.text))
}

#[derive(Debug)]
pub(crate) struct Rolled {
    pub(crate) steps: Vec<Step>,
    pub(crate) view: Option<ViewId>,
    pub(crate) sels_before: SelSnapshot,
    pub(crate) places_before: Places,
}

#[derive(Debug)]
pub(crate) struct TxRecord {
    pub(crate) applied: ChangeSet,
    pub(crate) inverse: ChangeSet,
    pub(crate) span_ops: Vec<SpanOp>,
    /// Redo needs the spans left over the edited text.
    pub(crate) spans_changed: bool,
    pub(crate) sels_before: SelSnapshot,
    pub(crate) merge: Option<MergeKey>,
    pub(crate) command: Option<CommandId>,
    pub(crate) origin: Origin,
    pub(crate) caps: Caps,
    pub(crate) view: Option<ViewId>,
    pub(crate) during: Option<InvocationId>,
}

/// Reads strictly before the first pending edit still see valid positions.
pub fn flush_reaching(ed: &mut Editor, b: BufferId, r: &Range<Pos>) {
    if reaches(ed, b, r) {
        ed.flush(b);
    }
}

pub fn reaches(ed: &Editor, b: BufferId, r: &Range<Pos>) -> bool {
    ed.buffers
        .get(b)
        .and_then(|buffer| buffer.open_tx())
        .and_then(OpenTx::lowest_pending)
        .is_some_and(|low| r.end >= low)
}

/// Text can already differ from the current undo node, even after a flush.
pub fn has_text_edits(ed: &Editor, b: BufferId) -> bool {
    ed.buffers
        .get(b)
        .and_then(|buf| buf.open_tx())
        .and_then(|tx| tx.changes.as_ref())
        .is_some_and(|changes| !changes.is_empty())
}

/// A batch may grow at one end and shrink at the other. Only its final length matters.
pub fn check_size(len: usize) -> Result<(), EditError> {
    if len as u64 >= crate::files::visit::MAX_TEXT_BYTES {
        return Err(EditError::TooLarge);
    }
    Ok(())
}

/// Check every buffer in a multi-buffer change before editing the first.
/// Keep these checks in sync with user edits through `Cx::edit_with` and `TxRef::apply_prepared`.
pub fn check_prepared(ed: &mut Editor, b: BufferId, p: &PreparedChange) -> Result<(), EditError> {
    ed.flush(b);
    let buffer = ed.buffers.get(b).ok_or(EditError::NoBuffer)?;
    if buffer.version() != p.base
        || buffer.text().len() != p.changes.len_before()
        || buffer.open_tx().is_some_and(|tx| !tx.is_empty())
    {
        return Err(EditError::Stale);
    }
    check_size(p.result.len())?;
    readonly::user_changes(ed, b, &p.changes)
}

/// Record these before the text step so rollback reinserts the bytes first. Any edits still
/// waiting for a flush lie after the ranges we read.
fn remember_removed(buffer: &mut crate::buffer::Buffer, change: &ChangeSet) {
    let Some(first) = change.edits().first() else {
        return;
    };
    let Some(last) = change.edits().last() else { return };
    if first.at.start == last.at.end {
        return;
    }
    if buffer.decor().doc_epoch() > 0 {
        for (ns, id) in buffer.decor().joined_folds(buffer.text(), change) {
            Arc::make_mut(&mut buffer.decor).remove(ns, id);
        }
    }
    if let Some(saved) = buffer.anchors_mut().capture(change)
        && let Some(tx) = buffer.open_tx_mut()
    {
        tx.steps.push(Step::Anchors(saved));
    }
    if let Some(saved) = LocationSnapshot::capture(buffer, change)
        && let Some(tx) = buffer.open_tx_mut()
    {
        tx.steps.push(Step::Locations(saved));
    }
    if buffer.spans().runs(first.at.start..last.at.end).next().is_none() {
        return;
    }
    for edit in change.edits() {
        if !edit.at.is_empty() && buffer.spans().runs(edit.at.clone()).next().is_some() {
            let inverse = buffer.spans().capture(edit.at.clone());
            if let Some(tx) = buffer.open_tx_mut() {
                tx.record_span(inverse, edit.at.end);
            }
        }
    }
}

/// Editing access to one buffer's open transaction; positions are current coordinates.
pub struct TxRef<'a> {
    ed: &'a mut Editor,
    buffer: BufferId,
}

impl<'a> TxRef<'a> {
    pub(crate) fn new(ed: &'a mut Editor, buffer: BufferId) -> Self {
        Self { ed, buffer }
    }

    pub fn buffer(&self) -> BufferId {
        self.buffer
    }

    pub fn text(&self) -> Option<&Text> {
        self.ed.buffers.get(self.buffer).map(|b| b.text())
    }

    pub fn origin(&self) -> Option<Origin> {
        self.ed
            .buffers
            .get(self.buffer)
            .and_then(|b| b.open_tx())
            .map(OpenTx::origin)
    }

    pub fn insert(&mut self, at: Pos, text: &str) -> Result<(), EditError> {
        self.replace(at..at, text)
    }

    pub fn delete(&mut self, r: Range<Pos>) -> Result<Arc<str>, EditError> {
        self.valid(&r)?;
        if r.is_empty() {
            return Ok(Arc::from(""));
        }
        readonly::check(self.ed, self.buffer, &r)?;
        Ok(self.apply_edit(r, ""))
    }

    pub fn replace(&mut self, r: Range<Pos>, text: &str) -> Result<(), EditError> {
        let len = self.valid(&r)?;
        if r.is_empty() && text.is_empty() {
            return Ok(());
        }
        let after = (len - r.len())
            .checked_add(text.len())
            .ok_or(EditError::TooLarge)?;
        check_size(after)?;
        readonly::check_edit(self.ed, self.buffer, &r, text)?;
        self.apply_edit(r, text);
        Ok(())
    }

    /// Typing can fill a pending deletion unless a decoration must evaporate on deletion.
    fn apply_edit(&mut self, r: Range<Pos>, text: &str) -> Arc<str> {
        let b = self.buffer;
        let filled = self
            .tx()
            .and_then(|tx| tx.changes.as_ref()?.fills_deletion(&r, text))
            .is_some_and(|deleted| {
                self.ed
                    .buffers
                    .get_mut(b)
                    .is_some_and(|buf| !buf.derived().decor.evaporates_within(&deleted))
            });
        if !filled && self.tx().is_some_and(|tx| tx.must_flush_before(&r)) {
            self.ed.flush(b);
        }
        let Some(buffer) = self.ed.buffers.get_mut(b) else {
            return Arc::from("");
        };
        // Holding a clone across the edit would force the rope to copy the path to each changed node.
        let len = buffer.text().len();
        let mut builder = ChangeSet::builder(len);
        builder.replace(r.clone(), text);
        let cs = builder.build();
        let inserted = first_text(&cs);
        if !r.is_empty() {
            remember_removed(buffer, &cs);
        }
        let inverse = buffer.edit_text(&cs);
        let removed = first_text(&inverse);
        let version = buffer.version();
        if let Some(tx) = buffer.open_tx_mut() {
            let edit = MadeEdit {
                at: r,
                text: inserted,
                removed: Arc::clone(&removed),
            };
            if filled {
                tx.record_fill(edit, inverse);
            } else {
                tx.record_edit(len, version, edit, inverse);
            }
        }
        self.ed.note_pending(b);
        removed
    }

    pub fn set_span(&mut self, r: Range<Pos>, patch: SpanPatch) -> Result<(), EditError> {
        self.valid(&r)?;
        let b = self.buffer;
        flush_reaching(self.ed, b, &r);
        let buffer = self.ed.buffers.get_mut(b).ok_or(EditError::NoBuffer)?;
        let end = r.end;
        let inverse = buffer.derived().spans.set(r, &patch);
        if let Some(tx) = buffer.open_tx_mut() {
            tx.record_span(inverse, end);
        }
        Ok(())
    }

    /// Requires the base version and no prior text edits in this transaction.
    pub fn apply_prepared(&mut self, p: PreparedChange) -> Result<(), EditError> {
        let b = self.buffer;
        let buffer = self.ed.buffers.get(b).ok_or(EditError::NoBuffer)?;
        let tx = buffer.open_tx().ok_or(EditError::Stale)?;
        if buffer.version() != p.base
            || buffer.text().len() != p.changes.len_before()
            || tx.changes.as_ref().is_some_and(|changes| !changes.is_empty())
        {
            return Err(EditError::Stale);
        }
        check_size(p.result.len())?;
        if !tx.caps().contains(Caps::WRITABLE) {
            readonly::user_changes(self.ed, b, &p.changes)?;
        }
        if p.changes.is_empty() {
            return Ok(());
        }
        let buffer = self.ed.buffers.get_mut(b).ok_or(EditError::NoBuffer)?;
        let (len, version) = (buffer.text().len(), buffer.version());
        // Keep the old rope alive for the reaper. A reload may share none of its nodes.
        let replaced = buffer.text().clone();
        remember_removed(buffer, &p.changes);
        buffer.swap_text(p.result);
        ned_base::defer_drop(replaced);
        if let Some(tx) = buffer.open_tx_mut() {
            tx.changes_from(len, version)
                .record_prepared(p.changes, p.inverse);
            tx.steps.push(Step::Prepared);
        }
        self.ed.note_pending(b);
        Ok(())
    }

    /// Map positions through the individual edits behind a bulk replacement.
    pub(crate) fn flush_through(&mut self, fine: &ChangeSet) {
        if let Some(changes) = self.ed.take_pending(self.buffer) {
            self.ed.map_derived_through(self.buffer, &changes, fine);
        }
    }

    pub fn apply_user_changes(&mut self, cs: &ChangeSet) -> Result<(), EditError> {
        if cs.len_before() != self.text().ok_or(EditError::NoBuffer)?.len() {
            return Err(EditError::Stale);
        }
        for edit in cs.edits() {
            self.valid(&edit.at)?;
        }
        readonly::user_changes(self.ed, self.buffer, cs)?;
        self.apply_changes(cs)
    }

    /// Callers must have checked the ranges already.
    pub(crate) fn apply_changes(&mut self, cs: &ChangeSet) -> Result<(), EditError> {
        if cs.is_empty() {
            return Ok(());
        }
        check_size(cs.len_after())?;
        let b = self.buffer;
        if self.tx().is_some_and(OpenTx::has_pending) {
            self.ed.flush(b);
        }
        let buffer = self.ed.buffers.get_mut(b).ok_or(EditError::NoBuffer)?;
        let len = buffer.text().len();
        remember_removed(buffer, cs);
        let inverse = buffer.edit_text(cs);
        let version = buffer.version();
        if let Some(tx) = buffer.open_tx_mut() {
            tx.record_set(len, version, cs.clone(), inverse);
        }
        self.ed.note_pending(b);
        Ok(())
    }

    fn tx(&self) -> Option<&OpenTx> {
        self.ed.buffers.get(self.buffer)?.open_tx()
    }

    fn valid(&self, r: &Range<Pos>) -> Result<usize, EditError> {
        let buffer = self.ed.buffers.get(self.buffer).ok_or(EditError::NoBuffer)?;
        if r.start > r.end || buffer.text().get_slice(r.clone()).is_none() {
            return Err(EditError::BadRange(r.clone()));
        }
        Ok(buffer.text().len())
    }
}

/// A nested transaction joins the open one at a checkpoint so it can roll back independently.
#[derive(Debug)]
#[must_use = "an explicit transaction ends with `end_explicit`"]
pub struct Explicit {
    buffer: BufferId,
    joined: Option<Joined>,
    script: Option<ScriptCheckpoint>,
}

#[derive(Debug)]
struct Joined {
    checkpoint: Checkpoint,
    caps: Caps,
    /// A window can leave its selections with the buffer, or take them from it.
    selections: Vec<(u64, SelSnapshot)>,
}

impl Joined {
    fn begin(ed: &mut Editor, b: BufferId, caps: Caps) -> Result<Self, EditError> {
        ed.flush(b);
        let buffer = ed.buffers.get_mut(b).ok_or(EditError::NoBuffer)?;
        let selections = ed
            .views
            .iter()
            .filter(|(_, v)| v.buffer == b)
            .map(|(_, v)| &v.sels)
            .chain(&buffer.last_sels)
            .map(|sels| (sels.generation(), sels.snapshot()))
            .collect();
        let tx = buffer.open_tx_mut().ok_or(EditError::NoBuffer)?;
        let before = tx.caps();
        tx.set_caps(before | caps);
        Ok(Self {
            checkpoint: tx.checkpoint(Places {
                views: Vec::new(),
                diagnostics: ed.diagnostics.following(b),
            }),
            caps: before,
            selections,
        })
    }

    fn abort(self, ed: &mut Editor, b: BufferId) {
        commit::rewind(ed, b, self.checkpoint);
        restore_caps(ed, b, self.caps);
        // A section can move point even when it records no text or span steps.
        let Some(buffer) = ed.buffers.get_mut(b).filter(|b| b.open_tx().is_some()) else {
            return;
        };
        let visible = ed.views.iter_mut().filter(|(_, v)| v.buffer == b);
        for sels in visible.map(|(_, v)| &mut v.sels).chain(&mut buffer.last_sels) {
            if let Some((_, s)) = self.selections.iter().find(|(id, _)| *id == sels.generation()) {
                sels.assign(&s.sels, s.primary, s.region, s.rect);
            }
        }
    }
}

pub fn begin_explicit(cx: &mut Cx<'_>, b: BufferId, caps: Caps) -> Result<Explicit, EditError> {
    let spec = explicit_spec(cx, caps);
    let during = cx.runtime().segment.get();
    let ed = cx.editor();
    let joined = if ed.open_tx(b, spec)? {
        let tx = ed
            .buffers
            .get_mut(b)
            .and_then(|buffer| buffer.open_tx_mut())
            .ok_or(EditError::NoBuffer)?;
        tx.during = during;
        None
    } else {
        Some(Joined::begin(ed, b, caps)?)
    };
    Ok(Explicit {
        buffer: b,
        joined,
        script: ScriptCheckpoint::take(cx, b),
    })
}

/// A joined transaction commits with its owner.
pub fn end_explicit(cx: &mut Cx<'_>, ex: Explicit) -> Result<(), EditError> {
    let ed = cx.editor();
    let b = ex.buffer;
    if let Some(joined) = ex.joined {
        commit::may_commit(ed, b)?;
        restore_caps(ed, b, joined.caps);
        return Ok(());
    }
    commit::commit(ed, b).map(drop)
}

pub fn abort_explicit(cx: &mut Cx<'_>, ex: Explicit) {
    let ed = cx.editor();
    let b = ex.buffer;
    if let Some(joined) = ex.joined {
        joined.abort(ed, b);
    } else {
        commit::rollback(ed, b);
    }
    if let Some(script) = ex.script {
        script.restore(cx);
    }
}

fn restore_caps(ed: &mut Editor, b: BufferId, caps: Caps) {
    if let Some(tx) = ed.buffers.get_mut(b).and_then(|b| b.open_tx_mut()) {
        tx.set_caps(caps);
    }
}

/// Keep an explicit transaction in the invoking command's undo node, or use the current poll's merge key.
fn explicit_spec(cx: &Cx<'_>, caps: Caps) -> TxSpec {
    let rt = cx.runtime();
    let origin = rt.origin.get().unwrap_or(Origin::User);
    let running = rt.running.borrow();
    let info = rt.segment.get().and_then(|inv| Some((inv, running.get(inv)?)));
    TxSpec {
        owner: TxOwner::Explicit,
        origin,
        caps,
        merge: info.map(|(inv, r)| r.merge_key(inv)).or_else(|| rt.merge.get()),
        view: info.map(|(_, r)| r.view),
        command: info.map(|(_, r)| r.command),
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::buffer::BufferSpec;
    use crate::server::tests::TestCore;

    /// Two bytes below 4 GiB, using shared rope nodes.
    pub(crate) fn near_limit() -> Text {
        let mut text = Text::from("x");
        for _ in 0..32 {
            text = text.appended(&text);
        }
        let mut trim = ChangeSet::builder(text.len());
        trim.replace(0..3, "\n");
        trim.build().apply(&mut text);
        text
    }

    #[test]
    fn the_size_limit_checks_the_final_byte_length_before_editing() {
        if usize::BITS <= u32::BITS {
            return;
        }
        let text = near_limit();
        let len = text.len();
        TestCore::new().update(|cx| {
            let b = cx
                .editor()
                .create_buffer(BufferSpec::scratch("large").with_text(text.clone()));
            let mut edits = ChangeSet::builder(len);
            edits.insert(len, "é");
            let large = PreparedChange::from_edits(&text, Version::ZERO, edits.build());
            assert_eq!(check_prepared(cx.editor(), b, &large), Err(EditError::TooLarge));
            let mut tx = cx.edit(b).unwrap();
            assert_eq!(tx.insert(len, "é"), Err(EditError::TooLarge));
            assert_eq!(tx.apply_changes(&large.changes), Err(EditError::TooLarge));
            assert_eq!(tx.apply_prepared(large), Err(EditError::TooLarge));
            assert_eq!(tx.text().unwrap().stamp(), text.stamp());

            let mut edits = ChangeSet::builder(len);
            edits.delete(0..1).insert(len, "é");
            tx.apply_prepared(PreparedChange::from_edits(&text, Version::ZERO, edits.build()))
                .unwrap();
            assert_eq!(tx.text().unwrap().len(), u32::MAX as usize);
        });
    }

    fn entries(of: &[(usize, Pos)]) -> Vec<(usize, SpanOp, Pos)> {
        of.iter()
            .map(|&(made, bound)| (made, SpanOp::default(), bound))
            .collect()
    }

    fn order(ops: &[(usize, SpanOp, Pos)]) -> Vec<(usize, Pos)> {
        ops.iter().map(|(made, _, bound)| (*made, *bound)).collect()
    }

    #[test]
    fn fresh_operations_merge_by_their_bound_after_older_ties() {
        let mut ops = entries(&[(9, 1), (8, 4)]);
        merge_by_bound(&mut ops, &mut entries(&[(6, 7), (7, 5)]));
        assert_eq!(order(&ops), [(9, 1), (8, 4), (7, 5), (6, 7)]);
        let mut ops = entries(&[(9, 1), (8, 4), (7, 6)]);
        let mut fresh = entries(&[(5, 4), (4, 0), (3, 9)]);
        merge_by_bound(&mut ops, &mut fresh);
        assert_eq!(order(&ops), [(4, 0), (9, 1), (8, 4), (5, 4), (7, 6), (3, 9)]);
        assert!(fresh.is_empty(), "every fresh operation moved");
    }
}
