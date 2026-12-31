// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned_code::format` registers `format.buffer` and `format.region`.

use ned_core::registry::{RegisterError, Registrar};

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
