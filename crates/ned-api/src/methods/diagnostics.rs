// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Read diagnostics and text from the same batch so positions agree.

use futures_util::future::BoxFuture;
use ned_api_proto::methods::{DiagnosticInfo, DiagnosticsGet, DiagnosticsParams, DiagnosticsResult, Range};
use ned_base::WireId;
use ned_core::diagnostics::store::Severity;
use ned_core::registry::{RegisterError, Registrar};
use ned_rpc::RpcError;

use super::buffer::{hidden, shown_path, snapshot};
use super::selection::position;
use super::{Exec, MethodCx, typed};
use crate::server::policy::{CallerClass, Policy};

fn severity_name(severity: Severity) -> &'static str {
    match severity {
        Severity::Hint => "hint",
        Severity::Info => "info",
        Severity::Warning => "warning",
        Severity::Error => "error",
    }
}

fn severity_of(name: &str) -> Option<Severity> {
    Some(match name {
        "hint" => Severity::Hint,
        "info" => Severity::Info,
        "warning" => Severity::Warning,
        "error" => Severity::Error,
        _ => return None,
    })
}

fn get(cx: MethodCx, params: DiagnosticsParams) -> BoxFuture<'static, Result<DiagnosticsResult, RpcError>> {
    Box::pin(async move {
        let least = match params.severity.as_deref() {
            None => Severity::Hint,
            Some(name) => {
                severity_of(name).ok_or_else(|| RpcError::invalid_params(format!("no severity {name}")))?
            }
        };
        let only = match params.path.as_deref() {
            Some(path) => match snapshot(&cx, None, Some(path)).await {
                Ok(snap) => Some(snap.id),
                Err(_) => return Ok(DiagnosticsResult::default()),
            },
            None => None,
        };
        let agent = cx.caller.class == CallerClass::Agent;
        let mut diagnostics = Vec::new();
        for (buffer, found) in cx.view.diagnostics.buffers.iter() {
            let Some(snap) = cx.view.buffers.get(*buffer) else {
                continue;
            };
            // Messages quote the file: agents get none of a file they may not read.
            if only.is_some_and(|id| id != *buffer) || (agent && hidden(snap).is_some()) {
                continue;
            }
            for diagnostic in found.iter().filter(|d| d.severity >= least) {
                let (Ok(start), Ok(end)) = (
                    position(&snap.text, diagnostic.range.start),
                    position(&snap.text, diagnostic.range.end),
                ) else {
                    continue;
                };
                diagnostics.push(DiagnosticInfo {
                    buffer: buffer.to_wire(),
                    path: shown_path(snap),
                    range: Range { start, end },
                    severity: severity_name(diagnostic.severity).to_owned(),
                    message: diagnostic.message.to_string(),
                    source: diagnostic.source.to_string(),
                    code: diagnostic.code.as_deref().map(str::to_owned),
                });
            }
        }
        Ok(DiagnosticsResult { diagnostics })
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(typed::<DiagnosticsGet>(Exec::View, false, Policy::Allow, get));
    Ok(())
}
