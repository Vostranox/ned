// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The core publishes buffers, diagnostics and selections as one batch.
//! `selection.get` must check ranges before slicing so stale positions return `conflict`.

use std::any::Any;
use std::sync::Arc;

use arc_swap::ArcSwap;
use ned_base::{BufferId, Generation, Version, ViewId};
use ned_display::BufferIndex;
use ned_text::SelSnapshot;

use crate::diagnostics::store::DiagSnapshot;
use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionSnapshot {
    pub views: Box<[(ViewId, BufferId, SelSnapshot)]>,
    pub focused: Option<ViewId>,
}

#[derive(Clone, Debug, Default)]
pub struct ApiView {
    /// Bumped by every batch that changed the view.
    pub version: u64,
    pub buffers: Arc<BufferIndex>,
    pub diagnostics: Arc<DiagSnapshot>,
    pub selections: Arc<SelectionSnapshot>,
}

/// API and IDE requests can read the last batch without waiting for the core.
#[derive(Clone, Debug)]
pub struct ApiViews(pub Arc<ArcSwap<ApiView>>);

impl ApiViews {
    pub fn latest(&self) -> Arc<ApiView> {
        self.0.load_full()
    }
}

/// Stale results can be remapped through the change log or dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Versioned<T> {
    pub buffer: Option<BufferId>,
    /// The buffer version it was computed against.
    pub version: Version,
    /// The service state's generation.
    pub generation: Generation,
    pub value: T,
}

/// Type erasure keeps wire types out of `ned-core`.
pub trait ApiMethodErased: Any {
    fn name(&self) -> &'static str;

    fn as_any(&self) -> &dyn Any;
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
