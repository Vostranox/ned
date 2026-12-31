// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_core::registry::{Feature, RegisterError, Registrar};

pub struct GitFeature;

impl Feature for GitFeature {
    fn name(&self) -> &'static str {
        "git"
    }

    fn shutdown(&self, cx: &mut ned_core::Cx<'_>) -> futures_util::future::LocalBoxFuture<'static, ()> {
        let service = cx.editor().ext.get::<ned_git::GitService>().cloned();
        Box::pin(async move {
            if let Some(service) = service {
                service.prepare_shutdown().await;
            }
        })
    }

    fn register(&self, reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
        crate::install(reg)
    }
}
