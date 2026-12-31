// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Buffer marks and the global mark ring follow edits through anchors.
//! Each window keeps its own navigation history in [`crate::view::jumps`].

use std::collections::VecDeque;

use ned_base::{AnchorId, BufferId, ViewId};
use ned_text::{Gravity, Selection};

use crate::command::def::CmdError;
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

pub const MARK_RING_SIZE: usize = 16;

#[derive(Clone, Debug, Default)]
pub struct MarkRing {
    marks: VecDeque<AnchorId>,
}

impl MarkRing {
    /// Pushes a mark; returns the anchor that fell off the ring, for the caller to release.
    pub fn push(&mut self, a: AnchorId) -> Option<AnchorId> {
        self.marks.push_front(a);
        (self.marks.len() > MARK_RING_SIZE)
            .then(|| self.marks.pop_back())
            .flatten()
    }

    /// Takes the newest mark and moves it to the oldest end.
    pub fn rotate(&mut self) -> Option<AnchorId> {
        let newest = self.marks.pop_front()?;
        self.marks.push_back(newest);
        Some(newest)
    }

    /// For `mark.pop`, moves `current` to the oldest end and takes the newest entry off the ring
    /// as the new mark. With an empty ring `current` stays the mark.
    pub fn cycle(&mut self, current: AnchorId) -> AnchorId {
        match self.marks.pop_front() {
            Some(newest) => {
                self.marks.push_back(current);
                newest
            }
            None => current,
        }
    }

    pub fn len(&self) -> usize {
        self.marks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    /// The marks, newest first.
    pub fn iter(&self) -> impl Iterator<Item = AnchorId> + '_ {
        self.marks.iter().copied()
    }
}

#[derive(Clone, Debug, Default)]
pub struct GlobalMarkRing {
    marks: VecDeque<(BufferId, AnchorId)>,
}

impl GlobalMarkRing {
    /// Pushes a mark; returns the one that fell off the ring.
    pub fn push(&mut self, buffer: BufferId, a: AnchorId) -> Option<(BufferId, AnchorId)> {
        self.marks.push_front((buffer, a));
        (self.marks.len() > MARK_RING_SIZE)
            .then(|| self.marks.pop_back())
            .flatten()
    }

    /// Takes the newest mark and moves it to the oldest end.
    pub fn rotate(&mut self) -> Option<(BufferId, AnchorId)> {
        let newest = self.marks.pop_front()?;
        self.marks.push_back(newest);
        Some(newest)
    }

    pub fn pop(&mut self) -> Option<(BufferId, AnchorId)> {
        self.marks.pop_front()
    }

    pub fn forget(&mut self, buffer: BufferId) {
        self.marks.retain(|(b, _)| *b != buffer);
    }

    pub fn len(&self) -> usize {
        self.marks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    /// The marks, newest first.
    pub fn iter(&self) -> impl Iterator<Item = (BufferId, AnchorId)> + '_ {
        self.marks.iter().copied()
    }
}

/// Record the departure point in the global mark ring before switching buffers.
pub fn push_jump(ed: &mut Editor, view: ViewId) -> Result<(), CmdError> {
    let b = crate::view::flushed_buffer_of(ed, view)?;
    let head = ed.views[view].sels.primary().head;
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return Ok(());
    };
    let anchor = buffer.derived().anchors.create(head, Gravity::Left);
    if let Some((gone_buffer, gone)) = ed.jumps.push(b, anchor)
        && let Some(owner) = ed.buffers.get_mut(gone_buffer)
    {
        owner.derived().anchors.release(gone);
    }
    Ok(())
}

/// Rotate live marks to the oldest end of the ring. Discard marks from killed buffers.
pub fn pop_jump(ed: &mut Editor, view: ViewId) -> Result<(), CmdError> {
    if ed.views.get(view).is_none() {
        return Err(CmdError::user(crate::view::WINDOW_CLOSED));
    }
    loop {
        let (b, anchor) = ed
            .jumps
            .iter()
            .next()
            .ok_or_else(|| CmdError::user("No global mark set"))?;
        ed.flush(b);
        let Some(at) = ed
            .buffers
            .get_mut(b)
            .and_then(|buffer| buffer.derived().anchors.pos(anchor))
        else {
            ed.jumps.pop();
            continue;
        };
        let view = if ed.views[view].buffer == b {
            view
        } else {
            ed.show_buffer(view, b)
        };
        if !ed.views.get(view).is_some_and(|v| v.buffer == b) {
            return Err(CmdError::user(crate::view::WINDOW_CLOSED));
        }
        ed.jumps.rotate();
        ed.flush(b);
        let sels = &mut ed.views[view].sels;
        let index = sels.primary_index();
        let primary = *sels.primary();
        sels.set(
            index,
            Selection {
                head: at,
                goal: None,
                ..primary
            },
        );
        return Ok(());
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_without_an_origin_cannot_consume_a_global_mark() {
        use crate::buffer::BufferSpec;
        use crate::view::ViewRole;
        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let b = ed.create_buffer(BufferSpec::scratch("a").with_text(ned_text::Text::from("abcdef")));
        let window = ed.create_view(b, ViewRole::Window, 3);
        push_jump(&mut ed, window).expect("mark");
        ed.views[window].sels.set(0, Selection::at(5));
        push_jump(&mut ed, window).expect("second mark");
        let other = ed.create_buffer(BufferSpec::scratch("other"));
        let prompt = ed.create_view(other, ViewRole::Prompt, 0);
        ed.prompts.insert_with_key(|id| crate::prompt::Prompt {
            id,
            buffer: other,
            view: prompt,
            depth: 1,
            origin: ViewId::default(),
            parent: None,
            launched: false,
        });
        let first = ed.jumps.iter().next();
        assert!(pop_jump(&mut ed, prompt).is_err());
        assert_eq!(ed.views[prompt].sels.primary().head, 0);
        assert_eq!(ed.jumps.iter().next(), first);
    }
}
