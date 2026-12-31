// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use futures_util::future::BoxFuture;
use ned_api_proto::methods::{NotifyParams, NotifyResult, NotifyShow};
use ned_core::prompt::notify::{self, Level, Notification};
use ned_core::registry::{RegisterError, Registrar};
use ned_rpc::RpcError;

use super::{Exec, MethodCx, typed};
use crate::server::policy::Policy;

const TITLE: usize = 80;

const BODY: usize = 240;

fn shown_text(title: &str, body: Option<&str>) -> String {
    let title: String = title.chars().take(TITLE).collect();
    match body.filter(|b| !b.is_empty()) {
        Some(body) => format!("{title}: {}", body.chars().take(BODY).collect::<String>()),
        None => title,
    }
}

fn show(cx: MethodCx, params: NotifyParams) -> BoxFuture<'static, Result<NotifyResult, RpcError>> {
    Box::pin(async move {
        let level = match params.level.as_deref() {
            None => Level::Info,
            Some(name) => {
                Level::parse(name).ok_or_else(|| RpcError::invalid_params(format!("no level {name}")))?
            }
        };
        let text = shown_text(&params.title, params.body.as_deref());
        cx.change("ned-api notify.show", move |cx| {
            let shown = notify::notify(
                cx,
                Notification {
                    level,
                    ..Notification::info(&text)
                },
            );
            Ok(NotifyResult {
                shown: shown.is_some(),
                reason: shown.is_none().then(|| "no frame to show it in".to_owned()),
            })
        })
        .await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(typed::<NotifyShow>(Exec::Call, false, Policy::Allow, show));
    Ok(())
}
