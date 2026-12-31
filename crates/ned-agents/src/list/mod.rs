// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The agents list uses the ACP title or the first nonblank line of the last prompt.
//! A wait or failure reason temporarily takes precedence.

pub mod row;
pub mod tick;

use std::sync::Arc;

use ned_base::{FaceId, SessionId};
use ned_core::Editor;
use ned_core::face::palette_face;
use ned_core::registry::{RegisterError, Registrar};
use rustc_hash::FxHashMap;

use crate::session::{AgentSession, AgentState, Surface};

pub(crate) const TASK_CHARS: usize = 200;

#[derive(Default)]
struct Tasks(FxHashMap<SessionId, Arc<str>>);

pub fn note_prompt(cx: &mut ned_core::Cx<'_>, id: SessionId, prompt: &str) {
    let Some(line) = prompt.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return;
    };
    let task: String = line.chars().take(TASK_CHARS).collect();
    if prompted(cx.editor(), id).as_deref() != Some(&task) {
        cx.editor()
            .ext
            .get_or_default::<Tasks>()
            .0
            .insert(id, Arc::from(task));
        crate::list_buffer::changed(cx);
    }
}

/// The saved task, independent of a temporary wait or failure.
pub(crate) fn prompted(ed: &Editor, id: SessionId) -> Option<Arc<str>> {
    ed.ext.get::<Tasks>().and_then(|t| t.0.get(&id)).cloned()
}

pub(crate) fn forget(ed: &mut Editor, id: SessionId) {
    if let Some(tasks) = ed.ext.get_mut::<Tasks>() {
        tasks.0.remove(&id);
    }
}

pub(crate) fn task(ed: &Editor, session: &AgentSession) -> Option<Arc<str>> {
    let reason = session.reason.clone();
    if matches!(session.state, AgentState::Blocked | AgentState::Error) && reason.is_some() {
        return reason;
    }
    let prompted = prompted(ed, session.id);
    match session.surface {
        Surface::Terminal(b) => prompted.or_else(|| ned_term::manager::title(ed, b)),
        Surface::Acp(_) => crate::hub::acp_ref(ed, session.id)
            .and_then(|link| link.title.clone())
            .or(prompted),
        Surface::External => prompted,
    }
    .or(reason)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ChipFaces(pub(crate) [FaceId; 5]);

impl ChipFaces {
    pub(crate) fn of(self, state: AgentState) -> FaceId {
        let i = match state {
            AgentState::Blocked | AgentState::Error => 0,
            AgentState::Working => 1,
            AgentState::Done => 2,
            AgentState::Idle => 3,
            AgentState::Unknown => 4,
        };
        self.0[i]
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TableFaces {
    pub(crate) current: FaceId,
    pub(crate) detail: FaceId,
    pub(crate) column: FaceId,
}

pub(crate) fn faces(ed: &Editor) -> Option<(ChipFaces, TableFaces)> {
    Some((*ed.ext.get::<ChipFaces>()?, *ed.ext.get::<TableFaces>()?))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let shared = |reg: &mut Registrar<'_>, name: &str| {
        reg.editor()
            .reg
            .faces
            .id(name)
            .ok_or_else(|| RegisterError::Invalid(Arc::from(format!("the face {name} is not defined"))))
    };
    let table = TableFaces {
        current: shared(reg, "list-table-current")?,
        detail: shared(reg, "list-table-detail")?,
        column: shared(reg, "list-table-column")?,
    };
    reg.extension(table);
    let chip = |reg: &mut Registrar<'_>, state: &str, fg: &str, bg: &str| {
        reg.face(&format!("agents-chip-{state}"), palette_face(Some(fg), Some(bg)))
    };
    let faces = ChipFaces([
        chip(reg, "blocked", "red", "bg-red-muted"),
        chip(reg, "working", "yellow", "bg-yellow-muted"),
        chip(reg, "done", "green", "bg-green-muted"),
        chip(reg, "idle", "quartz1", "bg-quartz"),
        chip(reg, "unknown", "quartz0", "bg-quartz"),
    ]);
    reg.extension(faces);
    Ok(())
}
