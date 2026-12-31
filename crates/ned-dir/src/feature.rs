// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_core::registry::{Feature, RegisterError, Registrar};

pub struct DirFeature;

impl Feature for DirFeature {
    fn name(&self) -> &'static str {
        "dir"
    }

    fn register(&self, reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
        crate::install(reg)
    }

    fn shutdown(&self, cx: &mut ned_core::Cx<'_>) -> futures_util::future::LocalBoxFuture<'static, ()> {
        crate::ops::shutdown(cx)
    }
}
