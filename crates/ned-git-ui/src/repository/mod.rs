// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

mod absorb;
mod dir_git;
mod hygiene;
mod reshelve;
pub(crate) mod shortlog;
mod sparse;
pub(crate) mod wip_mode;

use ned_core::registry::{RegisterError, Registrar};

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    shortlog::install(reg)?;
    sparse::install(reg)?;
    absorb::install(reg)?;
    reshelve::install(reg)?;
    wip_mode::install(reg)?;
    hygiene::install(reg)?;
    dir_git::install(reg)
}
