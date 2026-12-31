// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use futures_util::future::LocalBoxFuture;
use ned_core::Cx;
use ned_core::registry::{Feature, RegisterError, Registrar};

pub struct CodeFeature;

impl Feature for CodeFeature {
    fn name(&self) -> &'static str {
        "code"
    }

    fn register(&self, reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
        crate::install(reg)
    }

    fn shutdown(&self, cx: &mut Cx<'_>) -> LocalBoxFuture<'static, ()> {
        // Stop retries before the application's exit deadline escalates any remaining jobs.
        let service = crate::attach::started_service(cx.editor()).cloned();
        Box::pin(async move {
            if let Some(service) = service {
                service.stop_all().await;
            }
        })
    }
}
