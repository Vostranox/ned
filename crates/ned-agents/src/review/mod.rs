// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Proposals and changes since a turn checkpoint share a review buffer format.

pub mod api;
pub mod apply;
pub mod buffer;
pub mod checkpoint;
mod decor;
pub mod model;
pub mod proposal;
pub mod udiff;

use ned_core::registry::{RegisterError, Registrar};

/// The crate runs the proposal, checkpoint and buffer hooks separately.
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    api::install(reg)
}
