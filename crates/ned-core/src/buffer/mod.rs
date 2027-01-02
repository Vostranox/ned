// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Buffer text is current during a transaction. Flush pending edits before using
//! positions in derived structures.

pub mod external;
pub mod kind;
pub mod lifecycle;
pub mod name;
pub mod narrow;
pub mod provider;
pub mod state;

use std::fmt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, ModeId, Pos, Version};
use ned_text::{
    AnchorTree, ChangeLog, DecorStore, HistoryPolicy, SelectionSet, SpanTree, Text, TextMeta, UndoTree,
};
use smallvec::SmallVec;

pub use self::external::ExternalText;
pub use self::kind::{BufferKind, BufferKindDef, BufferProps, Role, Visibility};
pub use self::provider::{BufferProvider, Refresh};
use crate::edit::open_tx::OpenTx;
use crate::ext::Extensions;
use crate::files::FileBinding;
use crate::files::encoding::FileForm;
use crate::list::index::ItemIndex;
use crate::modal::state::ModalSlot;
use crate::option::scope::OptionCell;
use crate::registry::{RegisterError, Registrar};
use crate::select::marks::MarkRing;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct BufferFlags: u32 {
        /// Edits are refused (unless the transaction is writable).
        const READ_ONLY = 1;
        /// Its file is still loading; read-only until loaded.
        const LOADING = 1 << 2;
        /// Its file changed on disk while it was modified.
        const CONFLICT = 1 << 3;
        /// A contained panic touched it.
        const TAINTED = 1 << 4;
        const NO_LINE_NUMBERS = 1 << 5;
        /// Only internal subscribers may see `buffer.changed` before masked input becomes `*`s.
        const SECRET = 1 << 6;
        /// A new document whose first save asks for a file name.
        const UNTITLED = 1 << 7;
        /// The byte writer owns this view, regardless of its display kind.
        const HEX = 1 << 8;
        /// Decrypted text lives in a read-only view with no file binding.
        const DECRYPTED = 1 << 9;
    }
}

#[derive(Clone, Debug)]
pub struct BufferSpec {
    /// The requested title; made unique on clashes (see [`name`]).
    pub name: Arc<str>,
    pub kind: BufferKind,
    pub props: BufferProps,
    pub dir: PathBuf,
    pub text: Text,
    pub history: HistoryPolicy,
    pub flags: BufferFlags,
}

impl BufferSpec {
    pub fn new(name: &str, kind: BufferKind) -> Self {
        Self {
            name: Arc::from(name),
            kind,
            props: BufferProps::of(kind),
            dir: PathBuf::new(),
            text: Text::new(),
            history: HistoryPolicy::Record,
            flags: BufferFlags::empty(),
        }
    }

    pub fn scratch(name: &str) -> Self {
        Self::new(name, BufferKind::Scratch)
    }

    pub fn log(name: &str) -> Self {
        Self {
            history: HistoryPolicy::None,
            flags: BufferFlags::READ_ONLY,
            ..Self::new(name, BufferKind::Log)
        }
    }

    #[must_use]
    pub fn tool(mut self, kind: &str) -> Self {
        self.props = BufferProps::new(Role::Tool, kind);
        self
    }

    #[must_use]
    pub fn internal(mut self, kind: &str) -> Self {
        self.props = BufferProps::new(Role::Internal, kind);
        self
    }

    #[must_use]
    pub fn with_props(mut self, props: BufferProps) -> Self {
        self.props = props;
        self
    }

    #[must_use]
    pub fn in_dir(mut self, dir: PathBuf) -> Self {
        self.dir = dir;
        self
    }

    #[must_use]
    pub fn with_text(mut self, text: Text) -> Self {
        self.text = text;
        self
    }

    #[must_use]
    pub fn with_flags(mut self, flags: BufferFlags) -> Self {
        self.flags = flags;
        self
    }
}

/// A user has edited this scratch since it was last empty.
pub(crate) struct ScratchEdit;

/// A tool can show history in place of its unsent text. Recover the draft as plain scratch.
pub struct ScratchDraft(pub fn(&Buffer) -> Text);

/// A user restriction survives modes that make their buffers temporarily read-only.
struct ExplicitReadOnly;

pub struct Buffer {
    pub id: BufferId,
    created: u64,
    /// Last visit in a focused editor window. Zero until the first visit.
    pub last_visited: u64,
    name: Arc<str>,
    pub kind: BufferKind,
    /// Once adopted as notes, a scratch buffer keeps its discard and recovery protection.
    pub(crate) scratch_notes: bool,
    pub props: BufferProps,
    text: Text,
    pub(crate) form: FileForm,
    version: Version,
    saved: Option<Version>,
    history_base: Version,
    pub flags: BufferFlags,
    pub dir: PathBuf,
    pub file: Option<FileBinding>,
    pub major: ModeId,
    pub minors: SmallVec<[ModeId; 8]>,
    pub modal: ModalSlot,
    pub opts: OptionCell,
    anchors: AnchorTree,
    pub(crate) spans: Arc<SpanTree>,
    pub(crate) decor: Arc<DecorStore>,
    pub items: ItemIndex,
    history: UndoTree,
    changes: ChangeLog,
    open: Option<OpenTx>,
    pub marks: MarkRing,
    pub provider: Option<Rc<dyn BufferProvider>>,
    /// Where a window following this buffer's live output places its cursor.
    pub output_point: Option<Pos>,
    /// The selections the next view showing it starts with.
    pub last_sels: Option<SelectionSet>,
    pub ext: Extensions,
}

