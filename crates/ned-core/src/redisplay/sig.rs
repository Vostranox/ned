// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! View signatures cover the inputs to a view's rows. When the signature matches, redisplay reuses
//! the previous `Arc<ViewSnap>` without rebuilding the rows. The frame's mode line is built separately.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use ned_base::{BufferId, Version};
use ned_display::{CursorShape, TermState, ViewGeom};
use ned_layout::{LineNumbers, Top, Whitespace, WrapMarks, WrapMode};
use ned_text::SelectionSet;
use rustc_hash::FxHasher;

use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ViewSig {
    pub(crate) buffer: BufferId,
    pub(crate) buffer_version: Version,
    pub(crate) name: Arc<str>,
    pub(crate) modified: bool,
    pub(crate) read_only: bool,
    pub(crate) sels: u64,
    pub(crate) top: Top,
    pub(crate) hscroll: u32,
    pub(crate) geom: ViewGeom,
    pub(crate) selected: bool,
    pub(crate) cursor: CursorShape,
    pub(crate) style_epoch: u64,
    pub(crate) metrics_epoch: u64,
    /// Doc decorations can move rows. Paint decorations only change their appearance.
    pub(crate) doc_epoch: u64,
    pub(crate) paint_epoch: u64,
    /// Combined epochs of the viewport decorators.
    pub(crate) decor_epoch: u64,
    pub(crate) wrap: WrapMode,
    pub(crate) marks: Option<WrapMarks>,
    pub(crate) numbers: LineNumbers,
    pub(crate) tab_width: u32,
    /// Zero disables indent guides.
    pub(crate) indent_width: u32,
    pub(crate) whitespace: Option<Whitespace>,
    /// Terminal identity, state, overlay identity and optional title.
    pub(crate) term: Option<(usize, TermState, usize, Option<Arc<str>>)>,
    pub(crate) images: u64,
    pub(crate) header: Option<super::HeaderLine>,
    pub(crate) header_action: Option<super::HeaderAction>,
    /// The cursor and the region on cursor rows ([`crate::view::rows`]).
    pub(crate) rows: ned_layout::RowPaint,
}

/// Restored selections can restart the version with a new generation.
/// Region and rectangle flags can change without a version bump.
pub(crate) fn selections_hash(sels: &SelectionSet) -> u64 {
    let mut h = FxHasher::default();
    sels.generation().hash(&mut h);
    sels.version().hash(&mut h);
    sels.primary_index().hash(&mut h);
    sels.region.hash(&mut h);
    sels.rect.hash(&mut h);
    h.finish()
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
