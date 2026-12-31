// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Buffer lifecycle. Flush pending edits with `Editor::flush` before accessing spans,
//! anchors or decorations. The editor handles naming, views and disposal.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use ned_base::{BufferId, ModeId, StateId, Version};
use ned_text::{
    AnchorTree, Assoc, ChangeLog, ChangeSet, Committed, DecorStore, HistoryPolicy, Inherit, MergeKey,
    SelSnapshot, SpanOp, SpanTree, Text, TextMeta, UndoLimits, UndoTree,
};
use smallvec::SmallVec;

use super::{Buffer, BufferFlags, BufferSpec};
use crate::edit::commit::commit_or_report;
use crate::edit::open_tx::{OpenTx, TxOwner};
use crate::editor::Editor;
use crate::event::bus::{Scope, Subscription};
use crate::event::kinds::EventKind;
use crate::ext::Extensions;
use crate::files::encoding::FileForm;
use crate::list::index::ItemIndex;
use crate::modal::state::ModalSlot;
use crate::option::scope::OptionCell;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::services::Services;
use crate::select::marks::MarkRing;
use crate::value::{Callback, Value};

/// Text taken out of another file. Its edits belong to the user.
pub struct OwnText {
    /// Source permissions limit access to a newly saved copy.
    pub mode: u32,
}

pub const PLAIN: ModeId = ModeId(0);

pub const DEFAULT_STATE: StateId = StateId(0);

#[derive(Clone, Debug)]
pub(crate) enum UndoRecord {
    /// Selections before and after the edit, with redo spans in post-edit coordinates.
    Node(Option<MergeKey>, SelSnapshot, SelSnapshot, Vec<SpanOp>),
    /// Amend the preceding node or start fresh if history cannot absorb the edit.
    Amend(SelSnapshot, Vec<SpanOp>),
    /// An undo plan's commit: the tree logs it when the plan finishes.
    Navigate,
    /// A `NO_UNDO` change invalidates older nodes unless it stays in the protected prefix.
    Barrier,
}

impl Buffer {
    /// Initial text counts as saved at version zero.
    pub(crate) fn new(id: BufferId, created: u64, name: Arc<str>, spec: BufferSpec) -> Buffer {
        let mut history = UndoTree::new(spec.history, UndoLimits::default());
        history.mark_saved(Version::ZERO);
        Buffer {
            id,
            created,
            last_visited: 0,
            name,
            kind: spec.kind,
            scratch_notes: spec.kind == super::BufferKind::Scratch && spec.props.role == super::Role::Scratch,
            props: spec.props,
            text: spec.text,
            form: FileForm::default(),
            version: Version::ZERO,
            saved: Some(Version::ZERO),
            history_base: Version::ZERO,
            flags: spec.flags,
            dir: spec.dir,
            file: None,
            major: PLAIN,
            minors: SmallVec::new(),
            modal: ModalSlot::new(DEFAULT_STATE),
            opts: OptionCell::default(),
            anchors: AnchorTree::new(),
            spans: Arc::default(),
            decor: Arc::default(),
            items: ItemIndex::default(),
            history,
            changes: ChangeLog::new(),
            open: None,
            marks: MarkRing::default(),
            provider: None,
            output_point: None,
            last_sels: None,
            ext: Extensions::default(),
        }
    }

    pub(crate) fn open_tx(&self) -> Option<&OpenTx> {
        self.open.as_ref()
    }

    pub(crate) fn open_tx_mut(&mut self) -> Option<&mut OpenTx> {
        self.open.as_mut()
    }

    pub(crate) fn begin_tx(&mut self, tx: OpenTx) {
        self.open = Some(tx);
    }

    pub(crate) fn take_tx(&mut self) -> Option<OpenTx> {
        self.open.take()
    }

    /// Returns the inverse for the transaction.
    pub(crate) fn edit_text(&mut self, cs: &ChangeSet) -> ChangeSet {
        cs.apply(&mut self.text)
    }

    pub(crate) fn swap_text(&mut self, text: Text) {
        self.text = text;
    }

    pub fn spans(&self) -> &SpanTree {
        &self.spans
    }

    pub fn anchors(&self) -> &AnchorTree {
        &self.anchors
    }

    pub(crate) fn anchors_mut(&mut self) -> &mut AnchorTree {
        &mut self.anchors
    }

    pub fn decor(&self) -> &DecorStore {
        &self.decor
    }

    pub(crate) fn has_span_guards(&self) -> bool {
        self.spans.has_guards()
    }

    /// The last save may no longer hold this text. Undo cannot make it safe to discard.
    pub fn forget_saved(&mut self) {
        self.saved = None;
    }

