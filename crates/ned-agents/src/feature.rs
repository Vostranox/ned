// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use futures_util::future::LocalBoxFuture;
use ned_core::Cx;
use ned_core::registry::{Feature, RegisterError, Registrar};

use crate::claude::ide_server;

pub struct AgentsFeature;

impl Feature for AgentsFeature {
    fn name(&self) -> &'static str {
        "agents"
    }

    fn register(&self, reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
        crate::install(reg)
    }

    /// `ned-app` limits the wait for lockfile removal.
    fn shutdown(&self, cx: &mut Cx<'_>) -> LocalBoxFuture<'static, ()> {
        match ide_server::server(cx.editor()) {
            Some(server) => Box::pin(server.stop()),
            None => Box::pin(async {}),
        }
    }
}
