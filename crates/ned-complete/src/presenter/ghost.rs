// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Completion and kill ring previews keep the cursor before the virtual text
//! and show it only in the originating view.

use std::sync::Arc;

use ned_base::{BufferId, DecorId, Pos, ViewId};
use ned_core::decor::namespace;
use ned_core::{Cx, Editor};
use ned_text::{CursorRel, DecorKind, DecorScope, Decoration, Gravity, Side, StyledText};

const NAMESPACE: &str = "complete.ghost";

pub const GHOST_FACE: &str = "completion-inline";

pub const GHOST_UNIQUE_FACE: &str = "completion-inline-unique";

#[derive(Debug)]
pub struct Ghost {
    buffer: BufferId,
    view: ViewId,
    decoration: Option<DecorId>,
}

impl Ghost {
    pub fn show(cx: &mut Cx<'_>, view: ViewId, at: Pos, suffix: impl Into<Arc<str>>) -> Option<Ghost> {
        Self::shared(cx, view, at, suffix.into(), GHOST_FACE)
    }

    pub fn show_in(cx: &mut Cx<'_>, view: ViewId, at: Pos, suffix: &str, face: &str) -> Option<Ghost> {
        Self::shared(cx, view, at, Arc::from(suffix), face)
    }

    fn shared(cx: &mut Cx<'_>, view: ViewId, at: Pos, suffix: Arc<str>, face: &str) -> Option<Ghost> {
        let buffer = cx.editor().views.get(view)?.buffer;
        let mut ghost = Ghost {
            buffer,
            view,
            decoration: None,
        };
        ghost.replace(cx.editor(), at, suffix, face);
        Some(ghost)
    }

    pub fn update(&mut self, ed: &mut Editor, at: Pos, suffix: &str) {
        self.update_in(ed, at, suffix, GHOST_FACE);
    }

    pub fn update_in(&mut self, ed: &mut Editor, at: Pos, suffix: &str, face: &str) {
        self.replace(ed, at, Arc::from(suffix), face);
    }

    fn replace(&mut self, ed: &mut Editor, at: Pos, suffix: Arc<str>, face: &str) {
        self.remove(ed);
        if suffix.is_empty() {
            return;
        }
        let ns = namespace(ed, NAMESPACE);
        let face = ed.reg.faces.id(face);
        ed.flush(self.buffer);
        let Some(b) = ed.buffers.get_mut(self.buffer) else {
            return;
        };
        let at = at.min(b.text().len());
        let decoration = Decoration {
            range: at..at,
            kind: DecorKind::Inline {
                text: StyledText::shared(suffix, face),
                side: Side::After,
                cursor: CursorRel::BeforeText,
            },
            priority: 0,
            scope: DecorScope::View(self.view),
            gravity: (Gravity::Left, Gravity::Left),
            evaporate: false,
            data: None,
        };
        self.decoration = Some(b.derived().decor.add(ns, decoration));
    }

    pub fn clear(mut self, ed: &mut Editor) {
        self.remove(ed);
    }

    fn remove(&mut self, ed: &mut Editor) {
        let Some(id) = self.decoration.take() else {
            return;
        };
        let ns = namespace(ed, NAMESPACE);
        ed.flush(self.buffer);
        if let Some(b) = ed.buffers.get_mut(self.buffer) {
            b.derived().decor.remove(ns, id);
        }
    }

    pub fn shown(&self, ed: &Editor) -> Option<Arc<str>> {
        let id = self.decoration?;
        let (_, _, decoration) = ed.buffers.get(self.buffer)?.decor().get(id)?;
        match &decoration.kind {
            DecorKind::Inline { text, .. } => Some(Arc::clone(&text.text)),
            _ => None,
        }
    }
}

/// Ghost text registers nothing. It looks up the faces by name when shown.
pub(crate) fn install(
    _reg: &mut ned_core::registry::Registrar<'_>,
) -> Result<(), ned_core::registry::RegisterError> {
    Ok(())
}
