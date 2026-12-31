// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! An extension can connect before the core registers its process as the user's.
//! Registration leaves existing job connections unchanged, so `extension.attach`
//! waits for registration and tells those clients to reconnect.

use futures_util::future::BoxFuture;
use ned_api_proto::methods::{
    CommandRegister, CommandRegisterParams, Empty, ExtensionAttach, ExtensionAttachParams, ExtensionCall,
    ExtensionInfo, ExtensionNext, ExtensionReply, ExtensionReplyParams, KeymapBind, KeymapBindParams,
    OptionDefine, OptionDefineParams, OptionValue,
};
use ned_base::ErrorKind;
use ned_core::Cx;
use ned_core::registry::{RegisterError, Registrar};
use ned_rpc::RpcError;
use std::sync::Arc;

use super::host;
use super::link::{Answer, Link, Run};
use crate::methods::{Exec, MethodCx, gone, refused, typed};
use crate::server::policy::{CallerClass, Policy};

async fn link(cx: &MethodCx) -> Result<Arc<Link>, RpcError> {
    cx.core
        .call("extension link", |core| host::link(core.editor()))
        .await
        .map_err(gone)
}

async fn attached(cx: &MethodCx) -> Result<(Arc<Link>, Run), RpcError> {
    let link = link(cx).await?;
    let run = link.attached(cx.caller.id).map_err(|kind| match kind {
        ErrorKind::NotFound => run_ended(),
        _ => refused(
            ErrorKind::PermissionDenied,
            "this connection is not an extension's: call extension.attach with NED_EXTENSION_TOKEN first",
        ),
    })?;
    Ok((link, run))
}

async fn on_core<R: Send + 'static>(
    cx: &MethodCx,
    run: Run,
    f: impl FnOnce(&mut Cx<'_>, &Run) -> Result<R, String> + Send + 'static,
) -> Result<R, RpcError> {
    cx.change("extension", move |core| {
        f(core, &run).map_err(|message| refused(ErrorKind::InvalidArgument, message))
    })
    .await
}

fn attach(
    cx: MethodCx,
    params: ExtensionAttachParams,
) -> BoxFuture<'static, Result<ExtensionInfo, RpcError>> {
    Box::pin(async move {
        let link = link(&cx).await?;
        let unknown = || refused(ErrorKind::PermissionDenied, "no extension has this token");
        let run = link.run_of(&params.token).ok_or_else(unknown)?;
        let started = tokio::select! {
            started = link.wait_started(&run) => started,
            () = cx.cancel.cancelled() => return Err(RpcError::cancelled()),
        };
        if !started {
            return Err(unknown());
        }
        link.attach(cx.caller.id, &params.token, &cx.cancel)
            .ok_or_else(unknown)?;
        Ok(ExtensionInfo {
            name: run.name.to_string(),
            reconnect: cx.caller.class == CallerClass::Job,
        })
    })
}

fn register(cx: MethodCx, params: CommandRegisterParams) -> BoxFuture<'static, Result<Empty, RpcError>> {
    Box::pin(async move {
        let (_, run) = attached(&cx).await?;
        on_core(&cx, run, move |core, run| {
            host::register_command(core, run, &params.name, &params.doc)
        })
        .await?;
        Ok(Empty {})
    })
}

fn bind(cx: MethodCx, params: KeymapBindParams) -> BoxFuture<'static, Result<Empty, RpcError>> {
    Box::pin(async move {
        let (_, run) = attached(&cx).await?;
        on_core(&cx, run, move |core, run| {
            let keymap = params.keymap.as_deref().unwrap_or("global");
            host::bind(core, run, keymap, &params.keys, &params.command)
        })
        .await?;
        Ok(Empty {})
    })
}

fn define(cx: MethodCx, params: OptionDefineParams) -> BoxFuture<'static, Result<OptionValue, RpcError>> {
    Box::pin(async move {
        let (_, run) = attached(&cx).await?;
        let value = on_core(&cx, run, move |core, run| {
            host::define_option(core, run, &params.name, &params.doc, &params.default)
        })
        .await?;
        Ok(OptionValue { value })
    })
}

fn run_ended() -> RpcError {
    refused(ErrorKind::NotFound, "this run of the extension ended")
}

fn next(cx: MethodCx, _params: Empty) -> BoxFuture<'static, Result<ExtensionCall, RpcError>> {
    Box::pin(async move {
        let (link, run) = attached(&cx).await?;
        tokio::select! {
            call = link.next(&run, cx.caller.id) => call.ok_or_else(run_ended),
            () = cx.cancel.cancelled() => Err(RpcError::cancelled()),
        }
    })
}

fn reply(cx: MethodCx, params: ExtensionReplyParams) -> BoxFuture<'static, Result<Empty, RpcError>> {
    Box::pin(async move {
        let (link, run) = attached(&cx).await?;
        let answer = match params.error {
            Some(error) => Answer::Failed(error),
            None => Answer::Done(params.message),
        };
        if !link.reply(&run, params.id, answer) {
            return Err(refused(
                ErrorKind::NotFound,
                format!("no call {} waits for an answer", params.id),
            ));
        }
        Ok(Empty {})
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(typed::<ExtensionAttach>(Exec::Call, false, Policy::Deny, attach));
    reg.api_method(typed::<CommandRegister>(
        Exec::Call,
        false,
        Policy::Deny,
        register,
    ));
    reg.api_method(typed::<KeymapBind>(Exec::Call, false, Policy::Deny, bind));
    reg.api_method(typed::<OptionDefine>(Exec::Call, false, Policy::Deny, define));
    reg.api_method(typed::<ExtensionNext>(Exec::Task, false, Policy::Deny, next));
    reg.api_method(typed::<ExtensionReply>(Exec::Call, false, Policy::Deny, reply));
    Ok(())
}
