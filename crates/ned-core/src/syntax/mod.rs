// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The `syntax` module of `ned-core` connects `ned-lang`'s engines to buffers, the CPU pool and redisplay.

pub mod barrier;
pub mod chunks;
pub mod composed;
pub mod decorator;
pub mod fontify;
pub mod languages;
pub mod matching;
mod paint;
pub mod sched;
pub mod semantic;
pub mod snippet;
pub mod state;

use crate::registry::{RegisterError, Registrar};

/// Register the indentation step before the built-in modes set it.
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    state::install_options(reg)?;
    languages::install(reg)
}
