// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::OnceLock;

use ned_core::registry::{RegisterError, Registrar};
use ned_rpc::{RawJson, RpcError};

pub fn document() -> serde_json::Value {
    ned_api_proto::schema::document()
}

pub fn served() -> Result<RawJson, RpcError> {
    static SERVED: OnceLock<RawJson> = OnceLock::new();
    if let Some(served) = SERVED.get() {
        return Ok(served.clone());
    }
    let encoded = RawJson::encode(&document()).map_err(RpcError::internal)?;
    Ok(SERVED.get_or_init(|| encoded).clone())
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
