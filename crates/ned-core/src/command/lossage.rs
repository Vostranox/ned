// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Recent input for `help.lossage`. Only the last key of a sequence carries its command.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use ned_base::{CommandId, ViewId};
use ned_display::{Key, KeyOrText};

use super::dispatch::LossageSink;
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

pub const CAPACITY: usize = 300;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Typed {
    /// A key or one character.
    Key(Key),
    /// Longer text.
    Text(Box<str>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stroke {
    pub typed: Typed,
    pub command: Option<CommandId>,
}

#[derive(Debug)]
pub struct Lossage(RefCell<VecDeque<(ViewId, Stroke)>>);

impl Default for Lossage {
    fn default() -> Self {
        Self(RefCell::new(VecDeque::with_capacity(CAPACITY)))
    }
}

impl Lossage {
    fn strokes(&self, ed: &Editor) -> Vec<Stroke> {
        self.0
            .borrow()
            .iter()
            .filter(|(v, _)| !crate::prompt::buffer::watching(ed, *v))
            .map(|(_, stroke)| stroke.clone())
            .collect()
    }

    fn push(&self, typed: Typed, command: Option<CommandId>, view: ViewId) {
        let mut ring = self.0.borrow_mut();
        if ring.len() == CAPACITY {
            ring.pop_front();
        }
        ring.push_back((view, Stroke { typed, command }));
    }
}

impl LossageSink for Lossage {
    fn key(&self, chord: &KeyOrText, command: Option<CommandId>, view: ViewId) {
        self.push(typed_of(chord), command, view);
    }
}

pub(crate) fn forget_view(ed: &Editor, view: ViewId) {
    if let Some(ring) = ed.ext.get::<Rc<Lossage>>() {
        ring.0.borrow_mut().retain(|(v, _)| *v != view);
    }
}

fn typed_of(chord: &KeyOrText) -> Typed {
    match chord {
        KeyOrText::Chord(key) => Typed::Key(*key),
        KeyOrText::Text(text) => chord.key().map_or_else(|| Typed::Text(text.clone()), Typed::Key),
    }
}

/// Oldest first. Empty before the ring is installed.
pub fn recent(ed: &Editor) -> Vec<Stroke> {
    ed.ext
        .get::<Rc<Lossage>>()
        .map(|ring| ring.strokes(ed))
        .unwrap_or_default()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let ring = Rc::new(Lossage::default());
    reg.lossage_sink(Rc::clone(&ring) as Rc<dyn LossageSink>);
    reg.editor().ext.insert(ring);
    Ok(())
}
