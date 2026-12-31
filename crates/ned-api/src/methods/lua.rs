// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Socket Lua runs on the core outside any editor borrow. Only users may call
//! `lua.eval`, regardless of profile policy.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use ned_api_proto::methods::{LuaEval, LuaEvalParams, LuaEvalResult};
use ned_base::ErrorKind;
use ned_core::edit::open_tx::Origin;
use ned_core::registry::{RegisterError, Registrar};
use ned_lua::Vm;
use ned_rpc::{RawJson, RpcError};
use parking_lot::RwLock;

use super::{ApiMethod, Exec, MethodCx, MethodSpec, decode, encode, failure, gone, refused, to_json, typed};
use crate::server::policy::Policy;

fn eval(cx: MethodCx, params: LuaEvalParams) -> BoxFuture<'static, Result<LuaEvalResult, RpcError>> {
    Box::pin(async move {
        cx.core
            .spawn_call(Origin::Api(cx.caller.id), move |core| {
                Box::pin(async move {
                    let vm = Vm::of(&core).ok_or_else(|| refused(ErrorKind::Unsupported, "no Lua VM"))?;
                    let value = vm
                        .eval(&core, "ned-api lua.eval", &params.code)
                        .map_err(|err| failure(&err))?;
                    Ok(LuaEvalResult {
                        value: to_json(&value),
                    })
                })
            })
            .await
            .map_err(gone)?
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaSpec {
    pub doc: &'static str,
    pub mutates: bool,
    pub agent: Policy,
}

/// The function stays in the VM. Redefinitions update the shared declaration.
pub struct LuaMethod {
    pub name: &'static str,
    pub spec: Arc<RwLock<LuaSpec>>,
}

impl ApiMethod for LuaMethod {
    fn spec(&self) -> MethodSpec {
        let spec = self.spec.read();
        MethodSpec {
            name: self.name,
            doc: spec.doc,
            exec: Exec::Task,
            mutates: spec.mutates,
            agent: spec.agent,
        }
    }

    fn call(&self, cx: MethodCx, params: Option<RawJson>) -> BoxFuture<'static, Result<RawJson, RpcError>> {
        let name = self.name;
        Box::pin(async move {
            let params: serde_json::Value = decode(params)?;
            let caller = cx.caller.clone();
            let result = cx
                .core
                .spawn_call(Origin::Api(caller.id), move |core| {
                    Box::pin(async move { crate::lua::call_method(&core, name, &params, &caller) })
                })
                .await
                .map_err(gone)??;
            encode(&result)
        })
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(typed::<LuaEval>(Exec::Task, false, Policy::Deny, eval));
    Ok(())
}
