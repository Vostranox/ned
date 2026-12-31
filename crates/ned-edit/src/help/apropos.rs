// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The help keymap routes apropos to `help.search` with a kind filter.

use ned_core::registry::{RegisterError, Registrar};

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
