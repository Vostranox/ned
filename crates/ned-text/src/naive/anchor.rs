// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_base::{AnchorId, Pos};
use slotmap::SlotMap;

use crate::anchor::Gravity;
use crate::change::{Assoc, ChangeSet};

#[derive(Clone, Debug, Default)]
pub struct Anchors {
    slots: SlotMap<AnchorId, Anchor>,
}

#[derive(Clone, Copy, Debug)]
struct Anchor {
    pos: Pos,
    gravity: Gravity,
    collapsed: bool,
}

impl Anchors {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create(&mut self, p: Pos, g: Gravity) -> AnchorId {
        self.slots.insert(Anchor {
            pos: p,
            gravity: g,
            collapsed: false,
        })
    }

    pub fn pos(&self, a: AnchorId) -> Option<Pos> {
        self.slots.get(a).map(|anchor| anchor.pos)
    }

    pub fn collapsed(&self, a: AnchorId) -> bool {
        self.slots.get(a).is_some_and(|anchor| anchor.collapsed)
    }

    pub fn set(&mut self, a: AnchorId, p: Pos) {
        if let Some(anchor) = self.slots.get_mut(a) {
            anchor.pos = p;
            anchor.collapsed = false;
        }
    }

    pub fn release(&mut self, a: AnchorId) {
        self.slots.remove(a);
    }

    pub fn apply(&mut self, cs: &ChangeSet) {
        if cs.is_empty() {
            return;
        }
        for anchor in self.slots.values_mut() {
            anchor.collapsed |= cs.removes(anchor.pos);
            anchor.pos = cs.map(anchor.pos, assoc(anchor.gravity));
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
}

pub(crate) fn assoc(g: Gravity) -> Assoc {
    match g {
        Gravity::Left => Assoc::Before,
        Gravity::Right => Assoc::After,
    }
}