impl fmt::Debug for Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Buffer")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("props", &self.props)
            .field("version", &self.version)
            .field("flags", &self.flags)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct Derived<'a> {
    pub anchors: &'a mut AnchorTree,
    pub spans: &'a mut SpanTree,
    pub decor: &'a mut DecorStore,
    pub items: &'a mut ItemIndex,
}

/// The `Send` parts of a killed buffer, dropped on `ned-reaper`.
#[derive(Debug)]
pub struct BufferHeavy {
    pub text: Text,
    pub history: UndoTree,
    pub changes: ChangeLog,
    pub anchors: AnchorTree,
    pub spans: Arc<SpanTree>,
    pub decor: Arc<DecorStore>,
}

pub struct BufferLocal {
    pub provider: Option<Rc<dyn BufferProvider>>,
    pub items: ItemIndex,
    pub ext: Extensions,
}

impl fmt::Debug for BufferLocal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufferLocal").finish_non_exhaustive()
    }
}

impl Buffer {
    pub fn is_decrypted(&self) -> bool {
        self.flags.contains(BufferFlags::DECRYPTED)
    }

    pub fn update_props(&mut self, set: impl FnOnce(&mut BufferProps)) {
        set(&mut self.props);
        self.scratch_notes |= self.kind == BufferKind::Scratch && self.props.role == Role::Scratch;
    }

    /// Explicit requests from commands and scripts. Modes set the temporary flag directly.
    pub fn set_read_only(&mut self, on: bool) {
        self.flags.set(BufferFlags::READ_ONLY, on);
        if on {
            self.ext.insert(ExplicitReadOnly);
        } else {
            self.ext.remove::<ExplicitReadOnly>();
        }
    }

    pub fn explicitly_read_only(&self) -> bool {
        self.ext.get::<ExplicitReadOnly>().is_some()
    }

    pub fn name(&self) -> &Arc<str> {
        &self.name
    }

    /// Creation order survives slot reuse but can change on session restore or placeholder replacement.
    pub fn created(&self) -> u64 {
        self.created
    }

    pub fn text(&self) -> &Text {
        &self.text
    }

    pub fn meta(&self) -> &TextMeta {
        &self.form.meta
    }

    pub fn form(&self) -> FileForm {
        self.form
    }

    /// The API revision: +1 per commit.
    pub fn version(&self) -> Version {
        self.version
    }

    /// Undo commits a new version even when it restores the saved text. Compare undo nodes
    /// while the saved version is still in history.
    pub fn modified(&self) -> bool {
        match self.history.policy() {
            HistoryPolicy::Record if self.saved.is_some_and(|saved| saved >= self.history_base) => {
                self.history.modified()
            }
            HistoryPolicy::Record | HistoryPolicy::None => self.saved != Some(self.version),
        }
    }

    pub(crate) fn scratch_draft(&self) -> Option<&ScratchDraft> {
        if self.kind != BufferKind::Scratch || self.is_document() {
            return None;
        }
        self.ext.get()
    }

    pub(crate) fn recovery_draft(&self) -> Option<Text> {
        self.scratch_draft().map(|ScratchDraft(draft)| draft(self))
    }

    /// Restart verification and emergency copies must see the same text as the session recipe.
    pub fn recovery_text(&self) -> Text {
        self.recovery_draft().unwrap_or_else(|| self.text.clone())
    }

    pub(crate) fn user_scratch(&self) -> bool {
        (self.scratch_notes || self.scratch_draft().is_some())
            && self.provider.is_none()
            && !self.is_document()
    }

    /// User notes need discard confirmation and recovery, but have no file to save.
    pub fn unsaved_scratch(&self) -> bool {
        if let Some(draft) = self.recovery_draft() {
            return !draft.is_empty();
        }
        self.user_scratch()
            && self.ext.get::<ScratchEdit>().is_some()
            && !self.text.is_empty()
            && self.modified()
    }

    /// Hex views save bytes through their own writer.
    pub fn is_hex(&self) -> bool {
        self.flags.contains(BufferFlags::HEX)
    }

    fn is_document(&self) -> bool {
        self.file.is_some()
            || self.flags.contains(BufferFlags::UNTITLED)
            || self.is_hex()
            || self.ext.get::<lifecycle::OwnText>().is_some()
    }

    /// Whether closing the document would discard unsaved text, file metadata or hex edits.
    pub fn unsaved_file(&self) -> bool {
        self.is_document()
            && (self.modified()
                || self
                    .ext
                    .get::<crate::files::sync::FileSync>()
                    .is_some_and(|sync| sync.meta_changed))
    }

    /// The text save and discard questions skip hex views, which ask their own questions.
    pub fn unsaved_text(&self) -> bool {
        !self.is_hex() && self.unsaved_file()
    }

    pub fn text_and_ext(&mut self) -> (&Text, &mut Extensions) {
        (&self.text, &mut self.ext)
    }

    /// The derived structures. Call `Editor::flush` for this buffer first.
    pub fn derived(&mut self) -> Derived<'_> {
        Derived {
            anchors: &mut self.anchors,
            spans: Arc::make_mut(&mut self.spans),
            decor: Arc::make_mut(&mut self.decor),
            items: &mut self.items,
        }
    }

    pub fn into_parts(mut self) -> (BufferHeavy, BufferLocal) {
        if !self.items.is_empty() {
            self.items.retire();
        }
        let heavy = BufferHeavy {
            text: self.text,
            history: self.history,
            changes: self.changes,
            anchors: self.anchors,
            spans: self.spans,
            decor: self.decor,
        };
        let local = BufferLocal {
            provider: self.provider,
            items: self.items,
            ext: self.ext,
        };
        (heavy, local)
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
