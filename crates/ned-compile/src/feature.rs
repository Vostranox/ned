// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_core::registry::{Feature, RegisterError, Registrar};

pub struct CompileFeature;

impl Feature for CompileFeature {
    fn name(&self) -> &'static str {
        "compile"
    }

    fn register(&self, reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
        crate::install(reg)
    }
}