    /// Whether an unsaved copy has never been edited or saved, including edits in this command.
    pub fn untouched_copy(&self) -> bool {
        self.file.is_none()
            && self.saved.is_none()
            && self.version() == Version::ZERO
            && self.open_tx().is_none_or(OpenTx::is_empty)
    }

    /// Whether saving `other` wrote the same source revision this draft keeps.
    pub fn saved_in_copy(&self, other: &Self) -> bool {
        self.untouched_copy()
            && other.file.is_some()
            && other.saved_version() == Some(Version::ZERO)
            && self.meta() == other.meta()
            && self
                .ext
                .get::<KeptFrom>()
                .is_some_and(|from| other.ext.get::<KeptFrom>() == Some(from))
    }

    pub(crate) fn map_derived(&mut self, cs: &ChangeSet) {
        self.map_derived_through(cs, cs);
    }

    /// Map positions and decorations through individual edits to preserve the gaps.
    /// Spans and items use the combined change because they cost work per edit.
    pub(crate) fn map_derived_through(&mut self, cs: &ChangeSet, fine: &ChangeSet) {
        self.output_point = self.output_point.map(|p| fine.map(p, Assoc::Before));
        if let Some(sels) = &mut self.last_sels {
            sels.map(fine, Assoc::Before);
        }
        self.anchors.apply(fine);
        crate::list::locations::map_locations(self, fine);
        Arc::make_mut(&mut self.spans).apply(cs, Inherit::None);
        Arc::make_mut(&mut self.decor).apply(fine);
        self.items.apply(cs);
    }

    pub(crate) fn commit_version(&mut self, c: Committed, undo: UndoRecord) {
        self.version = c.version;
        self.changes.record(c.version, Arc::clone(&c.changes));
        match undo {
            UndoRecord::Node(merge, before, after, redo) => {
                if let Err(full) = self.history.record_with_redo(c, redo, merge, before, after) {
                    tracing::warn!(target: "ned_core", "{full}: it starts over at this change");
                }
            }
            UndoRecord::Amend(after, redo) => {
                if !self.history.amend(c, redo, after) {
                    self.restart_history();
                }
            }
            UndoRecord::Navigate => {}
            UndoRecord::Barrier => {
                if !self.history.update_prefix(&c) {
                    self.restart_history();
                }
            }
        }
    }

    /// Start an empty editable prompt after the current read-only text. Subsequent
    /// `NO_UNDO` writes confined to that prefix move the prompt's undo history with it.
    pub fn start_prompt_history(&mut self) {
        self.history = UndoTree::after_prefix(self.history.policy(), UndoLimits::default(), self.text.len());
        self.history_base = self.version;
    }

    pub fn restart_history(&mut self) {
        if self.history.policy() == HistoryPolicy::Record {
            self.history = UndoTree::new(HistoryPolicy::Record, UndoLimits::default());
            self.history_base = self.version;
        }
    }

    /// Changing policy resets history at the current version.
    pub fn set_history_policy(&mut self, policy: HistoryPolicy) {
        if self.history.policy() != policy {
            self.history = UndoTree::new(policy, UndoLimits::default());
            self.history_base = self.version;
        }
    }

    pub fn history(&self) -> &UndoTree {
        &self.history
    }

    /// Keep this undo state reachable while a preview holds the returned point.
    pub fn pin_undo_state(&mut self, state: ned_text::NodeIx) -> Arc<ned_text::NodeIx> {
        self.history.pin_state(state)
    }

    /// History nodes from earlier versions are invalid.
    pub fn history_base(&self) -> Version {
        self.history_base
    }

    pub(crate) fn history_mut(&mut self) -> &mut UndoTree {
        &mut self.history
    }

    pub fn changes(&self) -> &ChangeLog {
        &self.changes
    }

    /// On `search.lines` abort, call only for a previously clean source with no intervening save.
    pub fn set_unmodified(&mut self) {
        self.mark_saved(self.version());
    }

    pub fn saved_version(&self) -> Option<Version> {
        self.saved
    }

    /// Ignore late saves of older versions. Use the current time until file sync supplies the mtime.
    pub fn mark_saved(&mut self, at: Version) {
        if self.saved.is_some_and(|saved| saved > at) {
            return;
        }
        self.saved = Some(at);
        self.history.record_save(at, SystemTime::now());
    }

    /// Initial loads bypass undo and events. The loader clears `LOADING`.
    pub(crate) fn load(&mut self, text: Text, form: FileForm) {
        self.text = text;
        self.form = form;
        self.version = self.version.next();
        self.restart_history();
        self.changes = ChangeLog::new();
        self.mark_saved(self.version);
    }

