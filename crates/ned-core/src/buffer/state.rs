// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Features supply buffer state for switchers. Call [`state_changed`] to refresh open switchers.

use std::sync::Arc;

use ned_base::{BufferId, FaceId, UnitId};

use crate::cx::Cx;
use crate::editor::Editor;
use crate::event::EventKind;
use crate::registry::Registrar;

pub const STATE_CHANGED: &str = "buffer.state_changed";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BufferState {
    /// The project to show beside the name, which an agent can specify independently of its terminal.
    pub project: Option<Arc<str>>,
    /// Current task, when it differs from the status text.
    pub task: Option<Arc<str>>,
    pub icon: Option<(ned_display::Icon, FaceId)>,
    pub face: FaceId,
    /// Spell out the state so colour is never the only cue.
    pub label: String,
    /// `terminal.switch` ranks alternatives to the previous terminal highest first. Zero is unranked.
    pub rank: u8,
    /// The elapsed time in the label, also shown separately at the panel's edge.
    pub clock: Option<String>,
}

impl BufferState {
    pub fn detail(&self, ed: &Editor, b: BufferId, grouped_by_space: bool) -> String {
        let project = self.project.clone().or_else(|| {
            ed.buffers
                .get(b)
                .map(|buf| crate::project::root::display_name(ed, &buf.dir))
        });
        let mut text = place(ed, b, project.as_deref().unwrap_or_default(), grouped_by_space);
        if let Some(task) = self.task.as_deref().filter(|task| !task.is_empty()) {
            if !text.is_empty() {
                text.push_str("  ");
            }
            text.push_str(&task.replace(char::is_control, " "));
        }
        text
    }
}

/// Space and current project not already shown by the name or group heading.
pub fn place(ed: &Editor, b: BufferId, project: &str, grouped_by_space: bool) -> String {
    let Some(buffer) = ed.buffers.get(b) else {
        return String::new();
    };
    let space = (!grouped_by_space && crate::space::ids(ed).len() > 1)
        .then(|| crate::space::origin(ed, b).and_then(|id| crate::space::name(ed, id)))
        .flatten();
    let prefix = buffer.name().rsplit_once('/').map(|(p, _)| p);
    [space.as_deref(), Some(project)]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty() && Some(*s) != prefix)
        .fold(String::new(), |mut path, part| {
            if path != part {
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(part);
            }
            path
        })
}

pub type BufferStateOf = fn(&Editor, BufferId) -> Option<BufferState>;

#[derive(Default)]
struct BufferStates(Vec<(BufferStateOf, UnitId)>);

pub fn define_buffer_state(reg: &mut Registrar<'_>, of: BufferStateOf) {
    let unit = reg.unit();
    reg.editor()
        .ext
        .get_or_default::<BufferStates>()
        .0
        .push((of, unit));
    reg.record(move |cx| {
        cx.editor()
            .ext
            .get_or_default::<BufferStates>()
            .0
            .retain(|(_, owner)| *owner != unit)
    });
}

pub fn buffer_state(ed: &Editor, b: BufferId) -> Option<BufferState> {
    let (of, _) = ed.ext.get::<BufferStates>()?.0.last()?;
    of(ed, b)
}

pub fn state_changed(cx: &mut Cx<'_>) {
    cx.emit(EventKind::Feature(Arc::from(STATE_CHANGED)), None, Vec::new());
}
