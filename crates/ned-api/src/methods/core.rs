// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `server::conn` handles the connection-specific protocol methods directly.

use futures_util::future::BoxFuture;
use ned_api_proto::methods::{ApiSchema, Empty};
use ned_core::registry::{RegisterError, Registrar};
use ned_rpc::{RawJson, RpcError};

use super::{Exec, MethodCx, encoded};
use crate::server::policy::Policy;

fn schema(_cx: MethodCx, _params: Empty) -> BoxFuture<'static, Result<RawJson, RpcError>> {
    Box::pin(async move { crate::schema::served() })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(encoded::<ApiSchema>(Exec::View, Policy::Allow, schema));
    Ok(())
}