    /// Log streamed insertions for position mapping without creating undo nodes.
    pub(crate) fn append_loaded(&mut self, part: &Text, changes: Arc<ChangeSet>) -> Version {
        self.text = self.text.appended(part);
        self.version = self.version.next();
        self.changes.record(self.version, changes);
        self.restart_history();
        self.mark_saved(self.version);
        self.version
    }

    pub(crate) fn set_meta(&mut self, meta: TextMeta) {
        self.form = FileForm::from(meta);
    }

    pub(crate) fn set_name(&mut self, name: Arc<str>) {
        self.name = name;
    }

    pub(crate) fn set_created(&mut self, created: u64) {
        self.created = created;
    }
}

/// A buffer that stores its text elsewhere uses this hook to keep unconfirmed edits before it goes.
pub struct KeepUnsaved(pub fn(&mut Editor, BufferId));

/// The same text can outlive its source or need another copy while the exit questions are open.
#[derive(PartialEq, Eq)]
pub(crate) struct KeptFrom(BufferId, Version);

pub fn unsaved_copy(ed: &mut Editor, source: BufferId, version: Version, spec: BufferSpec) -> BufferId {
    let copy = ed.create_buffer(spec.with_flags(BufferFlags::UNTITLED));
    if let Some(buffer) = ed.buffers.get_mut(copy) {
        buffer.forget_saved();
        buffer.ext.insert(KeptFrom(source, version));
    }
    ed.queue_event(EventKind::BufferCreated, Some(copy), Vec::new());
    copy
}

/// Include the last edit even when the same command kills the buffer.
pub fn keep_unsaved(ed: &mut Editor, b: BufferId) {
    if let Some(&KeepUnsaved(keep)) = ed.buffers.get(b).and_then(|buffer| buffer.ext.get()) {
        commit_or_report(ed, b);
        keep(ed, b);
    }
}

/// What an exit answer or a recovery copy covers. Settings and the file can change without an edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsaved {
    /// The document, or the source of an untouched draft.
    buffer: BufferId,
    version: Version,
    /// The visited file. Drafts and hex views have none.
    pub file: Option<PathBuf>,
    /// Restarts keep scratch text in the session and verify it separately.
    pub scratch: bool,
    meta: TextMeta,
}

/// An untouched copy still represents its source version after the original is gone.
pub fn keep_all_unsaved(ed: &mut Editor) -> Vec<Unsaved> {
    let buffers: Vec<_> = ed
        .buffers
        .iter()
        .filter(|(_, b)| b.ext.get::<KeepUnsaved>().is_some())
        .map(|(id, _)| id)
        .collect();
    for id in buffers {
        keep_unsaved(ed, id);
    }
    // Count this command's edits. An explicit transaction still belongs to its caller.
    for id in ed.open_owned_by(|owner| owner != TxOwner::Explicit) {
        if ed
            .buffers
            .get(id)
            .is_some_and(|b| b.is_document() || b.user_scratch())
        {
            commit_or_report(ed, id);
        }
    }
    ed.buffers
        .iter()
        .filter(|(_, b)| b.unsaved_file() || b.unsaved_scratch())
        .map(|(id, b)| {
            let (buffer, version) = b
                .ext
                .get::<KeptFrom>()
                .filter(|_| b.untouched_copy())
                .map_or((id, b.version()), |from| (from.0, from.1));
            Unsaved {
                buffer,
                version,
                file: b.file.as_ref().map(|file| file.path.clone()),
                scratch: b.unsaved_scratch(),
                meta: *b.meta(),
            }
        })
        .collect()
}

/// A tool buffer may run its process under a session that also owns other jobs.
pub struct SessionJob(pub ned_base::SessionId);

pub fn owned_jobs(sv: &Services, b: &Buffer) -> Vec<String> {
    let owner = ned_proc::Owner::Buffer(b.id);
    let session = b
        .ext
        .get::<SessionJob>()
        .map(|job| ned_proc::Owner::Session(job.0));
    sv.jobs
        .list()
        .into_iter()
        .filter(|job| job.owner == owner || session.as_ref() == Some(&job.owner))
        .map(|job| match job.pid {
            Some(pid) => format!("{} (pid {pid})", job.label),
            None => job.label,
        })
        .collect()
}

pub fn buffer_jobs(sv: &Services, b: BufferId) -> impl Iterator<Item = ned_proc::JobInfo> {
    let owner = ned_proc::Owner::Buffer(b);
    sv.jobs.list().into_iter().filter(move |job| job.owner == owner)
}

/// Include jobs still in the spawn queue.
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::BufferKilled,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(|cx, args| {
            if let Some(id) = args.first().and_then(Value::as_buffer) {
                cx.services().jobs.kill_owned_by(&ned_proc::Owner::Buffer(id));
            }
            Ok(Value::Nil)
        })),
        owner: reg.unit(),
    });
    Ok(())
}
