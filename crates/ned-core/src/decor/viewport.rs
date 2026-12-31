// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Viewport decorators run during redisplay and must never call Lua.
//! Layout draws the region, extra cursors and whitespace marks separately.

use std::ops::Range;

use ned_base::{BufferId, FaceId, NamespaceId, Pos, Version, ViewId};
use ned_text::{SelectionSet, Text};

use crate::ext::Extensions;
use crate::registry::{RegisterError, Registrar};

#[derive(Debug)]
pub struct ViewCtx<'a> {
    pub view: ViewId,
    pub buffer: BufferId,
    pub text: &'a Text,
    pub version: Version,
    pub sels: &'a SelectionSet,
    pub selected: bool,
    pub buffer_ext: &'a Extensions,
    /// Visible byte ranges skip hidden parts of long lines. Empty during the epoch query,
    /// before redisplay knows which rows are visible.
    pub shown: &'a [Range<Pos>],
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Highlight {
    pub range: Range<Pos>,
    pub face: FaceId,
    /// Higher draws over lower.
    pub priority: i32,
}

#[derive(Clone, Debug, Default)]
pub struct HighlightSink {
    highlights: Vec<Highlight>,
}

impl HighlightSink {
    pub fn push(&mut self, range: Range<Pos>, face: FaceId, priority: i32) {
        self.highlights.push(Highlight {
            range,
            face,
            priority,
        });
    }

    pub fn highlights(&self) -> &[Highlight] {
        &self.highlights
    }

    pub fn clear(&mut self) {
        self.highlights.clear();
    }
}

pub trait ViewportDecorator {
    /// Budget ≤ 0.3 ms. `r` spans [`ViewCtx::shown`] and can include hidden bytes.
    fn decorate(&mut self, v: &ViewCtx<'_>, r: Range<Pos>, out: &mut HighlightSink);

    /// Change this when highlights change independently of text, selections or position.
    /// Keep it O(1) because every batch checks every view.
    fn epoch(&self, v: &ViewCtx<'_>) -> u64 {
        let _ = v;
        0
    }
}

pub struct InstalledDecorator {
    /// Unit rollback removes the decorator by this id.
    pub id: u64,
    pub ns: NamespaceId,
    pub decorator: Box<dyn ViewportDecorator>,
}

impl std::fmt::Debug for InstalledDecorator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstalledDecorator")
            .field("id", &self.id)
            .field("ns", &self.ns)
            .finish_non_exhaustive()
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
