// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::HashMap;
use std::path::PathBuf;

use ned_base::{BufferId, FrameId, ModeId, OptionId, ViewId};

use super::def::ScopeMask;
use super::provenance::Provenance;
use super::store::ReadCache;
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum OptScope {
    Global,
    Mode(ModeId),
    Project(PathBuf),
    Buffer(BufferId),
    View(ViewId),
    EditorConfig(BufferId),
    /// A project's section for one mode (`[mode.<m>.options]` of `.ned/project.toml`).
    ProjectMode(PathBuf, ModeId),
    Frame(FrameId),
}

impl OptScope {
    /// Project values stand in for global values, and project mode sections for mode values.
    pub fn allowed(&self, mask: ScopeMask) -> bool {
        let needs = match self {
            OptScope::Global => ScopeMask::GLOBAL,
            OptScope::Mode(_) => ScopeMask::MODE,
            OptScope::Project(_) => ScopeMask::GLOBAL | ScopeMask::PROJECT,
            OptScope::ProjectMode(..) => ScopeMask::MODE | ScopeMask::PROJECT,
            OptScope::Buffer(_) | OptScope::EditorConfig(_) => ScopeMask::BUFFER,
            OptScope::View(_) => ScopeMask::VIEW,
            OptScope::Frame(_) => ScopeMask::FRAME,
        };
        mask.intersects(needs)
    }

    pub fn kind(&self) -> &'static str {
        match self {
            OptScope::Global => "global",
            OptScope::Mode(_) => "mode",
            OptScope::Project(_) => "project",
            OptScope::ProjectMode(..) => "project_mode",
            OptScope::Buffer(_) => "buffer",
            OptScope::View(_) => "view",
            OptScope::EditorConfig(_) => "editorconfig",
            OptScope::Frame(_) => "frame",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct OptionCell {
    values: HashMap<OptionId, (Value, Provenance)>,
    epoch: u64,
    pub(super) cache: ReadCache,
}

impl OptionCell {
    pub fn get(&self, id: OptionId) -> Option<&Value> {
        self.values.get(&id).map(|(v, _)| v)
    }

    pub fn get_with_provenance(&self, id: OptionId) -> Option<&(Value, Provenance)> {
        self.values.get(&id)
    }

    pub fn set(&mut self, id: OptionId, v: Value, p: Provenance) -> Option<(Value, Provenance)> {
        self.epoch += 1;
        self.values.insert(id, (v, p))
    }

    pub fn unset(&mut self, id: OptionId) -> Option<(Value, Provenance)> {
        self.epoch += 1;
        self.values.remove(&id)
    }

    /// Bumped by every change. Part of the hot-read cache's key (≤ 50 ns target).
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn ids(&self) -> impl Iterator<Item = OptionId> + '_ {
        self.values.keys().copied()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn retain(&mut self, mut keep: impl FnMut(OptionId) -> bool) {
        let before = self.values.len();
        self.values.retain(|id, _| keep(*id));
        if self.values.len() != before {
            self.epoch += 1;
        }
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
