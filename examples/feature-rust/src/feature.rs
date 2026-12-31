// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The `wordcount` feature: `ned-app` registers it at startup.

use ned_core::registry::{Feature, RegisterError, Registrar};

/// The `wordcount` feature of `ned-wordcount`.
pub struct WordcountFeature;

impl Feature for WordcountFeature {
    fn name(&self) -> &'static str {
        "wordcount"
    }

    fn register(&self, reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
        super::install(reg)
    }
}
